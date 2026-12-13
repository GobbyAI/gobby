//! Tool enforcement over the state the hub stores.

use std::sync::Arc;

use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_sessions::refs::{SessionReference, resolve_session_ref};
use gobby_sessions::step_instances::{BindingCheck, release_lost_binding, save_step_variables};
use gobby_sessions::store::{RowLock, SessionSelector, session_rows};
use gobby_sessions::variables::StepInstanceMutation;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::condition::HelperError;
use crate::condition::rule_queries::{
    AgentDefinitions, AgentRunRecord, DefinitionRecord, InvalidDefinition, MessageRecord,
    QueryFuture, SessionQueries, SessionRecord, SessionRole,
};

use super::driver::DriverError;
use super::lifecycle::{
    EnforcementDenial, EnforcementInput, StepVerdict, ToolEnforcement, read_error,
};
use super::native_driver::DefinitionReads;
use super::pass::HelperHost;
use super::step_audit::{audit_rows, write};
use super::step_reads::{active_step, bound_task, counted_run, task_id};
use super::step_tools::{BoundTask, StepOutcome, StepQueries, check};

/// The session variable that names the step an ended run left early.
const EARLY_EXIT: &str = "_agent_early_exit_step";

/// What the internal MCP servers register about their tools
/// (`src/gobby/workflows/engine/enforcement_checks.py:951-956`).
pub trait ToolRegistrations: Send + Sync {
    /// Whether an internal server registers the tool as read-only. An unknown server or tool is
    /// not.
    fn is_read_only<'a>(&'a self, server: &'a str, tool: &'a str) -> QueryFuture<'a, bool>;
}

/// Checks tool calls against the session's stored step, and stores what each check leaves.
pub struct HubToolEnforcement {
    pool: Arc<Pool>,
    host: Arc<dyn HelperHost>,
    registrations: Arc<dyn ToolRegistrations>,
    definitions: DefinitionReads,
}

impl ToolEnforcement for HubToolEnforcement {
    fn agent<'a>(
        &'a self,
        _: EnforcementInput<'a>,
        _: bool,
    ) -> BoxFut<'a, Result<Option<EnforcementDenial>, DriverError>> {
        let _ = &self.definitions;
        Box::pin(async { Ok(None) })
    }

    /// The step check (`enforcement_checks.py:529-897`) in one transaction under the session's
    /// step-instance lock. A refusal commits what it counted and audited. An error keeps nothing,
    /// the rewind of a lost binding included, and the caller refuses the call.
    fn step<'a>(
        &'a self,
        input: EnforcementInput<'a>,
    ) -> BoxFut<'a, Result<StepVerdict, DriverError>> {
        Box::pin(async move {
            let Some(session_id) = input.session_id else {
                return Ok(StepVerdict::default());
            };
            let lock = StepInstanceMutation::new(session_id);
            self.pool
                .transaction(Some(&lock), async |txn| {
                    self.locked_step(txn, session_id, input).await
                })
                .await
        })
    }
}

impl HubToolEnforcement {
    /// `host` answers the rule helpers that a before-call handler's `when` names. `definitions`
    /// reads the agent definitions that give a session its authority.
    pub fn new(
        pool: Arc<Pool>,
        host: Arc<dyn HelperHost>,
        registrations: Arc<dyn ToolRegistrations>,
        definitions: DefinitionReads,
    ) -> Self {
        Self {
            pool,
            host,
            registrations,
            definitions,
        }
    }

    async fn locked_step(
        &self,
        txn: &Transaction<'_>,
        session_id: Uuid,
        input: EnforcementInput<'_>,
    ) -> Result<StepVerdict, DriverError> {
        release_lost_binding(
            txn,
            session_id,
            input.variables,
            BindingCheck::Authoritative,
        )
        .await?;
        let Some(step) = active_step(txn, session_id).await? else {
            return Ok(StepVerdict::default());
        };
        let mut reads = TransactionReads {
            txn,
            registrations: &*self.registrations,
        };
        let mut outcome = check(&mut reads, &*self.host, input, &step).await?;

        let mut variables = step.variables.clone();
        let mut changes = Map::new();
        let mut unsaved = false;
        match &mut outcome {
            StepOutcome::Deny(denial) => {
                // The refusal stands when its count cannot be read.
                if let Some(run) = counted_run(txn, session_id).await?
                    && let Ok(counted) = run.count(&mut variables, denial)
                {
                    denial.reason = counted.reason;
                    unsaved = true;
                }
            }
            StepOutcome::Handled { writes, .. } => {
                unsaved = !writes.is_empty();
                variables.extend(writes.iter().cloned());
                changes.extend(writes.iter().cloned());
            }
            StepOutcome::EarlyExit(left) => {
                changes.insert(EARLY_EXIT.to_owned(), json!(left));
            }
            StepOutcome::Admit { .. } | StepOutcome::OwnClaim { .. } => {}
        }
        let cleared = match &outcome {
            StepOutcome::Admit { clears } => clears.as_deref(),
            StepOutcome::OwnClaim { clears } => Some(clears.as_str()),
            StepOutcome::Handled { end, .. } => end.as_deref().ok(),
            StepOutcome::Deny(_) | StepOutcome::EarlyExit(_) => None,
        };
        if let Some(target) = cleared
            && let Some(run) = counted_run(txn, session_id).await?
        {
            unsaved |= run.clear(&mut variables, target);
        }
        if unsaved {
            save_step_variables(txn, session_id, &variables).await?;
        }

        let tool_name = input
            .data
            .get("tool_name")
            .and_then(Value::as_str)
            .unwrap_or_default();
        for row in audit_rows(&step, tool_name, &outcome) {
            write(txn, session_id, &row).await?;
        }
        let denial = match outcome {
            StepOutcome::Deny(denial) => Some(denial),
            StepOutcome::Handled { end, .. } => end.err(),
            _ => None,
        };
        Ok(StepVerdict { denial, changes })
    }
}

/// Lets an error of the check end its transaction and roll it back.
impl From<TransactionError> for DriverError {
    fn from(error: TransactionError) -> Self {
        read_error(error)
    }
}

/// The step check's reads on the check's own transaction, whose lock they run under. The check
/// reads no other session state, so every other read is unavailable.
struct TransactionReads<'q, 't> {
    txn: &'q Transaction<'t>,
    registrations: &'q dyn ToolRegistrations,
}

fn failed(error: impl Into<DriverError>) -> HelperError {
    match error.into() {
        DriverError::DeadlineExceeded => HelperError::Deadline,
        _ => HelperError::Seam,
    }
}

fn unavailable<'a, T>() -> QueryFuture<'a, T> {
    Box::pin(async { Err(HelperError::UnavailableReader) })
}

impl StepQueries for TransactionReads<'_, '_> {
    fn is_read_only_tool<'a>(
        &'a mut self,
        server: &'a str,
        tool: &'a str,
    ) -> QueryFuture<'a, bool> {
        self.registrations.is_read_only(server, tool)
    }

    fn bound_task<'a>(&'a mut self, session_id: &'a str) -> QueryFuture<'a, Option<BoundTask>> {
        Box::pin(async move {
            let session_id = Uuid::parse_str(session_id).map_err(|_| HelperError::Seam)?;
            bound_task(self.txn, session_id).await.map_err(failed)
        })
    }

    fn task_id<'a>(
        &'a mut self,
        reference: &'a str,
        project: &'a str,
    ) -> QueryFuture<'a, Option<String>> {
        Box::pin(async move { task_id(self.txn, reference, project).await.map_err(failed) })
    }
}

impl SessionQueries for TransactionReads<'_, '_> {
    /// `SessionManager.resolve_session_reference`. A reference that names no single session is
    /// `None`; a failed read keeps its kind, because `Exception` would read as another session.
    fn session<'a>(
        &'a mut self,
        reference: &'a str,
        project_id: Option<&'a str>,
    ) -> QueryFuture<'a, Option<SessionRecord>> {
        Box::pin(async move {
            let project = project_id
                .map(Uuid::parse_str)
                .transpose()
                .map_err(|_| HelperError::Seam)?;
            let SessionReference::Found(id) = resolve_session_ref(self.txn, reference, project)
                .await
                .map_err(failed)?
            else {
                return Ok(None);
            };
            let rows = session_rows(self.txn, SessionSelector::SessionIds(&[id]), RowLock::None)
                .await
                .map_err(failed)?;
            Ok(rows.into_iter().next().map(|row| SessionRecord {
                id: row.id.to_string(),
                project_id: Some(row.project_id.to_string()),
                parent_id: row.parent_session_id.map(|id| id.to_string()),
                source: Some(row.source),
                agent_run_id: row.agent_run_id.map(|id| id.to_string()),
                agent_depth: i64::from(row.agent_depth.unwrap_or_default()),
            }))
        })
    }

    fn has_pending_messages<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, bool> {
        unavailable()
    }

    fn has_pending_stop_signal<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, bool> {
        unavailable()
    }

    fn pending_message_count<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, u64> {
        unavailable()
    }

    fn role<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, SessionRole> {
        unavailable()
    }

    fn live_terminal<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, Option<String>> {
        unavailable()
    }

    fn composer<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, String> {
        unavailable()
    }

    fn agent_run<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, Option<AgentRunRecord>> {
        unavailable()
    }

    fn message<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, Option<MessageRecord>> {
        unavailable()
    }

    fn project_context<'a>(
        &'a mut self,
        _: &'a str,
    ) -> QueryFuture<'a, Option<Map<String, Value>>> {
        unavailable()
    }

    fn assigned_run_checkout<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, Option<String>> {
        unavailable()
    }

    fn predecessor_folder_readable<'a>(
        &'a mut self,
        _: &'a str,
        _: &'a str,
    ) -> QueryFuture<'a, bool> {
        unavailable()
    }
}

impl AgentDefinitions for TransactionReads<'_, '_> {
    fn session_definition<'a>(
        &'a mut self,
        _: &'a str,
    ) -> QueryFuture<'a, Option<DefinitionRecord>> {
        unavailable()
    }

    fn named_definition<'a>(
        &'a mut self,
        _: &'a str,
        _: Option<&'a str>,
    ) -> QueryFuture<'a, Option<Result<DefinitionRecord, InvalidDefinition>>> {
        unavailable()
    }
}
