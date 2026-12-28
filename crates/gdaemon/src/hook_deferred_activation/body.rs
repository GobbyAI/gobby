use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use gobby_core::admission::VerifiedSocketPeer;
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_ingress::seams::HandlerError;
use gobby_sessions::hook_rows::{HookRows, start_refresh::StartFact};
use gobby_sessions::model::SessionRow;
use gobby_sessions::mutate::StatusSink;
use gobby_sessions::processor::Processor;
use gobby_workflows::event::{ContextPart, HookEvent};
use uuid::Uuid;

use super::{MaterializedActivation, handler, synthetic_session_start};
use crate::agent_workspaces::AgentWorkspaceBinding;
use crate::front_door::hook_runtime::policy::SessionActivation;
use crate::hook_handlers::session_start::admission::StartRow;
use crate::hook_handlers::session_start::admission::native::start_row;
use crate::hook_handlers::session_start::materialize::native::{
    register_current_transcript, settle_deferred_terminal, start_target,
};
use crate::hook_handlers::session_start::response::context_variables::{
    HubProfile, seed_user_profile,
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
    status: StatusSink,
    hub_machine: Uuid,
    terminal: Option<CallerTerminal>,
    processor: Option<Arc<Processor>>,
    profile_home: Option<PathBuf>,
}

impl HubMaterializedActivation {
    pub fn new(
        pool: Arc<Pool>,
        workspace: AgentWorkspaceBinding,
        hub_machine: Uuid,
        status: StatusSink,
    ) -> Self {
        Self {
            definition: SessionStartDefinitionActivation::new(
                Arc::clone(&pool),
                workspace,
                hub_machine,
            ),
            pool,
            status,
            hub_machine,
            terminal: None,
            processor: None,
            profile_home: None,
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

    pub(crate) fn with_profile_home(mut self, home: PathBuf) -> Self {
        self.profile_home = Some(home);
        self
    }

    async fn seed_start_facts(&self, row: &StartRow) {
        let rows = HookRows::new(&self.pool, &self.status, None, self.hub_machine);
        if rows
            .settle_start_fact(start_target(row), StartFact::IndexAvailable)
            .await
            .is_err()
        {
            tracing::warn!("Failed to seed deferred session code index availability");
        }
        if rows
            .settle_start_fact(start_target(row), StartFact::ParentTurn)
            .await
            .is_err()
        {
            tracing::warn!("Failed to seed deferred session parent turn");
        }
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
                let identity = start_row(session.clone());
                if let Some(row) = &identity {
                    self.seed_start_facts(row).await;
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
                if let Some(row) = &identity {
                    if let Some(home) = &self.profile_home
                        && seed_user_profile(&self.pool, row, &HubProfile(home))
                            .await
                            .is_err()
                    {
                        tracing::warn!("Failed to seed deferred session user profile");
                    }
                    if let Some(processor) = &self.processor
                        && let Some(path) = transcript_path.filter(|path| !path.is_empty())
                        && register_current_transcript(&self.pool, processor, row, path)
                            .await
                            .is_err()
                    {
                        tracing::warn!("Failed to register deferred session transcript");
                    }
                }
            }
            Ok(Vec::new())
        })
    }
}
