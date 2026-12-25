//! Native AI routes and the dormant provider-management family.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use axum::Json;
use axum::Router;
use axum::http::request::Parts;
use axum::http::{Method, StatusCode};
use axum::response::IntoResponse;
use axum::routing::get;
use gobby_core::admission::grant::{
    GrantRequirement, RequiredCapability, RuntimeGrantCaller, claims_row,
};
use gobby_core::family::lifecycle::{Activation, FamilyMode, HookError, StopFailure, StopMode};
use gobby_core::route_family::{BoxFut, RouteFamily};

use crate::AiState;
use crate::llm::chat::{ChatCompletion, ChatRequest, ChatService, chat_router};
use crate::llm::generate::generation_router;
use crate::llm::generation::GenerationError;
use crate::llm::status::{VoiceStatusSource, llm_status};
use crate::providers::endpoint_composition::ComposedHealth;
use crate::providers::endpoint_rows::EndpointRows;

const LLM_STATUS: &str = "/api/llm/status";
static GRANT_ROWS: [GrantRequirement; 6] = [
    grant_row(Method::POST, "/api/embeddings", "embed", true),
    grant_row(Method::GET, "/api/embeddings/status", "embed", false),
    grant_row(Method::GET, "/api/embeddings/doctor", "embed", false),
    grant_row(Method::GET, LLM_STATUS, "text_generate", false),
    grant_row(Method::POST, "/api/llm/generate", "text_generate", true),
    grant_row(Method::POST, "/api/llm/chat/completions", "tool_chat", true),
];

const fn grant_row(
    method: Method,
    path: &'static str,
    capability: &'static str,
    effectful: bool,
) -> GrantRequirement {
    GrantRequirement {
        method,
        path,
        effectful,
        required: RequiredCapability {
            name: capability,
            mode: Some("daemon"),
            operation: None,
        },
    }
}

/// The refusal of an activation that a newer transition superseded.
const SUPERSEDED: &str = "activation superseded by a newer lifecycle transition";

struct UnconfiguredChat;

impl ChatService for UnconfiguredChat {
    fn complete(
        &self,
        _caller: RuntimeGrantCaller,
        _request: ChatRequest,
    ) -> BoxFut<'_, Result<ChatCompletion, GenerationError>> {
        Box::pin(async {
            Err(GenerationError::Unavailable(
                crate::llm::generation::CapabilityUnavailable {
                    provider: None,
                    model: None,
                    reason: Some("No available binding for tool_chat".into()),
                },
            ))
        })
    }
}

/// The native AI family adapter for daemon composition. Native activation also owns the
/// configured endpoint health loop until deactivation joins it.
pub struct AiFamily {
    state: Arc<AiState>,
    chat: Arc<dyn ChatService>,
    voice: Option<Arc<dyn VoiceStatusSource>>,
    native: AtomicBool,
    /// The endpoint health owner. Holding this lock is the lifecycle transition: each
    /// activation or deactivation retires the previous owner, installs its successor and
    /// stores `native` before the next transition, in lock order, begins.
    health: tokio::sync::Mutex<Health>,
    /// The running owner's rows, read outside the lifecycle lock.
    rows: EndpointRows,
    /// The lifecycle transitions begun so far, recorded at entry before the transition lock.
    transitions: Mutex<Transitions>,
}

/// The endpoint health owner slot.
enum Health {
    Idle,
    Running(ComposedHealth),
    /// A stop in progress. It stays here until it completes, so a transition dropped while
    /// awaiting it leaves the stop for the next transition to resume.
    Retiring(BoxFut<'static, ()>),
}

/// Tickets of the lifecycle transitions begun so far.
#[derive(Clone, Copy, Default)]
struct Transitions {
    /// The ticket of the latest transition begun.
    begun: u64,
    /// The ticket of the latest deactivation begun.
    stop: u64,
}

impl AiFamily {
    /// Bind the configured AI state and start with native ownership disabled.
    pub fn new(state: Arc<AiState>) -> Self {
        Self {
            state,
            chat: Arc::new(UnconfiguredChat),
            voice: None,
            native: AtomicBool::new(false),
            health: tokio::sync::Mutex::new(Health::Idle),
            rows: EndpointRows::default(),
            transitions: Mutex::new(Transitions::default()),
        }
    }

    /// Set the service that executes admitted tool chat.
    pub fn with_chat_service(mut self, chat: Arc<dyn ChatService>) -> Self {
        self.chat = chat;
        self
    }

    /// Mount LLM status only when the daemon supplies its Voice status source.
    pub fn with_voice_source(mut self, voice: Arc<dyn VoiceStatusSource>) -> Self {
        self.voice = Some(voice);
        self
    }

    /// A read handle on the endpoint health rows, which follows every later lifecycle change.
    pub fn endpoint_rows(&self) -> EndpointRows {
        self.rows.clone()
    }

    /// Record a lifecycle transition at its entry and return its ticket.
    fn begin_transition(&self, stop: bool) -> u64 {
        let mut transitions = self.transitions();
        transitions.begun += 1;
        if stop {
            transitions.stop = transitions.begun;
        }
        transitions.begun
    }

    /// The transition record. An activation holds it from its decision through the claim
    /// and owner publication that decision allows, never across an await, so no transition
    /// can begin between them.
    fn transitions(&self) -> MutexGuard<'_, Transitions> {
        self.transitions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Give up the route claim and the owner's rows, before that owner retires.
    fn unclaim(&self) {
        self.native.store(false, Ordering::Release);
        self.rows.follow(None);
    }

    /// Whether the family is actually stopped: the held slot has no owner and no
    /// retirement, and generation is unclaimed.
    fn stopped(&self, health: &Health) -> bool {
        matches!(health, Health::Idle) && !self.native.load(Ordering::Acquire)
    }
}

impl Transitions {
    /// `None` while the activation holding `ticket` is the latest transition begun. A newer
    /// deactivation overtook it: `Ok` only when the family is `stopped`, with no owner, no
    /// retirement and no claim, since a begun deactivation may never complete. Otherwise
    /// refused, whether or not the newer transition completes.
    fn superseded(self, ticket: u64, stopped: bool) -> Option<Result<(), HookError>> {
        if self.begun == ticket {
            None
        } else if self.stop > ticket && stopped {
            Some(Ok(()))
        } else {
            Some(Err(HookError::Ordinary {
                message: SUPERSEDED.to_owned(),
            }))
        }
    }
}

/// Stop the slot's owner and return once it and every in-flight probe are gone. A stop
/// already in progress is resumed. Dropped while awaiting, the stop stays in the slot.
async fn retire(health: &mut Health) {
    *health = match std::mem::replace(health, Health::Idle) {
        Health::Running(composed) => Health::Retiring(Box::pin(composed.stop())),
        unchanged => unchanged,
    };
    if let Health::Retiring(stopping) = health {
        stopping.as_mut().await;
        *health = Health::Idle;
    }
}

impl<S: Clone + Send + Sync + 'static> RouteFamily<S> for AiFamily {
    fn name(&self) -> &'static str {
        AI.name
    }

    fn prefixes(&self) -> &'static [&'static str] {
        AI.prefixes
    }

    fn router(&self) -> Router<S> {
        let mut router = crate::handlers::handlers(Arc::clone(&self.state))
            .merge(generation_router(Arc::clone(&self.state)))
            .merge(chat_router(Arc::clone(&self.chat)));
        if let Some(voice) = &self.voice {
            let voice = Arc::clone(voice);
            let state = Arc::clone(&self.state);
            router = router.route(
                LLM_STATUS,
                get(move || async move {
                    match voice.status().await {
                        Ok(voice) => Json(llm_status(&state, &voice)).into_response(),
                        Err(error) => (
                            StatusCode::SERVICE_UNAVAILABLE,
                            Json(serde_json::json!({"detail": error.to_string()})),
                        )
                            .into_response(),
                    }
                }),
            );
        }
        router.with_state(())
    }

    fn claims(&self, parts: &Parts) -> bool {
        self.native.load(Ordering::Acquire)
            && (parts.uri.path() != LLM_STATUS || self.voice.is_some())
            && claims_row(parts, &GRANT_ROWS)
    }

    fn grant_requirements(&self) -> &'static [GrantRequirement] {
        &GRANT_ROWS
    }

    fn activate<'a>(
        &'a self,
        activation: &'a mut Activation<'_>,
    ) -> BoxFut<'a, Result<(), HookError>> {
        Box::pin(async move {
            let ticket = self.begin_transition(false);
            let mut health = self.health.lock().await;
            {
                let transitions = self.transitions();
                // A superseded activation changes neither the claim nor the owner.
                if let Some(outcome) = transitions.superseded(ticket, self.stopped(&health)) {
                    return outcome;
                }
                // The routes stay unclaimed while the previous owner retires, so
                // an activation dropped there leaves no claim, and its retirement stays in
                // the slot.
                self.unclaim();
            }
            retire(&mut health).await;
            let transitions = self.transitions();
            if let Some(outcome) = transitions.superseded(ticket, self.stopped(&health)) {
                return outcome;
            }
            if activation.mode() == FamilyMode::Native {
                let composed = ComposedHealth::start(Arc::clone(&self.state));
                self.rows.follow(Some(composed.rows()));
                *health = Health::Running(composed);
                self.native.store(true, Ordering::Release);
            }
            drop(transitions);
            Ok(())
        })
    }

    fn deactivate(&self, _mode: StopMode) -> BoxFut<'_, Result<(), StopFailure>> {
        Box::pin(async move {
            // Every deactivation joins the owner under the transition lock before it returns.
            self.begin_transition(true);
            let mut health = self.health.lock().await;
            self.unclaim();
            retire(&mut health).await;
            Ok(())
        })
    }
}

/// A route family that owns `prefixes` and serves nothing yet.
pub struct DormantFamily {
    name: &'static str,
    prefixes: &'static [&'static str],
}

impl DormantFamily {
    const fn new(name: &'static str, prefixes: &'static [&'static str]) -> Self {
        Self { name, prefixes }
    }
}

impl<S: Clone + Send + Sync + 'static> RouteFamily<S> for DormantFamily {
    fn name(&self) -> &'static str {
        self.name
    }

    fn prefixes(&self) -> &'static [&'static str] {
        self.prefixes
    }

    fn router(&self) -> Router<S> {
        Router::new()
    }

    fn claims(&self, _parts: &Parts) -> bool {
        false
    }
}

/// The `ai` family: the embeddings rows and the LLM rows.
pub static AI: DormantFamily = DormantFamily::new("ai", &["/api/llm", "/api/embeddings"]);
