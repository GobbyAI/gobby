//! The web-chat runtime's process-scoped start: the one [`bind`] and the one startup expiry of
//! `pending_interactions`, run from the R3 pre-spawn slot `pending_interaction_expire`.
//!
//! Dormant: serve's hook door calls [`register`] with the real conversation lookup and turn
//! reducer only when CP-WAVE3-CUT activates the cohort's cut; an active cut with no registration
//! fails the slot and runs no expiry (D-27031-2).
//!
//! The cell is process-wide. The driver forgets a once-per-process success after a standby or a
//! lost lease and runs the step again; that run returns the kept start and touches no row
//! (D-27031-3).
//!
//! The worker's `web_chat_runtime` start entry, which starts the provider backends, stays the
//! worker's until native provider backends exist (CHAT-2 #26013).

use std::sync::Arc;
use std::time::Duration;

use gobby_agents::turn::TurnReducer;
use gobby_comms::telegram_questions::TelegramQuestionController;
use gobby_core::family::lifecycle::HookError;
use gobby_core::family::{Extensions, FamilyContext};
use gobby_core::postgres_pool::Pool;
use gobby_core::recovery_step::{
    NativeRecoveryStep, RecoveryRefused, RecoveryRegistry, RecoverySlot, StepInput, StepOutput,
    StepTiming,
};
use gobby_core::route_family::BoxFut;
use gobby_ingress::adapter_execution::InteractionAuthority;
use serde_json::{Map, Value};
use tokio::sync::OnceCell;
use tokio::time::Instant;
use uuid::Uuid;

use super::binding::{StartupExpiryFailed, bind_within};
use super::{ConnectionFrames, ConversationLookup, NativeInteractions, PendingContext};
use super::{HoldAuthorityUnavailable, PendingInteractionStore};
use crate::front_door::hook_execution::lanes::{HoldAdmission, Interactions};
use crate::front_door::hook_runtime::hold_open::{Hook, Interaction};

/// The family that owns the slot, as the cohort's owner row names it.
pub const FAMILY: &str = "chat";

/// What a successful start built.
pub struct Started {
    pub store: Arc<PendingInteractionStore>,
    pub interactions: Arc<NativeInteractions>,
    /// The rows the startup expiry expired. The store has already abandoned their turn waits.
    pub expired: Vec<PendingContext>,
}

/// The process's one web-chat start.
pub struct WebChatStart {
    pool: Arc<Pool>,
    connections: Arc<dyn ConnectionFrames>,
    lookup: Option<Arc<dyn ConversationLookup>>,
    turns: Arc<dyn TurnReducer>,
    questions: Option<Arc<TelegramQuestionController>>,
    started: OnceCell<Option<Started>>,
}

impl WebChatStart {
    pub fn new(
        pool: Arc<Pool>,
        connections: Arc<dyn ConnectionFrames>,
        lookup: Option<Arc<dyn ConversationLookup>>,
        turns: Arc<dyn TurnReducer>,
        questions: Option<Arc<TelegramQuestionController>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            pool,
            connections,
            lookup,
            turns,
            questions,
            started: OnceCell::new(),
        })
    }

    /// Runs the start once per process: binds the store and expires every row an earlier process
    /// left pending. Concurrent callers wait for the one run. Only a success is kept, so a call
    /// after a failure runs it again; after a success no call touches a row.
    ///
    /// `Ok(None)` means no conversation lookup is configured: nothing is bound, and that confers
    /// no interaction readiness. A failed expiry binds and publishes nothing (N-27031-1).
    pub async fn run(&self) -> Result<Option<&Started>, StartupExpiryFailed> {
        self.run_within(super::store::DEFAULT_WRITE_TIMEOUT).await
    }

    async fn run_within(
        &self,
        write_timeout: Duration,
    ) -> Result<Option<&Started>, StartupExpiryFailed> {
        let started = self
            .started
            .get_or_try_init(|| async {
                // A local map: the store is published only through `bound()`, never by `bind`.
                let mut extensions = Extensions::new();
                let Some(bound) = bind_within(
                    Arc::clone(&self.pool),
                    Arc::clone(&self.connections),
                    self.lookup.clone(),
                    Arc::clone(&self.turns),
                    self.questions.clone(),
                    &mut extensions,
                    write_timeout,
                )
                .await?
                else {
                    return Ok(None);
                };
                let store = extensions
                    .get::<PendingInteractionStore>()
                    .expect("bind inserts the store it binds");
                Ok(Some(Started {
                    store,
                    interactions: bound.interactions,
                    expired: bound.expired,
                }))
            })
            .await?;
        Ok(started.as_ref().filter(|started| started.store.available()))
    }

    /// What the start built. `None` until a successful expiry completes, after a failure, and
    /// when unconfigured: a consumer serves holds only through `Some`.
    pub fn bound(&self) -> Option<&Started> {
        self.started
            .get()
            .and_then(Option::as_ref)
            .filter(|started| started.store.available())
    }

    /// Shutdown within `bound`: denies what is still held and refuses later holds and answers.
    pub async fn stop(&self, bound: Duration) {
        if let Some(Some(started)) = self.started.get() {
            started.store.stop(bound).await;
        }
    }
}

/// The hook lane over the start. It refuses every hold while nothing is bound, so no tool runs
/// unasked.
pub struct StartedInteractions(pub Option<Arc<WebChatStart>>);

impl StartedInteractions {
    fn bound(&self) -> Option<&NativeInteractions> {
        Some(&*self.0.as_ref()?.bound()?.interactions)
    }
}

impl Interactions for StartedInteractions {
    fn pending_count(&self, session: Uuid) -> BoxFut<'_, anyhow::Result<usize>> {
        Box::pin(async move {
            self.bound()
                .ok_or(HoldAuthorityUnavailable)?
                .pending_count(session)
                .await
        })
    }

    fn resolve<'a>(
        &'a self,
        session: Uuid,
        source: &'a str,
        interaction: Interaction<'a>,
        authority: Option<&'a InteractionAuthority>,
        deadline: Instant,
        write_timeout: Duration,
    ) -> BoxFut<'a, anyhow::Result<Value>> {
        Box::pin(async move {
            self.bound()
                .ok_or(HoldAuthorityUnavailable)?
                .resolve(
                    session,
                    source,
                    interaction,
                    authority,
                    deadline,
                    write_timeout,
                )
                .await
        })
    }

    /// Unbound, the terminal's own prompt decides.
    fn terminal_question<'a>(
        &'a self,
        session: Uuid,
        hook: Hook,
        call_id: &'a str,
        arguments: &'a Map<String, Value>,
        admission: HoldAdmission<'a>,
    ) -> BoxFut<'a, anyhow::Result<Option<Value>>> {
        Box::pin(async move {
            match self.bound() {
                Some(bound) => {
                    bound
                        .terminal_question(session, hook, call_id, arguments, admission)
                        .await
                }
                None => Ok(None),
            }
        })
    }
}

/// The R3 native step for `pending_interaction_expire`.
struct StartStep(Arc<WebChatStart>);

impl NativeRecoveryStep for StartStep {
    fn run<'a>(
        &'a self,
        ctx: &'a FamilyContext,
        _input: StepInput<'a>,
    ) -> BoxFut<'a, Result<StepOutput, HookError>> {
        Box::pin(async move {
            match self.0.run_within(gobby_ingress::adapter_timeout(ctx)).await {
                Ok(_) => Ok(StepOutput::Done),
                Err(failed) => {
                    tracing::warn!("the web-chat start failed: {failed}");
                    Err(HookError::Ordinary {
                        message: failed.to_string(),
                    })
                }
            }
        })
    }
}

/// Registers the start as the `chat` family's once-per-process step for
/// `pending_interaction_expire`.
pub fn register(
    registry: &RecoveryRegistry,
    start: Arc<WebChatStart>,
) -> Result<(), RecoveryRefused> {
    registry.register(
        FAMILY,
        RecoverySlot::PendingInteractionExpire,
        StepTiming::OncePerProcess,
        Arc::new(StartStep(start)),
    )
}
