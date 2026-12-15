//! The two dormant AI route families. Each owns its prefixes, mounts no route and claims
//! no request, so the front door proxies every request under them to Python. AI-1B and AI-2
//! mount their rows when they bind admission.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use axum::Router;
use axum::http::Method;
use axum::http::request::Parts;
use gobby_core::family::lifecycle::{Activation, FamilyMode, HookError, StopFailure, StopMode};
use gobby_core::route_family::{BoxFut, RouteFamily};

use crate::AiState;
use crate::llm::generate::generation_router;
use crate::providers::endpoint_composition::ComposedHealth;

/// The refusal of an activation that a newer transition superseded.
const SUPERSEDED: &str = "activation superseded by a newer lifecycle transition";

/// The native AI family adapter for daemon composition. Native activation also owns the
/// configured endpoint health loop until deactivation joins it.
pub struct AiFamily {
    state: Arc<AiState>,
    native: AtomicBool,
    /// The endpoint health owner. Holding this lock is the lifecycle transition: each
    /// activation or deactivation retires the previous owner, installs its successor and
    /// stores `native` before the next transition, in lock order, begins.
    health: tokio::sync::Mutex<Health>,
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
    /// Bind the configured AI state and start with generation ownership disabled.
    pub fn new(state: Arc<AiState>) -> Self {
        Self {
            state,
            native: AtomicBool::new(false),
            health: tokio::sync::Mutex::new(Health::Idle),
            transitions: Mutex::new(Transitions::default()),
        }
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
        generation_router(Arc::clone(&self.state)).with_state(())
    }

    fn claims(&self, parts: &Parts) -> bool {
        self.native.load(Ordering::Acquire)
            && parts.method == Method::POST
            && parts.uri.path() == "/api/llm/generate"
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
                // The generation route stays unclaimed while the previous owner retires, so
                // an activation dropped there leaves no claim, and its retirement stays in
                // the slot.
                self.native.store(false, Ordering::Release);
            }
            retire(&mut health).await;
            let transitions = self.transitions();
            if let Some(outcome) = transitions.superseded(ticket, self.stopped(&health)) {
                return outcome;
            }
            if activation.mode() == FamilyMode::Native {
                *health = Health::Running(ComposedHealth::start(Arc::clone(&self.state)));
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
            self.native.store(false, Ordering::Release);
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

/// The `ai-embedding-switch` family. Its prefix is longer than `ai`'s `/api/embeddings`, so
/// it wins the switch rows.
pub static AI_EMBEDDING_SWITCH: DormantFamily =
    DormantFamily::new("ai-embedding-switch", &["/api/embeddings/switch"]);
