//! Tool enforcement over the state the hub stores.

use std::sync::Arc;

use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_sessions::refs::{SessionReference, resolve_session_ref};
use gobby_sessions::step_instances::{BindingCheck, release_lost_binding, save_step_variables};
use gobby_sessions::store::{RowLock, SessionSelector, session_rows};
use gobby_sessions::variables::{StepInstanceMutation, effective_agent_role, holds_seat};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::condition::helpers::sessions::{HelperQueries, Reads};
use crate::condition::helpers::{self, call_session_helper, call_task_helper};
use crate::condition::rule_queries::{
    AgentDefinitions, AgentRunRecord, DefinitionRecord, InvalidDefinition, MessageRecord,
    QueryFuture, SessionQueries, SessionRecord, SessionRole, TaskQueries,
};
use crate::condition::{Args, HelperError, HelperFuture};

use super::agent_limits;
use super::agent_tools::{self, AuthorityQueries};
use super::definition_binding::unresolved_definition;
use super::driver::{DriverError, PassProject};
use super::lifecycle::{
    EnforcementDenial, EnforcementInput, StepVerdict, ToolEnforcement, read_error,
};
use super::native_driver::DefinitionReads;
use super::pass::{CheckoutHelpers, HelperContext, HelperHost};
use super::step_audit::{audit_rows, write};
use super::step_reads::{active_step, bound_task, counted_run, task_id};
use super::step_tools::{BoundTask, StepOutcome, StepQueries, check};

/// The session variable that names the step an ended run left early.
const EARLY_EXIT: &str = "_agent_early_exit_step";

/// What the internal MCP servers register about their tools
/// (`src/gobby/workflows/engine/enforcement_checks.py:951-956`).
pub trait ToolRegistrations: Send + Sync {
    /// Whether an internal server registers the tool as read-only and does not declare it
    /// not nested-callable. Such a tool is admitted past a step's MCP list. Python admits on the
    /// read-only flag alone (`docs/port/record.md`). An unknown server or tool is not.
    fn is_read_only<'a>(&'a self, server: &'a str, tool: &'a str) -> QueryFuture<'a, bool>;
}

/// Ends an agent run that its own refusals blocked (`enforcement_checks.py:285-318`).
pub trait RunTermination: Send + Sync {
    /// Fail the run with `error`. The refusal is stored by then and stands on an error here. Each
    /// further identical refusal of a run that is still active asks again. This stops the agent whose
    /// call is being refused, so the refusal may never reach it.
    fn fail<'a>(&'a self, run_id: &'a str, error: &'a str) -> BoxFut<'a, Result<(), DriverError>>;
}

/// Builds the session reads that a handler's `when` calls, in the step check's transaction and
/// for its verified project.
pub type SessionHelperReads = Arc<
    dyn for<'t> Fn(&'t Transaction<'_>, Uuid) -> Box<dyn HelperQueries + Send + 't> + Send + Sync,
>;

/// Builds the task reads that a handler's `when` calls, in the step check's transaction and for
/// its verified project.
pub type TaskHelperReads = Arc<
    dyn for<'t> Fn(&'t Transaction<'_>, Uuid) -> Box<dyn TaskQueries + Send + 't> + Send + Sync,
>;

struct HelperReads {
    sessions: SessionHelperReads,
    tasks: TaskHelperReads,
}

/// Checks tool calls against the session's stored step, and stores what each check leaves.
pub struct HubToolEnforcement {
    pool: Arc<Pool>,
    host: Arc<dyn HelperHost>,
    registrations: Arc<dyn ToolRegistrations>,
    definitions: DefinitionReads,
    runs: Arc<dyn RunTermination>,
    helper_reads: Option<HelperReads>,
}

/// The host a handler's `when` sees once the caller supplies helper reads. Session and task
/// helpers, and task references, answer from reads built in the check's transaction for the
/// verified project (`_build_allowed_funcs` gives Python's handlers the task and session
/// managers). Without a project they are unavailable, and no read is built. They never reach the
/// caller's host, which answers every other name.
struct ReadingHost<'a, 't> {
    host: &'a dyn HelperHost,
    reads: &'a HelperReads,
    txn: &'a Transaction<'t>,
    project: PassProject,
}

impl ReadingHost<'_, '_> {
    fn project(&self) -> Result<Uuid, HelperError> {
        match self.project {
            PassProject::Project(id) => Ok(id),
            PassProject::GlobalOnly => Err(HelperError::UnavailableReader),
        }
    }
}

fn is_read_helper(name: &str) -> bool {
    helpers::is_session_helper(name) || helpers::is_task_helper(name)
}

impl HelperHost for ReadingHost<'_, '_> {
    fn has_function(&self, name: &str) -> bool {
        is_read_helper(name) || self.host.has_function(name)
    }

    fn task_id<'a>(&'a self, reference: &'a str) -> QueryFuture<'a, Option<String>> {
        Box::pin(async move {
            let mut tasks = (self.reads.tasks)(self.txn, self.project()?);
            tasks.task_id(reference).await
        })
    }

    fn rule_now(&self) -> Result<chrono::DateTime<chrono::Utc>, HelperError> {
        self.host.rule_now()
    }

    fn call<'a>(
        &'a self,
        context: HelperContext<'a>,
        name: &'a str,
        args: Args,
    ) -> HelperFuture<'a> {
        if !is_read_helper(name) {
            return self.host.call(context, name, args);
        }
        Box::pin(async move {
            let project = self.project()?;
            let answer = if helpers::is_session_helper(name) {
                let mut queries = (self.reads.sessions)(self.txn, project);
                call_session_helper(&mut Reads::new(&mut *queries), name, &args).await
            } else {
                let mut queries = (self.reads.tasks)(self.txn, project);
                call_task_helper(&mut *queries, name, &args).await
            };
            answer.unwrap_or(Err(HelperError::Exception))
        })
    }
}

/// A run that its third identical refusal ends, and the error it fails with.
struct BlockedRun {
    run_id: String,
    error: String,
}

impl ToolEnforcement for HubToolEnforcement {
    /// The unresolved-definition check, then the agent check (`enforcement_checks.py:378-527`),
    /// which runs only on known limits. All read outside the session's step-instance lock; only
    /// the count of a refusal takes it.
    fn agent<'a>(
        &'a self,
        input: EnforcementInput<'a>,
        base_merge_write: bool,
    ) -> BoxFut<'a, Result<Option<EnforcementDenial>, DriverError>> {
        Box::pin(async move {
            let mut denial = unresolved_definition(&self.definitions, input).await?;
            if denial.is_none() {
                agent_limits::known(&self.pool, &self.definitions, input).await?;
                let mut reads = HubReads {
                    enforcement: self,
                    txn: None,
                };
                denial = agent_tools::check(&mut reads, input, base_merge_write).await?;
            }
            if let (Some(denial), Some(session_id)) = (&mut denial, input.session_id) {
                let lock = StepInstanceMutation::new(session_id);
                let blocked = self
                    .pool
                    .transaction(Some(&lock), async |txn| {
                        count_agent_denial(txn, session_id, denial).await
                    })
                    .await?;
                self.end_run(blocked).await;
            }
            Ok(denial)
        })
    }

    /// The step check (`enforcement_checks.py:529-897`) in one transaction under the session's
    /// step-instance lock. A refusal commits what it counted and audited. An error keeps nothing,
    /// the rewind of a lost binding included, and the caller refuses the call.
    fn step<'a>(
        &'a self,
        input: EnforcementInput<'a>,
        checkout: Option<&'a mut dyn CheckoutHelpers>,
    ) -> BoxFut<'a, Result<StepVerdict, DriverError>> {
        Box::pin(async move {
            let Some(session_id) = input.session_id else {
                return Ok(StepVerdict::default());
            };
            let lock = StepInstanceMutation::new(session_id);
            let (verdict, blocked) = self
                .pool
                .transaction(Some(&lock), async |txn| {
                    self.locked_step(txn, session_id, input, checkout).await
                })
                .await?;
            self.end_run(blocked).await;
            Ok(verdict)
        })
    }
}

impl HubToolEnforcement {
    /// `host` answers the rule helpers that a before-call handler's `when` names. `definitions`
    /// reads the agent definitions that give a session its authority. `runs` ends a blocked run.
    pub fn new(
        pool: Arc<Pool>,
        host: Arc<dyn HelperHost>,
        registrations: Arc<dyn ToolRegistrations>,
        definitions: DefinitionReads,
        runs: Arc<dyn RunTermination>,
    ) -> Self {
        Self {
            pool,
            host,
            registrations,
            definitions,
            runs,
            helper_reads: None,
        }
    }

    /// The reads behind the session and task helpers that a handler's `when` calls. Each call
    /// builds its reader in the check's transaction for the verified project, and a check with no
    /// project builds none. As in Python, they see what the check has not committed, the rewind
    /// of a lost binding included, and take no other connection.
    pub fn with_helper_reads(
        mut self,
        sessions: SessionHelperReads,
        tasks: TaskHelperReads,
    ) -> Self {
        self.helper_reads = Some(HelperReads { sessions, tasks });
        self
    }

    /// Called once the refusal's transaction has committed. A run that cannot be ended is logged,
    /// and the refusal stands.
    async fn end_run(&self, blocked: Option<BlockedRun>) {
        let Some(BlockedRun { run_id, error }) = blocked else {
            return;
        };
        if let Err(error) = self.runs.fail(&run_id, &error).await {
            tracing::error!(run_id, ?error, "Could not end the blocked agent run");
        }
    }

    async fn locked_step(
        &self,
        txn: &Transaction<'_>,
        session_id: Uuid,
        input: EnforcementInput<'_>,
        checkout: Option<&mut dyn CheckoutHelpers>,
    ) -> Result<(StepVerdict, Option<BlockedRun>), DriverError> {
        release_lost_binding(
            txn,
            session_id,
            input.variables,
            BindingCheck::Authoritative,
        )
        .await?;
        let Some(step) = active_step(txn, session_id).await? else {
            return Ok((StepVerdict::default(), None));
        };
        let mut reads = HubReads {
            enforcement: self,
            txn: Some(txn),
        };
        let reading;
        let host: &dyn HelperHost = match &self.helper_reads {
            Some(helper_reads) => {
                reading = ReadingHost {
                    host: &*self.host,
                    reads: helper_reads,
                    txn,
                    project: input.project,
                };
                &reading
            }
            None => &*self.host,
        };
        let mut outcome = check(&mut reads, host, checkout, input, &step).await?;

        let mut variables = step.variables.clone();
        let mut changes = Map::new();
        let mut unsaved = false;
        let mut blocked = None;
        match &mut outcome {
            StepOutcome::Deny(denial) => {
                // The refusal stands when its count cannot be read.
                if let Some(run) = counted_run(txn, session_id).await?
                    && let Ok(counted) = run.count(&mut variables, denial)
                {
                    denial.reason = counted.reason;
                    blocked = counted.terminal_error.map(|error| BlockedRun {
                        run_id: run.run_id,
                        error,
                    });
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
        Ok((StepVerdict { denial, changes }, blocked))
    }
}

/// Count the agent check's refusal on the session's active step, and return the run it blocks.
/// Without a run or a step, or when the count cannot be read, the refusal stands uncounted
/// (`enforcement_checks.py:233-243`).
async fn count_agent_denial(
    txn: &Transaction<'_>,
    session_id: Uuid,
    denial: &mut EnforcementDenial,
) -> Result<Option<BlockedRun>, DriverError> {
    // `counted_run` is first: it answers nothing for a snapshot that `active_step` would refuse.
    let Some(run) = counted_run(txn, session_id).await? else {
        return Ok(None);
    };
    let Some(mut step) = active_step(txn, session_id).await? else {
        return Ok(None);
    };
    let Ok(counted) = run.count(&mut step.variables, denial) else {
        return Ok(None);
    };
    denial.reason = counted.reason;
    save_step_variables(txn, session_id, &step.variables).await?;
    Ok(counted.terminal_error.map(|error| BlockedRun {
        run_id: run.run_id,
        error,
    }))
}

/// Lets an error of the check end its transaction and roll it back.
impl From<TransactionError> for DriverError {
    fn from(error: TransactionError) -> Self {
        read_error(error)
    }
}

/// The reads of one check. A read that the check does not make is unavailable.
struct HubReads<'q, 't> {
    enforcement: &'q HubToolEnforcement,
    /// The step check's own transaction, whose lock its reads run under. The agent check has none:
    /// each of its reads takes a pool connection and returns it.
    txn: Option<&'q Transaction<'t>>,
}

impl<'q, 't> HubReads<'q, 't> {
    fn step_transaction(&self) -> Result<&'q Transaction<'t>, HelperError> {
        self.txn.ok_or(HelperError::UnavailableReader)
    }

    /// The pool, for a read that only the agent check makes.
    fn agent_pool(&self) -> Result<&'q Pool, HelperError> {
        match self.txn {
            None => Ok(&self.enforcement.pool),
            Some(_) => Err(HelperError::UnavailableReader),
        }
    }
}

fn uuid(id: &str) -> Result<Uuid, HelperError> {
    Uuid::parse_str(id).map_err(|_| HelperError::Seam)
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

impl AuthorityQueries for HubReads<'_, '_> {
    fn holds_seat<'a>(&'a mut self, session_id: &'a str) -> QueryFuture<'a, bool> {
        Box::pin(async move {
            let session_id = uuid(session_id)?;
            let held: Result<bool, TransactionError> = self
                .agent_pool()?
                .transaction(None, async |txn| holds_seat(txn, session_id).await)
                .await;
            held.map_err(failed)
        })
    }
}

impl StepQueries for HubReads<'_, '_> {
    fn is_read_only_tool<'a>(
        &'a mut self,
        server: &'a str,
        tool: &'a str,
    ) -> QueryFuture<'a, bool> {
        self.enforcement.registrations.is_read_only(server, tool)
    }

    fn bound_task<'a>(&'a mut self, session_id: &'a str) -> QueryFuture<'a, Option<BoundTask>> {
        Box::pin(async move {
            bound_task(self.step_transaction()?, uuid(session_id)?)
                .await
                .map_err(failed)
        })
    }

    fn task_id<'a>(
        &'a mut self,
        reference: &'a str,
        project: &'a str,
    ) -> QueryFuture<'a, Option<String>> {
        Box::pin(async move {
            task_id(self.step_transaction()?, reference, project)
                .await
                .map_err(failed)
        })
    }
}

async fn session_record(
    txn: &Transaction<'_>,
    reference: &str,
    project: Option<Uuid>,
) -> Result<Option<SessionRecord>, DriverError> {
    let SessionReference::Found(id) = resolve_session_ref(txn, reference, project).await? else {
        return Ok(None);
    };
    let rows = session_rows(txn, SessionSelector::SessionIds(&[id]), RowLock::None).await?;
    Ok(rows.into_iter().next().map(|row| SessionRecord {
        id: row.id.to_string(),
        project_id: Some(row.project_id.to_string()),
        parent_id: row.parent_session_id.map(|id| id.to_string()),
        source: Some(row.source),
        agent_run_id: row.agent_run_id.map(|id| id.to_string()),
        agent_depth: i64::from(row.agent_depth.unwrap_or_default()),
    }))
}

impl SessionQueries for HubReads<'_, '_> {
    /// `SessionManager.resolve_session_reference`. A reference that names no single session is
    /// `None`; a failed read keeps its kind, because `Exception` would read as another session.
    fn session<'a>(
        &'a mut self,
        reference: &'a str,
        project_id: Option<&'a str>,
    ) -> QueryFuture<'a, Option<SessionRecord>> {
        Box::pin(async move {
            let project = project_id.map(uuid).transpose()?;
            let found = match self.txn {
                Some(txn) => session_record(txn, reference, project).await,
                None => {
                    self.enforcement
                        .pool
                        .transaction(None, async |txn| {
                            session_record(txn, reference, project).await
                        })
                        .await
                }
            };
            found.map_err(failed)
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

    fn role<'a>(&'a mut self, session_id: &'a str) -> QueryFuture<'a, SessionRole> {
        Box::pin(async move {
            effective_agent_role(self.agent_pool()?, uuid(session_id)?, None)
                .await
                .map(|found| found.map_or(SessionRole::Unavailable, SessionRole::Admitted))
                .map_err(|_| HelperError::Seam)
        })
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

impl AgentDefinitions for HubReads<'_, '_> {
    fn session_definition<'a>(
        &'a mut self,
        session_id: &'a str,
    ) -> QueryFuture<'a, Option<DefinitionRecord>> {
        Box::pin(async move {
            self.agent_pool()?;
            let mut definitions = (self.enforcement.definitions)();
            definitions.session_definition(session_id).await
        })
    }

    fn named_definition<'a>(
        &'a mut self,
        _: &'a str,
        _: Option<&'a str>,
    ) -> QueryFuture<'a, Option<Result<DefinitionRecord, InvalidDefinition>>> {
        unavailable()
    }
}
