use std::time::Instant;

use gobby_agents::turn::{ResumedTool, enter_wait, resumed_work};
use gobby_core::{hook_ledger::EpochScope, postgres_pool::Pool, route_family::BoxFut};
use gobby_ingress::{
    handlers::{
        skill_interceptor::{SkillInterceptionError, SkillMetadataSource, resolve_skill},
        turns::project_turn_evidence,
    },
    seams::HandlerError,
};
use gobby_sessions::{
    mutate::StatusSink,
    progress::hook_tools::{record_tool_completion, record_tool_start},
};
use gobby_workflows::{
    event::{HookEvent, HookResponse},
    evidence::{receipt::BackgroundReceipt, tool_errors::track_tool_outcome},
    seams::NodeCheckoutBackend,
};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::provider_recovery::{WakeBinding, still_admitted};
use crate::{
    front_door::{
        hook_execution::lanes::TurnComposer,
        hook_runtime::git_operation_ownership::{
            GitOperationError, GitOperationOwnership, GitOperationScope,
        },
    },
    hook_edit_owners::{EditReservationError, HookEditOwner, HookEditScope, is_named_edit},
    hook_handlers::{
        after_tool::AfterToolPorts,
        shell_receipts::{ShellReceiptOwner, ShellWriteLedger},
        tool::{
            BeforeToolAdmission, BeforeToolOwnershipError, BeforeToolPorts, BeforeToolSkillError,
            BeforeToolTurn,
        },
    },
};

pub trait ToolServices: Sync {
    fn resolve_project<'a>(
        &'a self,
        cwd: Option<&'a str>,
    ) -> BoxFut<'a, Result<Option<Uuid>, HandlerError>>;
    fn task_binding<'a>(
        &'a self,
        owner: WakeBinding<'a>,
        event: &'a HookEvent,
        start: bool,
    ) -> BoxFut<'a, Result<(), BeforeToolOwnershipError>>;
    fn schedule_handoff<'a>(
        &'a self,
        owner: WakeBinding<'a>,
        event: &'a HookEvent,
    ) -> BoxFut<'a, Result<(), HandlerError>>;
    fn normalize<'a>(
        &'a self,
        scope: EpochScope,
        event: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<(), HandlerError>>;
}

pub struct NativeTools<'a, B, L> {
    pub pool: &'a Pool,
    pub status: &'a StatusSink,
    pub turns: &'a dyn TurnComposer,
    pub edits: &'a HookEditOwner<'a, B>,
    /// `None` records no shell receipts, so shell writes go unattributed, until the tool
    /// attribution lane supplies an owner.
    pub receipts: Option<&'a ShellReceiptOwner<L>>,
    pub git: GitOperationOwnership<'a>,
    pub services: &'a dyn ToolServices,
    pub skills: &'a dyn SkillMetadataSource,
    pub catalog: &'a str,
    pub admission: BeforeToolAdmission,
    pub binding: Option<WakeBinding<'a>>,
    pub epoch: EpochScope,
    pub deadline: Instant,
}

impl<B, L> NativeTools<'_, B, L> {
    async fn admitted(&self, session: Uuid) -> Result<WakeBinding<'_>, HandlerError> {
        let owner = self
            .binding
            .filter(|binding| binding.session == session)
            .ok_or_else(unavailable)?;
        still_admitted(self.pool, owner)
            .await
            .map_err(|_| unavailable())?
            .then_some(owner)
            .ok_or_else(unavailable)
    }

    async fn after_owner(&self, session: &str) -> Result<WakeBinding<'_>, HandlerError> {
        self.admitted(Uuid::parse_str(session).map_err(|_| unavailable())?)
            .await
    }

    fn edit_scope(&self, owner: WakeBinding<'_>) -> HookEditScope {
        HookEditScope {
            session: owner.session,
            project: owner.scope.project_id,
            machine: owner.scope.machine_id,
            epoch: self.epoch,
            deadline: self.deadline,
        }
    }

    fn correlated(&self, event: &HookEvent) -> HookEvent {
        let mut event = event.clone();
        event.data.remove("verification_execution_id");
        event
            .lifecycle
            .request_id
            .clone_from(&self.admission.execution_id);
        event
    }
}

impl<B: NodeCheckoutBackend + Send + 'static, L: ShellWriteLedger> BeforeToolPorts
    for NativeTools<'_, B, L>
{
    fn admission(&self, _: &HookEvent) -> BeforeToolAdmission {
        self.admission.clone()
    }

    fn resolve_project<'a>(
        &'a self,
        cwd: Option<&'a str>,
    ) -> BoxFut<'a, Result<Option<String>, HandlerError>> {
        Box::pin(async move {
            Ok(self
                .services
                .resolve_project(cwd)
                .await?
                .map(|id| id.to_string()))
        })
    }

    fn bind_grok_subagent<'a>(
        &'a self,
        _: &'a mut HookEvent,
        session: Uuid,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async move {
            self.admitted(session).await?;
            gobby_sessions::inherited_tty_subagent::count_inherited_tty_subagent(
                self.pool, session,
            )
            .await
            .map_err(|_| unavailable())?;
            Ok(())
        })
    }

    fn transition_turn<'a>(
        &'a self,
        event: &'a HookEvent,
        session: Uuid,
        transition: BeforeToolTurn,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async move {
            let owner = self.admitted(session).await?;
            let event = self.correlated(event);
            let evidence = project_turn_evidence(&event).map_err(|_| unavailable())?;
            match transition {
                BeforeToolTurn::EnterWait(kind) => {
                    let token = self
                        .admission
                        .execution_id
                        .as_deref()
                        .ok_or_else(unavailable)?;
                    enter_wait(
                        self.pool,
                        session,
                        kind,
                        token,
                        evidence,
                        self.status.clone(),
                    )
                    .await
                }
                BeforeToolTurn::Start => {
                    resumed_work(
                        self.pool,
                        session,
                        evidence,
                        Some(ResumedTool::Start),
                        self.status.clone(),
                    )
                    .await
                }
                BeforeToolTurn::Finish => {
                    return self
                        .turns
                        .resume(owner, evidence, Some(ResumedTool::Finish))
                        .await
                        .map_err(|_| unavailable());
                }
            }
            .map_err(|_| unavailable())?;
            Ok(())
        })
    }

    fn resolve_skill<'a>(
        &'a self,
        input: &'a Map<String, Value>,
        project: Option<&'a str>,
        session: Option<Uuid>,
    ) -> BoxFut<'a, Result<Option<HookResponse>, BeforeToolSkillError>> {
        Box::pin(async move {
            if let Some(session) = session {
                self.admitted(session)
                    .await
                    .map_err(BeforeToolSkillError::Handler)?;
            }
            resolve_skill(
                input,
                project,
                session,
                Some(self.catalog),
                Some(self.skills),
            )
            .await
            .map_err(|error| match error {
                SkillInterceptionError::Unavailable => BeforeToolSkillError::Unavailable,
                SkillInterceptionError::Handler(error) => BeforeToolSkillError::Handler(error),
            })
        })
    }

    fn record_tool_start<'a>(
        &'a self,
        session: Uuid,
        tool: &'a str,
        input: &'a Value,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async move {
            self.admitted(session).await?;
            record_tool_start(
                Some(self.pool),
                session,
                tool,
                &json!({"tool_input": input}),
            )
            .await;
            Ok(())
        })
    }

    fn start_task_binding<'a>(
        &'a self,
        event: &'a HookEvent,
        session: Uuid,
    ) -> BoxFut<'a, Result<(), BeforeToolOwnershipError>> {
        Box::pin(async move {
            let owner = self
                .admitted(session)
                .await
                .map_err(BeforeToolOwnershipError::Handler)?;
            self.services
                .task_binding(owner, &self.correlated(event), true)
                .await
        })
    }

    fn reserve_edit_path<'a>(
        &'a self,
        event: &'a HookEvent,
        session: Uuid,
    ) -> BoxFut<'a, Result<(), BeforeToolOwnershipError>> {
        Box::pin(async move {
            let owner = self
                .admitted(session)
                .await
                .map_err(BeforeToolOwnershipError::Handler)?;
            self.edits
                .reserve_edit_path(self.edit_scope(owner), &self.correlated(event))
                .await
                .map_err(|error| match error {
                    EditReservationError::Refused(reason) => {
                        BeforeToolOwnershipError::Refused(reason)
                    }
                    EditReservationError::Host(_) => {
                        BeforeToolOwnershipError::Handler(unavailable())
                    }
                })
        })
    }

    fn begin_git_operation<'a>(
        &'a self,
        session: Uuid,
        execution: &'a str,
        roots: &'a [&'a str],
    ) -> BoxFut<'a, Result<bool, BeforeToolOwnershipError>> {
        Box::pin(async move {
            let owner = self
                .admitted(session)
                .await
                .map_err(BeforeToolOwnershipError::Handler)?;
            self.git
                .begin_git_operation_call(git_scope(owner), execution, roots)
                .await
                .map_err(|error| match error {
                    GitOperationError::Refused(reason) => BeforeToolOwnershipError::Refused(reason),
                    GitOperationError::Unavailable => {
                        BeforeToolOwnershipError::Handler(unavailable())
                    }
                })?;
            Ok(!roots.is_empty())
        })
    }

    fn cancel_git_operation<'a>(
        &'a self,
        session: Uuid,
        execution: &'a str,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async move {
            let owner = self.admitted(session).await?;
            self.git
                .cancel_git_operation_call(git_scope(owner), execution)
                .await
                .map_err(|_| unavailable())
        })
    }

    fn release_edit_path<'a>(
        &'a self,
        event: &'a HookEvent,
        session: Uuid,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async move {
            let owner = self.admitted(session).await?;
            self.edits
                .release_edit_path(self.edit_scope(owner), &self.correlated(event))
                .await
                .map_err(|_| unavailable())
        })
    }

    fn complete_task_binding<'a>(
        &'a self,
        event: &'a HookEvent,
        session: Uuid,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async move {
            let owner = self.admitted(session).await?;
            self.services
                .task_binding(owner, &self.correlated(event), false)
                .await
                .map_err(|_| unavailable())
        })
    }

    fn begin_shell_receipt<'a>(
        &'a self,
        event: &'a HookEvent,
        session: Uuid,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async move {
            self.admitted(session).await?;
            let Some(receipts) = self.receipts else {
                return Ok(());
            };
            receipts
                .begin(&self.correlated(event), &session)
                .await
                .map_err(|_| unavailable())
        })
    }
}

impl<B: NodeCheckoutBackend + Send + 'static, L: ShellWriteLedger> AfterToolPorts
    for NativeTools<'_, B, L>
{
    async fn resume_turn(&self, event: &HookEvent, session: &str) {
        let Ok(session) = Uuid::parse_str(session) else {
            return;
        };
        if self
            .transition_turn(event, session, BeforeToolTurn::Finish)
            .await
            .is_err()
        {
            tracing::warn!(%session, "AfterTool turn lifecycle unavailable");
        }
    }

    async fn track_tool_outcome(
        &self,
        event: &HookEvent,
        session: &str,
    ) -> Result<(), HandlerError> {
        let owner = self.after_owner(session).await?;
        track_tool_outcome(self.pool, owner.session, event)
            .await
            .map_err(|_| unavailable())?;
        Ok(())
    }

    async fn record_tool_progress(&self, event: &HookEvent, session: &str, tool: &str) {
        if let Ok(owner) = self.after_owner(session).await {
            record_tool_completion(Some(self.pool), owner.session, tool, &json!(&event.data)).await;
        }
    }

    async fn schedule_handoff_delivery(
        &self,
        event: &HookEvent,
        session: &str,
    ) -> Result<(), HandlerError> {
        let owner = self.after_owner(session).await?;
        self.services
            .schedule_handoff(owner, &self.correlated(event))
            .await
    }

    async fn normalize_tool_fields(&self, event: &mut HookEvent) -> Result<(), HandlerError> {
        self.services.normalize(self.epoch, event).await
    }

    fn is_edit_tool(&self, name: &str) -> bool {
        is_named_edit(name)
    }

    async fn receipt_job_tree(
        &self,
        event: &HookEvent,
        session: &str,
    ) -> Result<Option<String>, HandlerError> {
        let owner = self.after_owner(session).await?;
        let Some(receipts) = self.receipts else {
            return Ok(None);
        };
        receipts
            .receipt_job_tree(&self.correlated(event), &owner.session)
            .await
            .map_err(|_| unavailable())?
            .map(|tree| serde_json::to_string(&tree).map_err(|_| unavailable()))
            .transpose()
    }

    async fn record_worktree_shell_writes(
        &self,
        event: &HookEvent,
        session: &str,
        tree: Option<&str>,
    ) -> Result<(), HandlerError> {
        let owner = self.after_owner(session).await?;
        let Some(receipts) = self.receipts else {
            return Ok(());
        };
        let tree = tree
            .map(serde_json::from_str)
            .transpose()
            .map_err(|_| unavailable())?;
        receipts
            .record_worktree_shell_writes(&self.correlated(event), &owner.session, tree.as_ref())
            .await
            .map_err(|_| unavailable())
    }

    async fn record_file_mutation(
        &self,
        event: &HookEvent,
        session: &str,
        canonical: bool,
    ) -> Result<(), HandlerError> {
        let owner = self.after_owner(session).await?;
        self.edits
            .record_file_mutation(self.edit_scope(owner), &self.correlated(event), canonical)
            .await
            .map_err(|_| unavailable())
    }

    async fn adopt_shell_writes(
        &self,
        event: &HookEvent,
        session: &str,
        tree: Option<&str>,
    ) -> Result<(), HandlerError> {
        let owner = self.after_owner(session).await?;
        let Some(receipts) = self.receipts else {
            return Ok(());
        };
        let tree = tree
            .map(serde_json::from_str)
            .transpose()
            .map_err(|_| unavailable())?;
        receipts
            .adopt_shell_writes(&self.correlated(event), &owner.session, tree.as_ref())
            .await
            .map_err(|_| unavailable())
    }

    async fn release_worktree_edit_calls(
        &self,
        event: &HookEvent,
        session: &str,
    ) -> Result<(), HandlerError> {
        let owner = self.after_owner(session).await?;
        self.edits
            .release_worktree_edit_calls(self.edit_scope(owner), &self.correlated(event))
            .await
            .map_err(|_| unavailable())
    }

    async fn defer_git_operation_call(
        &self,
        session: &str,
        execution: &str,
        receipt: &BackgroundReceipt,
        tree: Option<&str>,
    ) -> Result<(), HandlerError> {
        let owner = self.after_owner(session).await?;
        if self.admission.execution_id.as_deref() != Some(execution) {
            return Ok(());
        }
        let tree = tree
            .map(serde_json::from_str)
            .transpose()
            .map_err(|_| unavailable())?;
        self.git
            .defer_git_operation_call(git_scope(owner), execution, receipt, tree.as_ref())
            .await
            .map_err(|_| unavailable())
    }

    async fn finish_git_operation_call(
        &self,
        session: &str,
        execution: &str,
    ) -> Result<(), HandlerError> {
        let owner = self.after_owner(session).await?;
        if self.admission.execution_id.as_deref() != Some(execution) {
            return Ok(());
        }
        self.git
            .finish_git_operation_call(git_scope(owner), execution)
            .await
            .map_err(|_| unavailable())
    }

    async fn complete_task_bindings(
        &self,
        event: &HookEvent,
        session: &str,
    ) -> Result<(), HandlerError> {
        let owner = self.after_owner(session).await?;
        self.complete_task_binding(event, owner.session).await
    }
}

fn git_scope(owner: WakeBinding<'_>) -> GitOperationScope {
    GitOperationScope {
        session_id: owner.session,
        machine_id: owner.scope.machine_id,
    }
}

fn unavailable() -> HandlerError {
    HandlerError::SeamUnavailable {
        message: "Scoped tool hook owner unavailable".into(),
    }
}
