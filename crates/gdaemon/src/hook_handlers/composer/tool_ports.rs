use std::time::{Duration, Instant};

use gobby_agents::turn::ResumedTool;
use gobby_core::{
    hook_ledger::EpochScope,
    postgres_pool::{Pool, PoolError, TransactionError},
    route_family::BoxFut,
    session_variables::SessionVariableError,
};
use gobby_ingress::{
    adapter_execution::HookTiming,
    handlers::{
        skill_interceptor::{SkillInterceptionError, SkillMetadataSource, resolve_skill},
        turns::project_turn_evidence,
    },
    seams::HandlerError,
};
use gobby_sessions::progress::hook_tools::{record_tool_completion, record_tool_start};
use gobby_workflows::{
    event::{HookEvent, HookResponse},
    evidence::{receipt::BackgroundReceipt, tool_errors::track_tool_outcome},
    seams::NodeCheckoutBackend,
};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::provider_recovery::{AdmissionCheckout, WakeBinding, still_admitted_until};
use crate::{
    front_door::{
        hook_execution::lanes::TurnComposer,
        hook_runtime::git_operation_ownership::{
            GitOperationError, GitOperationOwnership, GitOperationScope,
        },
    },
    hook_edit_owners::{
        ClaimSpent, EditReservationError, HookEditOwner, HookEditScope, is_named_edit,
    },
    hook_handlers::{
        after_tool::{AfterToolPorts, FileMutationOutcome},
        shell_receipts::{ShellReceiptOwner, ShellWriteLedger, event_receipt},
        tool::{
            BeforeToolAdmission, BeforeToolOwnershipError, BeforeToolPorts, BeforeToolSkillError,
            BeforeToolTurn,
        },
    },
    startup::readiness::{database_error_class, pool_error_class},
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
    fn complete_shell_binding<'a>(
        &'a self,
        owner: WakeBinding<'a>,
        event: &'a HookEvent,
        _cutoff: Instant,
    ) -> BoxFut<'a, Result<(), BeforeToolOwnershipError>> {
        self.task_binding(owner, event, false)
    }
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
    pub turns: &'a dyn TurnComposer,
    pub edits: &'a HookEditOwner<'a, B>,
    pub receipts: &'a ShellReceiptOwner<L>,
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
    async fn admitted(
        &self,
        session: Uuid,
        operation: &'static str,
    ) -> Result<WakeBinding<'_>, HandlerError> {
        self.admitted_until(session, None, operation).await
    }

    async fn admitted_until(
        &self,
        session: Uuid,
        cutoff: Option<Instant>,
        operation: &'static str,
    ) -> Result<WakeBinding<'_>, HandlerError> {
        let owner = self
            .binding
            .filter(|binding| binding.session == session)
            .ok_or_else(|| refused(session, "session not admitted"))?;
        let started = Instant::now();
        let mut checkout = AdmissionCheckout::default();
        still_admitted_until(self.pool, owner, cutoff, &mut checkout)
            .await
            .map_err(|error| self.admission_failed(session, operation, started, checkout, &error))?
            .then_some(owner)
            .ok_or_else(|| refused(session, "session not admitted"))
    }

    /// Attribute admission failures without recording the query or the driver's text.
    fn admission_failed(
        &self,
        session: Uuid,
        operation: &'static str,
        started: Instant,
        checkout: AdmissionCheckout,
        error: &anyhow::Error,
    ) -> HandlerError {
        let error_class = error_class(error);
        let now = Instant::now();
        let wait = if checkout.attempted {
            checkout.acquired_at.unwrap_or(now).duration_since(started)
        } else {
            Duration::ZERO
        };
        let hold = checkout
            .acquired_at
            .map_or(Duration::ZERO, |acquired| now.duration_since(acquired));
        let pool = self.pool.status();
        let timing = HookTiming::at(started);
        tracing::warn!(
            session_id = %session,
            %error_class,
            owner = "tool_hook_admission",
            operation,
            same_session_wait_ms = timing.map(|(wait, _, _)| wait),
            worker_entry_ms = timing.map(|(_, entry, _)| entry),
            elapsed_to_owner_ms = timing.map(|(_, _, elapsed)| elapsed),
            checkout_attempted = checkout.attempted,
            checkout_wait_ms = %wait.as_millis(),
            checkout_hold_ms = %hold.as_millis(),
            pool_max_size = pool.max_size,
            pool_in_use = pool.size.saturating_sub(pool.available),
            "Scoped tool hook owner failed"
        );
        unavailable()
    }

    /// Logs the failure class and any typed scan durations. The error can carry SQL,
    /// a server message, a command or a path.
    fn failed(&self, error: impl Into<anyhow::Error>) -> HandlerError {
        let error = error.into();
        let error_class = error_class(&error);
        let scan = error.downcast_ref::<crate::hook_handlers::shell_receipts::ShellScanTiming>();
        tracing::warn!(
            session_id = self.binding.map(|binding| tracing::field::display(binding.session)),
            %error_class,
            git_status_elapsed_ms = scan.map(|timing| timing.git_status_elapsed_ms),
            fingerprint_queue_ms = scan.and_then(|timing| timing.fingerprint_queue_ms),
            fingerprint_run_ms = scan.and_then(|timing| timing.fingerprint_run_ms),
            "Scoped tool hook owner failed"
        );
        unavailable()
    }

    async fn after_owner(
        &self,
        session: &str,
        operation: &'static str,
    ) -> Result<WakeBinding<'_>, HandlerError> {
        let session = Uuid::parse_str(session).map_err(|error| self.failed(error))?;
        self.admitted(session, operation).await
    }

    async fn shell_owner(
        &self,
        session: &str,
        cutoff: Instant,
        operation: &'static str,
    ) -> Result<WakeBinding<'_>, HandlerError> {
        let session = Uuid::parse_str(session).map_err(|error| self.failed(error))?;
        self.admitted_until(session, Some(cutoff), operation).await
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

    /// The door-assigned tool call id that keys replay-idempotent writes; never a payload value.
    fn call_id(&self) -> Option<&str> {
        self.admission
            .execution_id
            .as_deref()
            .filter(|id| !id.is_empty())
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
            self.admitted(session, "bind_grok_subagent").await?;
            gobby_sessions::inherited_tty_subagent::count_inherited_tty_subagent(
                self.pool,
                session,
                self.call_id(),
            )
            .await
            .map_err(|error| self.failed(error))?;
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
            let owner = self.admitted(session, "transition_turn").await?;
            let event = self.correlated(event);
            let evidence = project_turn_evidence(&event).map_err(|error| self.failed(error))?;
            match transition {
                BeforeToolTurn::EnterWait(kind) => {
                    if self.admission.execution_id.is_none() {
                        return Err(refused(session, "wait without execution id"));
                    }
                    // The answer resolves the wait by this token, so the wait opens with it.
                    let token = event
                        .lifecycle
                        .wait_token
                        .as_deref()
                        .ok_or_else(|| refused(session, "wait without token"))?;
                    self.turns.enter(owner, kind, token, evidence).await
                }
                BeforeToolTurn::Start => {
                    self.turns
                        .resume(owner, evidence, Some(ResumedTool::Start))
                        .await
                }
                BeforeToolTurn::Finish => {
                    self.turns
                        .resume(owner, evidence, Some(ResumedTool::Finish))
                        .await
                }
            }
            .map_err(|error| self.failed(error))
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
                self.admitted(session, "resolve_skill")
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
                SkillInterceptionError::Unreadable(_) => BeforeToolSkillError::Unreadable,
                SkillInterceptionError::Handler(error) => {
                    // The error can name the skill the tool asked for.
                    tracing::warn!(
                        session_id = session.map(tracing::field::display),
                        reason = %"skill resolution failed",
                        "Scoped tool hook owner failed"
                    );
                    BeforeToolSkillError::Handler(error)
                }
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
            self.admitted(session, "record_tool_start").await?;
            record_tool_start(
                Some(self.pool),
                session,
                tool,
                &json!({"tool_input": input}),
                self.call_id(),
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
                .admitted(session, "start_task_binding")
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
                .admitted(session, "reserve_edit_path")
                .await
                .map_err(BeforeToolOwnershipError::Handler)?;
            self.edits
                .reserve_edit_path(self.edit_scope(owner), &self.correlated(event))
                .await
                .map_err(|error| match error {
                    EditReservationError::Refused(reason) => {
                        BeforeToolOwnershipError::Refused(reason)
                    }
                    EditReservationError::Host(error) => {
                        BeforeToolOwnershipError::Handler(self.failed(error))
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
                .admitted(session, "begin_git_operation")
                .await
                .map_err(BeforeToolOwnershipError::Handler)?;
            self.git
                .begin_git_operation_call(git_scope(owner), execution, roots)
                .await
                .map_err(|error| match error {
                    GitOperationError::Refused(reason) => BeforeToolOwnershipError::Refused(reason),
                    error @ GitOperationError::Unavailable => {
                        BeforeToolOwnershipError::Handler(self.failed(error))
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
            let owner = self.admitted(session, "cancel_git_operation").await?;
            self.git
                .cancel_git_operation_call(git_scope(owner), execution)
                .await
                .map_err(|error| self.failed(error))
        })
    }

    fn release_edit_path<'a>(
        &'a self,
        event: &'a HookEvent,
        session: Uuid,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async move {
            let owner = self.admitted(session, "release_edit_path").await?;
            self.edits
                .release_edit_path(self.edit_scope(owner), &self.correlated(event))
                .await
                .map_err(|error| self.failed(error))
        })
    }

    fn complete_task_binding<'a>(
        &'a self,
        event: &'a HookEvent,
        session: Uuid,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async move {
            let owner = self.admitted(session, "complete_task_binding").await?;
            self.services
                .task_binding(owner, &self.correlated(event), false)
                .await
                // The service logged its own failure.
                .map_err(|_| unavailable())
        })
    }

    fn begin_shell_receipt<'a>(
        &'a self,
        event: &'a HookEvent,
        session: Uuid,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async move {
            self.admitted(session, "begin_shell_receipt").await?;
            self.receipts
                .begin(&self.correlated(event), &session)
                .await
                .map_err(|error| self.failed(error))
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
        let owner = self.after_owner(session, "track_tool_outcome").await?;
        track_tool_outcome(self.pool, owner.session, &self.correlated(event))
            .await
            .map_err(|error| self.failed(error))?;
        Ok(())
    }

    async fn record_tool_progress(
        &self,
        event: &HookEvent,
        session: &str,
        tool: &str,
    ) -> Result<(), HandlerError> {
        let owner = self.after_owner(session, "record_tool_progress").await?;
        record_tool_completion(
            Some(self.pool),
            owner.session,
            tool,
            &json!(&event.data),
            self.call_id(),
        )
        .await
        .map_err(|error| self.failed(error))
    }

    async fn schedule_handoff_delivery(
        &self,
        event: &HookEvent,
        session: &str,
    ) -> Result<(), HandlerError> {
        let owner = self
            .after_owner(session, "schedule_handoff_delivery")
            .await?;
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
        let Some(output) = event_receipt(event).and_then(|receipt| receipt.output_path) else {
            return Ok(None);
        };
        let cutoff = self.receipts.cutoff(self.deadline);
        let owner = self
            .shell_owner(session, cutoff, "receipt_job_tree")
            .await?;
        self.receipts
            .receipt_job_tree_until(output, &owner.session, Some(cutoff))
            .await
            .map_err(|error| self.failed(error))?
            .map(|tree| serde_json::to_string(&tree).map_err(|error| self.failed(error)))
            .transpose()
    }

    async fn record_worktree_shell_writes(
        &self,
        event: &HookEvent,
        session: &str,
        tree: Option<&str>,
    ) -> Result<(), HandlerError> {
        let cutoff = self.receipts.cutoff(self.deadline);
        let owner = self
            .shell_owner(session, cutoff, "record_worktree_shell_writes")
            .await?;
        let tree = tree
            .map(serde_json::from_str)
            .transpose()
            .map_err(|error| self.failed(error))?;
        self.receipts
            .record_worktree_shell_writes_until(
                &self.correlated(event),
                &owner.session,
                tree.as_ref(),
                Some(cutoff),
            )
            .await
            .map_err(|error| self.failed(error))
    }

    async fn record_file_mutation(
        &self,
        event: &HookEvent,
        session: &str,
        canonical: bool,
    ) -> Result<FileMutationOutcome, HandlerError> {
        let owner = self.after_owner(session, "record_file_mutation").await?;
        match self
            .edits
            .record_file_mutation(self.edit_scope(owner), &self.correlated(event), canonical)
            .await
        {
            Ok(()) => Ok(FileMutationOutcome::Completed),
            Err(error) if error.is::<ClaimSpent>() => Ok(FileMutationOutcome::ClaimUnsettled),
            Err(error) => Err(self.failed(error)),
        }
    }

    async fn adopt_shell_writes(
        &self,
        event: &HookEvent,
        session: &str,
        tree: Option<&str>,
    ) -> Result<(), HandlerError> {
        let cutoff = self.receipts.cutoff(self.deadline);
        let owner = self
            .shell_owner(session, cutoff, "adopt_shell_writes")
            .await?;
        let tree = tree
            .map(serde_json::from_str)
            .transpose()
            .map_err(|error| self.failed(error))?;
        self.receipts
            .adopt_shell_writes_until(
                &self.correlated(event),
                &owner.session,
                tree.as_ref(),
                Some(cutoff),
            )
            .await
            .map_err(|error| self.failed(error))
    }

    async fn mark_credit_owed(&self, event: &HookEvent, session: &str) -> Result<(), HandlerError> {
        // The settlement cutoff may have passed, so the delivery's own deadline bounds it.
        let owner = self
            .shell_owner(session, self.deadline, "mark_credit_owed")
            .await?;
        self.receipts
            .mark_credit_owed(owner.session, &self.correlated(event), self.deadline)
            .await
            .map_err(|error| self.failed(error))
    }

    async fn release_worktree_edit_calls(
        &self,
        event: &HookEvent,
        session: &str,
    ) -> Result<(), HandlerError> {
        // Ends at the work cutoff, so the reserve stays for closing the call.
        let cutoff = self.receipts.cutoff(self.deadline);
        let owner = self
            .shell_owner(session, cutoff, "release_worktree_edit_calls")
            .await?;
        let scope = HookEditScope {
            deadline: cutoff,
            ..self.edit_scope(owner)
        };
        self.edits
            .release_worktree_edit_calls(scope, &self.correlated(event))
            .await
            .map_err(|error| self.failed(error))
    }

    async fn defer_git_operation_call(
        &self,
        session: &str,
        execution: &str,
        receipt: &BackgroundReceipt,
        tree: Option<&str>,
    ) -> Result<(), HandlerError> {
        let owner = self
            .after_owner(session, "defer_git_operation_call")
            .await?;
        if self.admission.execution_id.as_deref() != Some(execution) {
            return Ok(());
        }
        let tree = tree
            .map(serde_json::from_str)
            .transpose()
            .map_err(|error| self.failed(error))?;
        self.git
            .defer_git_operation_call(git_scope(owner), execution, receipt, tree.as_ref())
            .await
            .map_err(|error| self.failed(error))
    }

    async fn finish_git_operation_call(
        &self,
        session: &str,
        execution: &str,
    ) -> Result<(), HandlerError> {
        let owner = self
            .after_owner(session, "finish_git_operation_call")
            .await?;
        if self.admission.execution_id.as_deref() != Some(execution) {
            return Ok(());
        }
        self.git
            .finish_git_operation_call(git_scope(owner), execution)
            .await
            .map_err(|error| self.failed(error))
    }

    async fn complete_task_bindings(
        &self,
        event: &HookEvent,
        session: &str,
    ) -> Result<(), HandlerError> {
        if event.data.get("tool_name").and_then(Value::as_str) == Some("Bash") {
            // The settlement cutoff keeps its reserve for this step, so the delivery's own
            // deadline bounds it.
            let owner = self
                .shell_owner(session, self.deadline, "complete_task_bindings")
                .await?;
            return self
                .services
                .complete_shell_binding(owner, &self.correlated(event), self.deadline)
                .await
                // The service logged its own failure.
                .map_err(|_| unavailable());
        }
        let owner = self.after_owner(session, "complete_task_bindings").await?;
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

/// Logs the fixed reason of a refusal that no error explains.
fn refused(session: Uuid, reason: &'static str) -> HandlerError {
    tracing::warn!(session_id = %session, %reason, "Scoped tool hook owner failed");
    unavailable()
}

fn error_class(error: &anyhow::Error) -> String {
    error
        .chain()
        .find_map(|cause| {
            // Transparent wrappers do not show the error they wrap in the chain.
            let transaction = match cause.downcast_ref() {
                Some(SessionVariableError::Transaction(error)) => Some(error),
                _ => cause.downcast_ref(),
            };
            match transaction {
                Some(TransactionError::Pool(error)) => Some(pool_error_class(error).into()),
                Some(
                    TransactionError::Server(error) | TransactionError::IndeterminateCommit(error),
                ) => Some(database_error_class(error)),
                Some(TransactionError::DeadlinePassed) => Some("hook cutoff expired".into()),
                Some(_) => Some("transaction error".into()),
                None => cause
                    .downcast_ref::<PoolError>()
                    .map(|error| pool_error_class(error).into())
                    .or_else(|| cause.downcast_ref().map(database_error_class)),
            }
        })
        .unwrap_or_else(|| "other".into())
}
