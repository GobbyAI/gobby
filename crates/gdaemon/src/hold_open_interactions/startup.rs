//! The web-chat runtime's process-scoped start: the one [`bind`] and the one startup expiry of
//! `pending_interactions`, run from the R3 pre-spawn slot `pending_interaction_expire`.
//!
//! Dormant: nothing calls [`register`] in production. #26936(b) registers it with the real
//! conversation lookup and turn reducer before CP-WAVE3-CUT activates the cohort's cut; an active
//! cut with no registration fails the slot and runs no expiry (D-27031-2).
//!
//! The worker's `web_chat_runtime` start entry, which starts the provider backends, stays the
//! worker's until native provider backends exist (CHAT-2 #26013).

use std::sync::Arc;

use gobby_agents::turn::TurnReducer;
use gobby_core::family::FamilyContext;
use gobby_core::family::lifecycle::HookError;
use gobby_core::postgres_pool::Pool;
use gobby_core::recovery_step::{
    NativeRecoveryStep, RecoveryRefused, RecoveryRegistry, StepInput, StepOutput,
};
use gobby_core::route_family::BoxFut;

use super::binding::StartupExpiryFailed;
use super::{ConnectionFrames, ConversationLookup, NativeInteractions, PendingContext};
use super::{PendingInteractionStore, bind};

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
}

impl WebChatStart {
    pub fn new(
        pool: Arc<Pool>,
        connections: Arc<dyn ConnectionFrames>,
        lookup: Option<Arc<dyn ConversationLookup>>,
        turns: Arc<dyn TurnReducer>,
    ) -> Arc<Self> {
        Arc::new(Self {
            pool,
            connections,
            lookup,
            turns,
        })
    }

    /// Runs the start. RED 5318: inert.
    pub async fn run(&self) -> Result<Option<&Started>, StartupExpiryFailed> {
        let _ = (
            &self.pool,
            &self.connections,
            &self.lookup,
            &self.turns,
            bind,
        );
        Ok(None)
    }

    /// What the start built. RED 5318: inert.
    pub fn bound(&self) -> Option<&Started> {
        None
    }
}

/// The R3 native step for `pending_interaction_expire`.
struct StartStep(Arc<WebChatStart>);

impl NativeRecoveryStep for StartStep {
    fn run<'a>(
        &'a self,
        _ctx: &'a FamilyContext,
        _input: StepInput<'a>,
    ) -> BoxFut<'a, Result<StepOutput, HookError>> {
        // RED 5318: inert.
        let _ = &self.0;
        Box::pin(async { Ok(StepOutput::Done) })
    }
}

/// Registers the start as the `chat` family's once-per-process step for
/// `pending_interaction_expire`. RED 5318: inert.
pub fn register(
    registry: &RecoveryRegistry,
    start: Arc<WebChatStart>,
) -> Result<(), RecoveryRefused> {
    let _ = (registry, StartStep(start));
    Ok(())
}
