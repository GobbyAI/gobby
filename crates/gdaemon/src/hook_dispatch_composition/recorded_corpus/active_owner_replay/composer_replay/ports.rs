//! Isolated replay boundaries for provider and host services absent from the corpus.

use std::path::PathBuf;

use super::*;
use crate::{
    hook_handlers::{
        agent::AgentPrompts,
        compaction::{
            CompactionAttention, CompactionEffect, CompactionSession, CompactionSummaries,
            CompactionTarget, CompactionTerminal,
        },
        composer::{
            agent_ports::{AgentHostServices, AgentPromptEffects},
            compaction_ports::CompactTaskContext,
            end_ports::{EndRun, EndServices},
            observation_ports::UsageBroadcast,
            provider_recovery::{WakeBinding, WakeSerializer},
            stop_ports::StopTerminal,
            tool_ports::ToolServices,
            worktree_ports::WorktreeServices,
        },
        session_end::{SessionEndStep, SessionEndTerminal},
        session_start::response::{StartEffect, context_variables::UserProfileReader},
        shell_receipts::{OwnedPath, ShellCheckout, ShellEdits, ShellWriteLedger},
        tool::BeforeToolOwnershipError,
        worktree::{
            CreateCheckout, CreateProject, Effect, PinnedBase, Record, WorktreeFailure,
            native::{Owner, Registry},
            setup::{
                ProviderHookError, ProviderHookInstalled, ProviderHookInstaller,
                ProviderHookRequest,
            },
        },
    },
    hook_session_end::SessionEndTermination,
};
use gobby_agents::{
    host::{AttentionHost, NodeComposer, WakeEffect, WakeState, WakeTerminal},
    messaging::wake::WebChatWake,
    termination::EndedRunAction,
    turn::QueuedPromptObservation,
};
use gobby_core::{domain_error::DomainError, postgres_pool::Transaction};
use gobby_ingress::{
    handlers::skill_interceptor::{InstalledSkill, SkillInterceptionError, SkillMetadataSource},
    sessions::lookup::BoundSession,
};
use gobby_sessions::model::SessionRow;
use gobby_workflows::{event::WaitResolution, normalize::normalize_tool_fields};

pub(super) fn unavailable() -> HandlerError {
    HandlerError::SeamUnavailable {
        message: "Replay host service unavailable".into(),
    }
}

pub(super) struct ReplayHost<'a> {
    pub checkout: &'a Path,
    pub project: Uuid,
    pub fault: Option<&'a ReplayFault>,
}

impl UserProfileReader for ReplayHost<'_> {
    fn read(&self) -> StartEffect<'_, String> {
        Box::pin(async { Ok(String::new()) })
    }
}

impl AgentPromptEffects for ReplayHost<'_> {
    fn composer_submitted<'a>(
        &'a self,
        _: WakeBinding<'a>,
        _: &'a HookEvent,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async { Ok(()) }) // no terminal composer in a recorded delivery
    }

    fn bind_task_turn<'a>(
        &'a self,
        _: WakeBinding<'a>,
        _: &'a HookEvent,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async { Ok(()) }) // the corpus has no admitted task turn
    }

    fn clear_background_waits<'a>(
        &'a self,
        _: WakeBinding<'a>,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async { Ok(()) })
    }
}

impl AgentHostServices for ReplayHost<'_> {
    fn report_attention<'a>(
        &'a self,
        _: WakeBinding<'a>,
        _: &'a HookEvent,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async { Ok(()) })
    }

    fn dispatch_summary<'a>(&'a self, _: WakeBinding<'a>) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async { Err(unavailable()) })
    }
}

impl AgentPrompts for ReplayHost<'_> {
    fn help<'a>(
        &'a self,
        _: &'a HookEvent,
        _: Option<Uuid>,
        _: Option<&'a SessionRow>,
        _: &'a str,
    ) -> BoxFut<'a, Result<String, HandlerError>> {
        Box::pin(async { Err(unavailable()) })
    }

    fn intercept_skill<'a>(
        &'a self,
        _: &'a HookEvent,
        _: Option<Uuid>,
        _: Option<&'a SessionRow>,
        _: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, HandlerError>> {
        Box::pin(async { Ok(None) })
    }
}

impl SkillMetadataSource for ReplayHost<'_> {
    fn installed(
        &self,
        _: Option<Uuid>,
        _: bool,
    ) -> BoxFut<'_, Result<Vec<InstalledSkill>, SkillInterceptionError>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn exclusions(
        &self,
        _: Uuid,
        _: Option<Uuid>,
    ) -> BoxFut<'_, Result<Vec<String>, HandlerError>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

impl UsageBroadcast for ReplayHost<'_> {
    fn publish<'a>(&'a self, _: WakeBinding<'a>, _: Option<&'a str>) -> BoxFut<'a, ()> {
        Box::pin(async {})
    }
}

impl CompactTaskContext for ReplayHost<'_> {
    fn current_context<'a>(&'a self, _: &'a SessionRow) -> CompactionEffect<'a, Option<String>> {
        Box::pin(async { Ok(None) })
    }
}

impl CompactionAttention for ReplayHost<'_> {
    fn publish<'a>(&'a self, _: CompactionTarget, _: &'a BoundSession) -> CompactionEffect<'a> {
        Box::pin(async move {
            self.fault
                .and_then(|fault| fault.handler_error(FaultPort::CompactionAttention))
                .map_or(Ok(()), Err)
        })
    }
}

impl CompactionSummaries for ReplayHost<'_> {
    fn schedule<'a>(&'a self, _: CompactionTarget, _: &'a HookEvent) -> CompactionEffect<'a> {
        Box::pin(async { Err(unavailable()) })
    }
}

impl CompactionTerminal for ReplayHost<'_> {
    fn record_submit(&self, _: CompactionTarget) -> CompactionEffect<'_> {
        Box::pin(async { Ok(()) })
    }
    fn watch_codex_compact(&self, _: CompactionTarget) -> CompactionEffect<'_> {
        Box::pin(async { Ok(()) })
    }
    fn notify_compact_boundary<'a>(
        &'a self,
        _: CompactionTarget,
        _: &'a CompactionSession,
    ) -> CompactionEffect<'a> {
        Box::pin(async { Ok(()) })
    }
    fn continue_handoff<'a>(
        &'a self,
        _: CompactionTarget,
        _: &'a CompactionSession,
    ) -> CompactionEffect<'a> {
        Box::pin(async { Err(unavailable()) })
    }
}

impl ToolServices for ReplayHost<'_> {
    fn resolve_project<'a>(
        &'a self,
        _: Option<&'a str>,
    ) -> BoxFut<'a, Result<Option<Uuid>, HandlerError>> {
        Box::pin(async { Ok(Some(self.project)) })
    }

    fn task_binding<'a>(
        &'a self,
        _: WakeBinding<'a>,
        _: &'a HookEvent,
        _: bool,
    ) -> BoxFut<'a, Result<(), BeforeToolOwnershipError>> {
        Box::pin(async { Ok(()) })
    }

    fn schedule_handoff<'a>(
        &'a self,
        _: WakeBinding<'a>,
        _: &'a HookEvent,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async move {
            self.fault
                .and_then(|fault| fault.handler_error(FaultPort::ScheduleHandoff))
                .map_or(Ok(()), Err)
        })
    }

    fn normalize<'a>(&'a self, event: &'a mut HookEvent) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async {
            let local = LocalCheckout::default();
            let mut backend = ScriptedCheckout::default();
            let mut reads = CheckoutReads::new(
                EpochScope::Local,
                self.checkout.to_str().ok_or_else(unavailable)?,
                &local,
                &mut backend,
            );
            normalize_tool_fields(
                &mut reads,
                &mut event.data,
                event.source == SessionSource::Claude,
            )
            .map_err(|_| unavailable())
        })
    }
}

impl ShellWriteLedger for &ReplayHost<'_> {
    async fn claimed_paths(
        &self,
        _: &Transaction<'_>,
        _: ShellCheckout<'_>,
    ) -> anyhow::Result<BTreeMap<String, OwnedPath>> {
        Ok(BTreeMap::new())
    }
    async fn held_paths(
        &self,
        _: &Transaction<'_>,
        _: ShellCheckout<'_>,
        _: &BTreeSet<String>,
    ) -> anyhow::Result<BTreeSet<String>> {
        Ok(BTreeSet::new())
    }
    async fn record(&self, _: &Transaction<'_>, _: ShellEdits<'_>) -> anyhow::Result<()> {
        anyhow::bail!("Replay has no task-owned shell edits")
    }
}

impl EndServices for ReplayHost<'_> {
    fn apply<'a>(
        &'a self,
        _: WakeBinding<'a>,
        step: SessionEndStep<'a>,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async move {
            match step {
                SessionEndStep::MarkRecentlyHandled
                | SessionEndStep::UnbindEpicWorkspace
                | SessionEndStep::ReleasePlanningLocks => Ok(()),
                _ => Err(unavailable()),
            }
        })
    }
    fn attested_turns<'a>(&'a self, _: WakeBinding<'a>) -> BoxFut<'a, Result<u32, HandlerError>> {
        Box::pin(async { Ok(0) })
    }
    fn workflow_cleanup_available(&self) -> Result<bool, HandlerError> {
        self.fault
            .and_then(|fault| fault.handler_error(FaultPort::Cleanup))
            .map_or(Ok(false), Err)
    }
    fn live_terminal<'a>(
        &'a self,
        _: WakeBinding<'a>,
    ) -> BoxFut<'a, Result<Option<SessionEndTerminal>, HandlerError>> {
        Box::pin(async { Ok(None) })
    }
    fn admit_run<'a>(
        &'a self,
        _: WakeBinding<'a>,
    ) -> BoxFut<'a, Result<Option<EndRun<'a>>, HandlerError>> {
        Box::pin(async { Ok(None) })
    }
    fn termination(&self, _: Option<u32>) -> SessionEndTermination<'_> {
        SessionEndTermination {
            action: EndedRunAction::Complete,
            result: None,
            tool_calls_count: 0,
            turns_used: 0,
            sandbox_violations: None,
            held_terminals: &[],
        }
    }
}

#[derive(Default)]
pub(super) struct ReplayTerminal(Arc<tokio::sync::Mutex<()>>);

impl WakeSerializer for ReplayTerminal {
    fn lock(&self, _: Uuid) -> BoxFut<'_, anyhow::Result<tokio::sync::OwnedMutexGuard<()>>> {
        Box::pin(async { Ok(Arc::clone(&self.0).lock_owned().await) })
    }
}

impl StopTerminal for ReplayTerminal {
    fn queued_prompt<'a>(
        &'a self,
        _: WakeBinding<'a>,
    ) -> BoxFut<'a, anyhow::Result<Option<QueuedPromptObservation>>> {
        Box::pin(async { Ok(None) })
    }
    fn record_submit<'a>(
        &'a self,
        _: WakeBinding<'a>,
        _: DateTime<Utc>,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        Box::pin(async { Ok(()) })
    }
    fn close_wait<'a>(
        &'a self,
        _: WakeBinding<'a>,
        _: WaitResolution,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        Box::pin(async { Ok(()) })
    }
    fn staged_handoff<'a>(
        &'a self,
        _: WakeBinding<'a>,
        _: &'a HookEvent,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        Box::pin(async { Ok(()) })
    }
    fn hold_composer<'a>(&'a self, _: WakeBinding<'a>) -> BoxFut<'a, anyhow::Result<()>> {
        Box::pin(async { Ok(()) })
    }
}

impl AttentionHost for ReplayTerminal {
    fn wake_state(&self, _: Uuid) -> BoxFut<'_, Result<Option<WakeState>, DomainError>> {
        Box::pin(async { Ok(None) })
    }
    fn lock_terminal<'a>(&'a self, _: &'a str) -> BoxFut<'a, Option<Box<dyn WakeTerminal + 'a>>> {
        Box::pin(async { None })
    }
    fn node_composer<'a>(&'a self, _: &'a str, _: &'a str) -> BoxFut<'a, NodeComposer> {
        Box::pin(async { NodeComposer::Unknown })
    }
    fn wake_sdk<'a>(&'a self, _: Uuid, _: &'a str) -> BoxFut<'a, WakeEffect> {
        Box::pin(async { WakeEffect::Refused("No replay SDK") })
    }
    fn record_wake(&self, _: Uuid, _: DateTime<Utc>) -> BoxFut<'_, ()> {
        Box::pin(async {})
    }
}

impl WebChatWake for ReplayTerminal {
    fn wake_web_chat(&self, _: Uuid) -> BoxFut<'_, WakeEffect> {
        Box::pin(async { WakeEffect::Refused("No replay web chat") })
    }
}

impl ProviderHookInstaller for ReplayTerminal {
    fn install(
        &self,
        request: &ProviderHookRequest,
    ) -> Result<ProviderHookInstalled, ProviderHookError> {
        Err(ProviderHookError::UnsupportedProvider(
            request.provider.clone(),
        ))
    }
}

fn registry_unavailable() -> WorktreeFailure {
    WorktreeFailure("No matching replay worktree registration".into())
}

impl Registry for ReplayHost<'_> {
    type Permit<'a>
        = ()
    where
        Self: 'a;

    fn acquire<'a>(&'a self, _: Owner, _: &Path, _: Option<Uuid>) -> Effect<Self::Permit<'a>> {
        Err(registry_unavailable())
    }
    fn clean_cargo(&self, _: Owner, _: &Record) -> Effect<()> {
        Err(registry_unavailable())
    }
    fn replace(&self, _: Owner, _: Option<&Record>, _: &CreateCheckout<'_>) -> Effect<Uuid> {
        Err(registry_unavailable())
    }
}

impl WorktreeServices for ReplayHost<'_> {
    fn project<'a>(&'a self, _: Option<&'a Path>) -> BoxFut<'a, Effect<Option<CreateProject>>> {
        Box::pin(async {
            Ok(Some(CreateProject {
                repo: self.checkout.to_owned(),
                project_id: Some(self.project),
            }))
        })
    }
    fn base<'a>(&'a self, _: &'a CreateProject) -> BoxFut<'a, Effect<PinnedBase>> {
        Box::pin(async { Err(registry_unavailable()) })
    }
    fn branch<'a>(&'a self, _: Uuid, _: &'a str) -> BoxFut<'a, Option<Record>> {
        Box::pin(async { None })
    }
    fn checkout_head<'a>(
        &'a self,
        _: &'a CreateProject,
        _: &'a Record,
    ) -> BoxFut<'a, Effect<Option<String>>> {
        Box::pin(async { Err(registry_unavailable()) })
    }
    fn branch_tip<'a>(
        &'a self,
        _: &'a CreateProject,
        _: &'a str,
    ) -> BoxFut<'a, Effect<Option<String>>> {
        Box::pin(async { Err(registry_unavailable()) })
    }
    fn delete(&self, _: Uuid) -> BoxFut<'_, Effect<()>> {
        Box::pin(async { Err(registry_unavailable()) })
    }
    fn copy_metadata<'a>(&'a self, _: &'a CreateCheckout<'a>) -> BoxFut<'a, Effect<()>> {
        Box::pin(async { Err(registry_unavailable()) })
    }
    fn repo<'a>(&'a self, _: &'a Path) -> BoxFut<'a, Option<PathBuf>> {
        Box::pin(async { Some(self.checkout.to_owned()) })
    }
    fn foreign<'a>(&'a self, _: &'a Path) -> BoxFut<'a, Effect<bool>> {
        Box::pin(async { Ok(false) })
    }
    fn record<'a>(&'a self, _: &'a Path) -> BoxFut<'a, Effect<Option<Record>>> {
        Box::pin(async { Ok(None) })
    }
    fn registration_gone<'a>(&'a self, _: &'a Path, _: &'a Record) -> BoxFut<'a, Effect<bool>> {
        Box::pin(async { Ok(true) })
    }
    fn occupied<'a>(
        &'a self,
        _: &'a Path,
        _: Option<Uuid>,
        _: Option<Uuid>,
    ) -> BoxFut<'a, Effect<bool>> {
        Box::pin(async { Ok(false) })
    }
}
