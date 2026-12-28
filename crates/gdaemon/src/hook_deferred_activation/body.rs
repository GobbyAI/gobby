use std::sync::Arc;
use std::time::Instant;

use gobby_core::admission::VerifiedSocketPeer;
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_ingress::seams::HandlerError;
use gobby_sessions::model::SessionRow;
use gobby_sessions::processor::Processor;
use gobby_workflows::event::{ContextPart, HookEvent};
use uuid::Uuid;

use super::{MaterializedActivation, handler, synthetic_session_start};
use crate::agent_workspaces::AgentWorkspaceBinding;
use crate::front_door::hook_runtime::policy::SessionActivation;
use crate::hook_handlers::session_start::materialize::native::{
    register_deferred_transcript, settle_deferred_terminal,
};
use crate::hook_handlers::session_start::terminal_owner::native::NativeTerminalStore;
use crate::hook_handlers::session_start::terminal_owner::{LocalCliProof, TerminalOwner};
use crate::hook_preparation::SessionStartDefinitionActivation;

/// The delivering CLI's terminal: the store a deferred start's bind and context-reuse expiry
/// write through, and the delivery's verified socket peer, whose live CLI alone proves the
/// terminal context the delivery reports.
pub struct CallerTerminal {
    pub store: NativeTerminalStore,
    pub peer: Option<VerifiedSocketPeer>,
}

/// Applies the installed definition when an admitted local session materializes.
pub struct HubMaterializedActivation {
    definition: SessionStartDefinitionActivation,
    pool: Arc<Pool>,
    hub_machine: Uuid,
    terminal: Option<CallerTerminal>,
    processor: Option<Arc<Processor>>,
}

impl HubMaterializedActivation {
    pub fn new(pool: Arc<Pool>, workspace: AgentWorkspaceBinding, hub_machine: Uuid) -> Self {
        Self {
            definition: SessionStartDefinitionActivation::new(
                Arc::clone(&pool),
                workspace,
                hub_machine,
            ),
            pool,
            hub_machine,
            terminal: None,
            processor: None,
        }
    }

    /// Settle the session's terminal through `terminal` before the definition applies.
    pub fn with_caller_terminal(mut self, terminal: CallerTerminal) -> Self {
        self.terminal = Some(terminal);
        self
    }

    pub(crate) fn with_processor(mut self, processor: Option<Arc<Processor>>) -> Self {
        self.processor = processor;
        self
    }
}

impl MaterializedActivation for HubMaterializedActivation {
    /// For a hub-local session: the terminal effects a start owes (the bind, the context-reuse
    /// expiry and the retry it frees), then the installed definition, as Python's
    /// `activate_materialized_session` orders them (materialize.py:272-284, then :300).
    fn activate<'a>(
        &'a self,
        event: &'a mut HookEvent,
        session: &'a SessionRow,
        transcript_path: Option<&'a str>,
        deadline: Instant,
    ) -> BoxFut<'a, Result<Vec<ContextPart>, HandlerError>> {
        Box::pin(async move {
            if session.machine_id == self.hub_machine {
                let start = synthetic_session_start(event, session);
                if let Some(caller) = &self.terminal {
                    let proof = match &caller.peer {
                        Some(peer) => LocalCliProof::from_verified_peer(peer).await,
                        None => None,
                    };
                    let owner = TerminalOwner::new(caller.store.clone(), proof);
                    settle_deferred_terminal(&owner, &start, session.clone()).await?;
                }
                self.definition
                    .reconcile(
                        &start,
                        session.id,
                        Some(session.project_id),
                        Some(EpochScope::Local),
                        deadline,
                    )
                    .await
                    .map_err(|error| handler(format!("{error:?}")))?;
                if let Some(processor) = &self.processor
                    && let Some(path) = transcript_path.filter(|path| !path.is_empty())
                    && register_deferred_transcript(&self.pool, processor, session, path)
                        .await
                        .is_err()
                {
                    tracing::warn!("Failed to register deferred session transcript");
                }
            }
            Ok(Vec::new())
        })
    }
}
