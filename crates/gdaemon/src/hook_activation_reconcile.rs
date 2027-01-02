//! The session-activation reconcile body, composed after the transcript activation.
//!
//! Python repairs a session's cheap durable activation invariants before rule evaluation on
//! session start, before agent and before tool (src/gobby/hooks/session_activation.py:111-245).
//! [`ActivationReconcile`] is one [`SessionActivation`]: it runs the transcript activation it
//! is given first, then this body, so `reconcile_ahead`'s one fail-open budget covers both.
//!
//! Three steps belong to other owners and are injected seams: the agent-run lookup
//! ([`AgentRunRecovery`]), the terminal-pickup backfill ([`TerminalPickupBackfill`]) and the
//! session-start agent activation ([`DefaultAgentActivation`]). The body awaits each seam
//! outside every lock it holds.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Instant;

use gobby_agents::activation::ActivationError;
use gobby_agents::step_instances::{StepInstanceState, step_instance_state};
use gobby_agents::step_recovery::{StepRecovery, recover_step_instance_in};
use gobby_core::postgres_pool::{Transaction, TransactionError};
use gobby_core::session_variables::{
    SessionVariableError, SessionVariableMutation, merge_variables_in, mutate_in,
};
use gobby_core::{
    domain_error::DomainError, hook_ledger::EpochScope, postgres_pool::Pool, route_family::BoxFut,
};
use gobby_sessions::variables::StepInstanceMutation;
use gobby_templates::{Definition, resolve_definition};
use gobby_workflows::definitions::decode_tags;
use gobby_workflows::matching::selectors::{
    RuleFacts, binds_named_definition, is_mandatory_rule, resolve_rules_for_agent,
};
use gobby_workflows::{
    engine::driver::DriverError,
    event::{HookEvent, HookEventType, SessionSource},
};
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::front_door::hook_runtime::policy::SessionActivation;

pub mod agent_activation;
pub mod hub;

pub use gobby_agents::session_port::{AgentRunLookup, LookupFailure, RecoveredAgentRun};

/// Finds the agent run of `session_id` on `machine_id`.
///
/// A hint with no row linked to the session on that machine falls through to the session-link
/// lookup; `ConfirmedAbsent` means that lookup succeeded and found no run.
pub trait AgentRunRecovery: Send + Sync {
    fn lookup(
        &self,
        machine_id: Uuid,
        session_id: Uuid,
        run_id_hint: Option<Uuid>,
    ) -> BoxFut<'_, AgentRunLookup>;
}

/// [`AgentRunRecovery`] over a pool: `gobby_agents::session_port::recover_agent_run`.
pub struct PooledAgentRunRecovery {
    pool: Arc<Pool>,
}

impl PooledAgentRunRecovery {
    pub fn new(pool: Arc<Pool>) -> Self {
        Self { pool }
    }
}

impl AgentRunRecovery for PooledAgentRunRecovery {
    fn lookup(
        &self,
        machine_id: Uuid,
        session_id: Uuid,
        run_id_hint: Option<Uuid>,
    ) -> BoxFut<'_, AgentRunLookup> {
        Box::pin(gobby_agents::session_port::recover_agent_run(
            &self.pool,
            machine_id,
            session_id,
            run_id_hint,
        ))
    }
}

/// The recovered run's fields a session takes where its own are empty.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerminalPickup {
    pub workflow_name: Option<String>,
    pub agent_run_id: Uuid,
    pub original_prompt: Option<String>,
}

/// Fills each empty session column from a recovered run (SES-3B, #25997).
pub trait TerminalPickupBackfill: Send + Sync {
    /// `Ok(true)` when the session row changed; `Ok(false)` for no change or no row.
    ///
    /// `machine_id` and `project_id` are the reconcile's admitted scope. Inside its own
    /// mutation the owner writes only when the locked row still has that machine and project,
    /// is not terminal, and has the column empty.
    fn backfill(
        &self,
        machine_id: Uuid,
        project_id: Uuid,
        session_id: Uuid,
        pickup: TerminalPickup,
    ) -> BoxFut<'_, Result<bool, DomainError>>;
}

/// A verified hook for an admitted session: its machine is the hook's authenticated scope.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VerifiedSessionStart {
    pub session_id: Uuid,
    pub project_id: Option<Uuid>,
    pub machine_id: Uuid,
    pub source: SessionSource,
}

/// What the session-start activation did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionStartActivation {
    /// The owner activated the session's agent.
    Applied,
    /// The owner held activation; the body writes no identity fallback and no markers.
    Held,
    /// Durable state names no identity to bind; the body may write the default fallback.
    Unbound,
}

/// The session-start agent activation (Agents 1, #26229). The owner derives the identity. Its
/// step-lock wait ends by `deadline`, the reconcile's own, and a dropped activation closes its
/// connection.
pub trait DefaultAgentActivation: Send + Sync {
    fn activate(
        &self,
        start: VerifiedSessionStart,
        deadline: tokio::time::Instant,
    ) -> BoxFut<'_, Result<SessionStartActivation, ActivationError>>;
}

/// Why a reconcile ended as it did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReconcileReason {
    /// The body wrote or found something to repair.
    Repaired,
    /// Every invariant already held.
    Current,
    /// No stored session has this id.
    SessionNotFound,
    /// The stored session is terminal.
    SessionTerminal,
    /// The stored session belongs to another machine or project than the admitted one.
    MachineMismatch,
    /// The hook carried no authenticated machine scope or no project, so nothing is admitted.
    ScopeUnavailable,
    /// The hook's event is not one the reconcile runs before (session start, before agent or
    /// before tool), so nothing is admitted.
    EventNotReconciled,
    /// Identity keys are missing and no activation settled them.
    ActivationIncomplete,
}

/// One reconcile's result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReconcileOutcome {
    pub changed: bool,
    /// The invariants found missing, in first-seen order.
    pub missing: Vec<String>,
    pub reason: ReconcileReason,
}

/// The transcript activation, then the reconcile body, as one [`SessionActivation`].
pub struct ActivationReconcile {
    pool: Arc<Pool>,
    hub_machine: Uuid,
    first: Arc<dyn SessionActivation>,
    runs: Arc<dyn AgentRunRecovery>,
    pickup: Arc<dyn TerminalPickupBackfill>,
    agents: Arc<dyn DefaultAgentActivation>,
}

impl ActivationReconcile {
    pub fn new(
        pool: Arc<Pool>,
        hub_machine: Uuid,
        first: Arc<dyn SessionActivation>,
        runs: Arc<dyn AgentRunRecovery>,
        pickup: Arc<dyn TerminalPickupBackfill>,
        agents: Arc<dyn DefaultAgentActivation>,
    ) -> Self {
        Self {
            pool,
            hub_machine,
            first,
            runs,
            pickup,
            agents,
        }
    }

    /// The reconcile body alone, for session `session_id` in `project`.
    ///
    /// Its transactions run one after another, and every seam is awaited with none open: an
    /// admission read before the seams and after each seam that may change state; the step
    /// recovery under the session's step lock with the session row held; and one final write
    /// under the session's step and variable locks with the session row held through the merge.
    ///
    /// A hook with no machine scope or no project is refused before any read: the authenticated
    /// identity of an unscoped caller is the caller's to supply as a scope. So is an event the
    /// reconcile does not run before (hook_manager.py:586, :628).
    ///
    /// Both step-lock transactions end their lock waits by `deadline` and are armed from their
    /// checkout: one dropped mid-wait closes its connection instead of returning it to the pool
    /// with a backend still queued on the lock.
    pub async fn reconcile_body(
        &self,
        event: &HookEvent,
        session_id: Uuid,
        project: Option<Uuid>,
        hook_scope: Option<EpochScope>,
        deadline: Instant,
    ) -> Result<ReconcileOutcome, DriverError> {
        let deadline = tokio::time::Instant::from_std(deadline);
        if !matches!(
            event.event_type,
            HookEventType::SessionStart | HookEventType::BeforeAgent | HookEventType::BeforeTool
        ) {
            return Ok(refused(ReconcileReason::EventNotReconciled));
        }
        let (Some(hook_scope), Some(project)) = (hook_scope, project) else {
            return Ok(refused(ReconcileReason::ScopeUnavailable));
        };
        let scope = Scope {
            session_id,
            project,
            machine: match hook_scope {
                EpochScope::Local => self.hub_machine,
                EpochScope::Remote(machine) => machine,
            },
        };
        let (mut session, mut variables) = match self.admit(scope).await? {
            Ok(admitted) => admitted,
            Err(reason) => return Ok(refused(reason)),
        };
        let pipeline = session.source == PIPELINE_SOURCE;
        let mut missing = missing_markers(&variables);

        let hint = session.agent_run_id.or_else(|| terminal_run_hint(event));
        let lookup = if !missing.is_empty()
            || session.spawned()
            || truthy(variables.get(IS_SPAWNED))
            || terminal_run_hint(event).is_some()
        {
            Some(self.runs.lookup(scope.machine, session_id, hint).await)
        } else {
            None
        };
        let confirmed_absent = matches!(lookup, Some(AgentRunLookup::ConfirmedAbsent));
        let mut settled = false;
        let agent_run = match lookup {
            Some(AgentRunLookup::Found(run)) => Some(run),
            _ => None,
        };

        if let Some(pickup) = agent_run.as_ref().and_then(|run| session.pickup(run)) {
            let changed = self
                .pickup
                .backfill(scope.machine, scope.project, session_id, pickup)
                .await
                .map_err(|_| DriverError::SeamUnavailable)?;
            if changed {
                (session, variables) = match self.admit(scope).await? {
                    Ok(admitted) => admitted,
                    Err(reason) => return Ok(refused(reason)),
                };
                missing.push(TERMINAL_PICKUP);
            }
        }

        if !pipeline {
            let activation_missing = missing_agent_keys(&variables);
            missing.extend(&activation_missing);
            let step_missing = self
                .missing_step_state(&session, &variables, agent_run.as_ref())
                .await?;
            let needs_activation = !activation_missing.is_empty() || !step_missing.is_empty();
            missing.extend(step_missing);
            if needs_activation {
                // The owner rechecks the admitted machine, project and source under its lock.
                let start = VerifiedSessionStart {
                    session_id,
                    project_id: Some(session.project_id),
                    machine_id: scope.machine,
                    source: event.source,
                };
                match self.agents.activate(start, deadline).await {
                    Ok(SessionStartActivation::Applied) => {
                        settled = true;
                        (session, variables) = match self.admit(scope).await? {
                            Ok(admitted) => admitted,
                            Err(reason) => return Ok(refused(reason)),
                        };
                        missing.extend(
                            self.missing_step_state(&session, &variables, agent_run.as_ref())
                                .await?,
                        );
                    }
                    Ok(SessionStartActivation::Unbound) => settled = true,
                    // Held or failed: retryable, so with identity keys missing the body writes
                    // no identity fallback and no markers.
                    Ok(SessionStartActivation::Held) | Err(_) => {
                        if !activation_missing.is_empty() {
                            return self
                                .finish(scope, missing, Repair::Baseline, deadline)
                                .await;
                        }
                    }
                }
            }

            // The step instance is ensured only for a session admitted under the step lock: the
            // lock first, then the session row shared, held through the insert.
            let lock = StepInstanceMutation::new(session_id);
            let recovered = self
                .pool
                .fenced_transaction_until(
                    deadline,
                    Some(&lock),
                    async |txn| -> Result<_, BodyError> {
                        let locked = match admit_row(txn, scope, Guard::Shared).await? {
                            Ok(locked) => locked,
                            Err(reason) => return Ok(Err(reason)),
                        };
                        let project_id = Some(locked.project_id);
                        recover_step_instance_in(txn, session_id, project_id, &variables)
                            .await
                            .map(Ok)
                            .map_err(|_| BodyError::Storage)
                    },
                )
                .await
                .map_err(BodyError::driver)?;
            match recovered {
                Ok(StepRecovery::Recovered { .. }) => {
                    missing.retain(|key| *key != STEP_INSTANCE);
                }
                Ok(StepRecovery::Unchanged | StepRecovery::InvalidDefinition { .. }) => {}
                Err(reason) => return Ok(refused(reason)),
            }
        }
        self.finish(
            scope,
            missing,
            Repair::Full {
                agent_run,
                confirmed_absent,
                settled,
            },
            deadline,
        )
        .await
    }

    /// One read transaction: the stored session and its reconcile variables, or the reason
    /// the admitted scope refuses it.
    async fn admit(
        &self,
        scope: Scope,
    ) -> Result<Result<(StoredSession, Map<String, Value>), ReconcileReason>, DriverError> {
        self.pool
            .transaction(None, async |txn| admit_in(txn, scope, Guard::None).await)
            .await
            .map_err(BodyError::driver)
    }

    /// Python's `_missing_step_state`: an absent instance is missing when the resolved agent
    /// has steps; a present one is missing its completion key.
    async fn missing_step_state(
        &self,
        session: &StoredSession,
        variables: &Map<String, Value>,
        agent_run: Option<&RecoveredAgentRun>,
    ) -> Result<Vec<&'static str>, DriverError> {
        let name = resolved_agent_name(variables, agent_run);
        let (session_id, project) = (session.id, session.project_id);
        self.pool
            .fenced_transaction(None, async |txn| -> Result<_, BodyError> {
                let state = step_instance_state(txn, session_id)
                    .await
                    .map_err(|_| BodyError::Storage)?;
                if !matches!(state, StepInstanceState::Absent) {
                    return Ok(if variables.contains_key(STEP_COMPLETE) {
                        Vec::new()
                    } else {
                        vec![STEP_COMPLETE]
                    });
                }
                let Some(name) = name else {
                    return Ok(Vec::new());
                };
                let steps = match resolve_definition(txn, name, Some(project))
                    .await
                    .map_err(|_| BodyError::Storage)?
                {
                    Definition::Found(found) => {
                        found.enabled
                            && found
                                .body
                                .normalized()
                                .pointer("/step_workflow/steps/0")
                                .is_some()
                    }
                    Definition::Missing | Definition::Invalid => false,
                };
                Ok(if steps {
                    vec![STEP_INSTANCE]
                } else {
                    Vec::new()
                })
            })
            .await
            .map_err(BodyError::driver)
    }

    /// The final transaction: re-admit the session, read its variables, and merge every
    /// update once. It takes the step lock, then the variable lock, then the session row, so
    /// it serializes with activation's commit on the step lock and keeps the variable lock
    /// ahead of the row as status updates do.
    async fn finish(
        &self,
        scope: Scope,
        mut missing: Vec<&'static str>,
        repair: Repair,
        deadline: tokio::time::Instant,
    ) -> Result<ReconcileOutcome, DriverError> {
        let lock = StepInstanceMutation::new(scope.session_id);
        let written = self
            .pool
            .fenced_transaction_until(deadline, Some(&lock), async |txn| -> Result<_, BodyError> {
                txn.acquire_lock(&SessionVariableMutation {
                    session_id: scope.session_id,
                })
                .await?;
                let (session, variables) = match admit_in(txn, scope, Guard::Shared).await? {
                    Ok(admitted) => admitted,
                    Err(reason) => return Ok(Err(reason)),
                };
                let mut updates = Map::new();
                let mut late_missing = Vec::new();
                // Only a stored identity read under this lock, or the owner's settled answer
                // (Applied or Unbound), lets the fallback install the default identity and its
                // tool policy.
                let full = match &repair {
                    Repair::Full { settled, .. } => *settled || variables.contains_key(AGENT_TYPE),
                    Repair::Baseline => false,
                };
                if !full {
                    late_missing.extend(missing_agent_keys(&variables));
                }
                if let Repair::Full {
                    agent_run,
                    confirmed_absent,
                    ..
                } = &repair
                    && full
                {
                    updates = fallback_updates(
                        &variables,
                        &session,
                        agent_run.as_ref(),
                        *confirmed_absent,
                    );
                    if let Some(names) =
                        active_rule_names(txn, &variables, session.project_id).await?
                    {
                        updates.insert(ACTIVE_RULES.into(), names.into_iter().collect());
                        late_missing.push(ACTIVE_RULES);
                    }
                }
                if !variables.contains_key(SESSION_EDITED_FILES) {
                    late_missing.push(SESSION_EDITED_FILES);
                }
                baseline_updates(&variables, &mut updates);
                if !variables.contains_key(STEP_COMPLETE) {
                    let state = step_instance_state(txn, session.id)
                        .await
                        .map_err(|_| BodyError::Storage)?;
                    if !matches!(state, StepInstanceState::Absent) {
                        updates.insert(STEP_COMPLETE.into(), Value::Bool(false));
                    }
                }
                if full {
                    marker_updates(&variables, &mut updates);
                }
                merge_variables_in(txn, session.id, &updates).await?;
                Ok(Ok((updates.is_empty(), late_missing, full)))
            })
            .await
            .map_err(BodyError::driver)?;
        let (unchanged, late_missing, full) = match written {
            Ok(written) => written,
            Err(reason) => return Ok(refused(reason)),
        };
        missing.extend(late_missing);
        let mut seen = BTreeSet::new();
        missing.retain(|key| seen.insert(*key));
        let changed = !unchanged || !missing.is_empty();
        let reason = if !full {
            ReconcileReason::ActivationIncomplete
        } else if changed {
            ReconcileReason::Repaired
        } else {
            ReconcileReason::Current
        };
        Ok(ReconcileOutcome {
            changed,
            missing: missing.into_iter().map(str::to_owned).collect(),
            reason,
        })
    }
}

impl SessionActivation for ActivationReconcile {
    /// The transcript activation, then the body even when the first failed. The first's error
    /// wins; otherwise the body's. A pool that was never armed refuses first, and the body's
    /// writes hold the write fence. A body that was refused or left the identity unsettled answers
    /// [`DriverError::AgentLimitsUnknown`].
    fn reconcile<'a>(
        &'a self,
        event: &'a HookEvent,
        session_id: Uuid,
        project: Option<Uuid>,
        hook_scope: Option<EpochScope>,
        deadline: Instant,
    ) -> BoxFut<'a, Result<(), DriverError>> {
        Box::pin(async move {
            // A pool that was never armed refuses before any step writes.
            self.pool
                .fenced_transaction(None, async |_| Ok::<_, TransactionError>(()))
                .await
                .map_err(|_| DriverError::SeamUnavailable)?;
            let first = self
                .first
                .reconcile(event, session_id, project, hook_scope, deadline)
                .await;
            let body = self
                .reconcile_body(event, session_id, project, hook_scope, deadline)
                .await;
            if let Ok(ReconcileOutcome { reason, .. }) = &body
                && !matches!(reason, ReconcileReason::Repaired | ReconcileReason::Current)
            {
                tracing::info!(target: "gobby.hooks", %session_id, ?reason, "Session activation incomplete");
                return first.and(Err(DriverError::AgentLimitsUnknown));
            }
            first.and(body.map(|_| ()))
        })
    }
}

const PIPELINE_SOURCE: &str = "pipeline";
const TERMINAL_STATUSES: [&str; 2] = ["expired", "deleted"];
const MARKER_COMPLETED: &str = "_session_activation_completed";
const MARKER_VERSION: &str = "_session_activation_contract_version";
const MARKER_HASH: &str = "_session_activation_contract_hash";
const CONTRACT_VERSION: i64 = 1;
/// Python's `SESSION_ACTIVATION_CONTRACT_HASH`: sha256 of the compact INVARIANTS JSON.
const CONTRACT_HASH: &str = "95688966efbfb3e1cbf17af3d5ef65e2b963976c3d08534aeb3ca7b0f04cbcfa";
const AGENT_TYPE: &str = "_agent_type";
const ACTIVE_RULES: &str = "_active_rule_names";
const IS_SPAWNED: &str = "is_spawned_agent";
const AGENT_KEYS: [&str; 7] = [
    AGENT_TYPE,
    ACTIVE_RULES,
    "_active_skill_names",
    "_skill_format",
    "_agent_blocked_tools",
    "_agent_blocked_mcp_tools",
    IS_SPAWNED,
];
const SESSION_EDITED_FILES: &str = "session_edited_files";
const STEP_COMPLETE: &str = "step_workflow_complete";
const STEP_INSTANCE: &str = "step_workflow_instance";
const TERMINAL_PICKUP: &str = "terminal_pickup_metadata";
/// Python's `_RECONCILIATION_VARIABLE_KEYS`.
const RECONCILE_KEYS: [&str; 14] = [
    AGENT_TYPE,
    ACTIVE_RULES,
    "_active_skill_names",
    "_skill_format",
    "_agent_blocked_tools",
    "_agent_blocked_mcp_tools",
    IS_SPAWNED,
    MARKER_COMPLETED,
    MARKER_VERSION,
    MARKER_HASH,
    SESSION_EDITED_FILES,
    "active_task_id",
    "task_edited_files",
    STEP_COMPLETE,
];
const SESSION_ROW: &str = "SELECT machine_id, project_id, source, status, agent_run_id, \
    agent_depth, workflow_name, original_prompt FROM sessions WHERE id = $1";
/// [`SESSION_ROW`] holding the row against status writes until the transaction ends.
const SESSION_ROW_SHARED: &str = "SELECT machine_id, project_id, source, status, agent_run_id, \
    agent_depth, workflow_name, original_prompt FROM sessions WHERE id = $1 FOR SHARE";
/// `RuleDefinitionManager.list_all(project_id, enabled=True)`: live global and project rows.
const RULE_ROWS: &str = "SELECT name, source, tags::text, definition_json::text \
    FROM rule_definitions WHERE enabled AND deleted_at IS NULL \
    AND (project_id IS NULL OR project_id = $1) ORDER BY name";

/// The admitted scope: the session, the hook's project, and the hook's authenticated machine.
/// Every admission compares the stored row against both, so the row never supplies its own
/// authority and every transaction after the first sees the first admitted machine and project.
#[derive(Clone, Copy)]
struct Scope {
    session_id: Uuid,
    project: Uuid,
    machine: Uuid,
}

/// Whether an admission read holds the session row.
#[derive(Clone, Copy)]
enum Guard {
    /// A read between seams: nothing is held.
    None,
    /// A read before a write: the row is held shared through the write.
    Shared,
}

/// What the final transaction may write.
enum Repair {
    /// Identity keys stay missing: baseline and step completion only.
    Baseline,
    /// The identity fallback, rule names and markers too, while the locked row has its
    /// `_agent_type` or activation settled (`Applied` or `Unbound`); otherwise the write is
    /// `Baseline`.
    Full {
        agent_run: Option<RecoveredAgentRun>,
        confirmed_absent: bool,
        settled: bool,
    },
}

struct StoredSession {
    id: Uuid,
    machine_id: Uuid,
    project_id: Uuid,
    source: String,
    agent_run_id: Option<Uuid>,
    agent_depth: Option<i32>,
    workflow_name: Option<String>,
    original_prompt: Option<String>,
}

impl StoredSession {
    /// `is_spawned_agent(agent_run_id, agent_depth)`.
    fn spawned(&self) -> bool {
        self.agent_run_id.is_some() || self.agent_depth.is_some_and(|depth| depth != 0)
    }

    /// Python's `_backfill_terminal_pickup` guard: the run's fields where the session's are
    /// empty, or nothing when no column would change.
    fn pickup(&self, run: &RecoveredAgentRun) -> Option<TerminalPickup> {
        let empty = |value: &Option<String>| value.as_deref().is_none_or(str::is_empty);
        let workflow_name = run
            .workflow_name
            .clone()
            .filter(|name| empty(&self.workflow_name) && !name.is_empty());
        let original_prompt = run
            .prompt
            .clone()
            .filter(|prompt| empty(&self.original_prompt) && !prompt.is_empty());
        (workflow_name.is_some() || self.agent_run_id.is_none() || original_prompt.is_some())
            .then_some(TerminalPickup {
                workflow_name,
                agent_run_id: run.id,
                original_prompt,
            })
    }
}

#[derive(Debug)]
enum BodyError {
    Storage,
    InvalidDefinition,
}

impl BodyError {
    fn driver(self) -> DriverError {
        match self {
            Self::Storage => DriverError::InputUnavailable,
            Self::InvalidDefinition => DriverError::DefinitionsUnavailable,
        }
    }
}

impl From<TransactionError> for BodyError {
    fn from(_: TransactionError) -> Self {
        Self::Storage
    }
}

impl From<SessionVariableError> for BodyError {
    fn from(_: SessionVariableError) -> Self {
        Self::Storage
    }
}

/// A column that did not decode.
fn column(_: tokio_postgres::Error) -> BodyError {
    BodyError::Storage
}

fn refused(reason: ReconcileReason) -> ReconcileOutcome {
    ReconcileOutcome {
        changed: false,
        missing: Vec::new(),
        reason,
    }
}

/// The stored session when it is in the admitted scope and not terminal, with its reconcile
/// variables layered over their defaults.
async fn admit_in(
    txn: &Transaction<'_>,
    scope: Scope,
    guard: Guard,
) -> Result<Result<(StoredSession, Map<String, Value>), ReconcileReason>, BodyError> {
    let session = match admit_row(txn, scope, guard).await? {
        Ok(session) => session,
        Err(reason) => return Ok(Err(reason)),
    };
    let variables = mutate_in(txn, scope.session_id, &RECONCILE_KEYS, true, |variables| {
        (std::mem::take(variables), false)
    })
    .await?;
    Ok(Ok((session, variables)))
}

/// The stored session when it is in the admitted scope and not terminal. The scope is checked
/// before the status, so a session outside it reveals nothing. [`Guard::Shared`] holds the row
/// until the transaction ends, so no status write lands under it; the caller takes its
/// advisory locks before this row lock.
async fn admit_row(
    txn: &Transaction<'_>,
    scope: Scope,
    guard: Guard,
) -> Result<Result<StoredSession, ReconcileReason>, BodyError> {
    let statement = match guard {
        Guard::None => SESSION_ROW,
        Guard::Shared => SESSION_ROW_SHARED,
    };
    let Some(row) = txn.query_opt(statement, &[&scope.session_id]).await? else {
        return Ok(Err(ReconcileReason::SessionNotFound));
    };
    let session = StoredSession {
        id: scope.session_id,
        machine_id: row.try_get(0).map_err(column)?,
        project_id: row.try_get(1).map_err(column)?,
        source: row.try_get(2).map_err(column)?,
        agent_run_id: row.try_get(4).map_err(column)?,
        agent_depth: row.try_get(5).map_err(column)?,
        workflow_name: row.try_get(6).map_err(column)?,
        original_prompt: row.try_get(7).map_err(column)?,
    };
    let status: Option<String> = row.try_get(3).map_err(column)?;
    if scope.machine != session.machine_id || scope.project != session.project_id {
        return Ok(Err(ReconcileReason::MachineMismatch));
    }
    if status
        .as_deref()
        .is_some_and(|status| TERMINAL_STATUSES.contains(&status))
    {
        return Ok(Err(ReconcileReason::SessionTerminal));
    }
    Ok(Ok(session))
}

/// A run id from the hook's terminal context, as Python's `_terminal_context_value`.
fn terminal_run_hint(event: &HookEvent) -> Option<Uuid> {
    let context = event.data.get("terminal_context")?.as_object()?;
    ["agent_run_id", "gobby_agent_run_id"]
        .iter()
        .filter_map(|key| context.get(*key)?.as_str())
        .find(|value| !value.is_empty())
        .and_then(|value| Uuid::parse_str(value).ok())
}

/// Python's `_bool_variable`.
fn truthy(value: Option<&Value>) -> bool {
    match value {
        Some(Value::Bool(flag)) => *flag,
        Some(Value::String(text)) => {
            matches!(
                text.trim().to_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        }
        Some(Value::Number(number)) => number.as_f64().is_some_and(|number| number != 0.0),
        _ => false,
    }
}

fn missing_markers(variables: &Map<String, Value>) -> Vec<&'static str> {
    let mut missing = Vec::new();
    if variables.get(MARKER_COMPLETED) != Some(&Value::Bool(true)) {
        missing.push(MARKER_COMPLETED);
    }
    if variables.get(MARKER_VERSION).and_then(Value::as_i64) != Some(CONTRACT_VERSION) {
        missing.push(MARKER_VERSION);
    }
    if variables.get(MARKER_HASH).and_then(Value::as_str) != Some(CONTRACT_HASH) {
        missing.push(MARKER_HASH);
    }
    missing
}

fn marker_updates(variables: &Map<String, Value>, updates: &mut Map<String, Value>) {
    for key in missing_markers(variables) {
        let value = match key {
            MARKER_COMPLETED => Value::Bool(true),
            MARKER_VERSION => Value::from(CONTRACT_VERSION),
            _ => Value::from(CONTRACT_HASH),
        };
        updates.insert(key.into(), value);
    }
}

fn missing_agent_keys(variables: &Map<String, Value>) -> Vec<&'static str> {
    AGENT_KEYS
        .into_iter()
        .filter(|key| !variables.contains_key(*key))
        .collect()
}

/// Python's `_resolved_agent_name`: a bound `_agent_type`, else the recovered run's agent.
fn resolved_agent_name<'a>(
    variables: &'a Map<String, Value>,
    agent_run: Option<&'a RecoveredAgentRun>,
) -> Option<&'a str> {
    variables
        .get(AGENT_TYPE)
        .and_then(Value::as_str)
        .filter(|name| binds_named_definition(Some(name)))
        .or_else(|| {
            agent_run
                .and_then(|run| run.agent_name.as_deref())
                .filter(|name| !name.is_empty())
        })
}

/// Python's `_fallback_agent_updates`.
fn fallback_updates(
    variables: &Map<String, Value>,
    session: &StoredSession,
    agent_run: Option<&RecoveredAgentRun>,
    confirmed_absent: bool,
) -> Map<String, Value> {
    let spawned = session.spawned() || agent_run.is_some();
    let defaults = [
        (AGENT_TYPE, Value::from("default")),
        (ACTIVE_RULES, Value::Null),
        ("_active_skill_names", Value::Null),
        ("_skill_format", Value::Null),
        ("_agent_blocked_tools", Value::Array(Vec::new())),
        ("_agent_blocked_mcp_tools", Value::Array(Vec::new())),
        (IS_SPAWNED, Value::Bool(spawned)),
    ];
    let mut updates: Map<String, Value> = defaults
        .into_iter()
        .filter(|(key, _)| !variables.contains_key(*key))
        .map(|(key, value)| (key.to_owned(), value))
        .collect();
    let stored_spawned = truthy(variables.get(IS_SPAWNED));
    if spawned && !stored_spawned {
        updates.insert(IS_SPAWNED.into(), Value::Bool(true));
    } else if stored_spawned && confirmed_absent {
        updates.insert(IS_SPAWNED.into(), Value::Bool(false));
    }
    updates
}

/// Python's `_baseline_updates`.
fn baseline_updates(variables: &Map<String, Value>, updates: &mut Map<String, Value>) {
    for (key, value) in [
        (SESSION_EDITED_FILES, Value::Array(Vec::new())),
        ("active_task_id", Value::Null),
        ("task_edited_files", Value::Object(Map::new())),
    ] {
        if !variables.contains_key(key) {
            updates.insert(key.into(), value);
        }
    }
}

/// One live rule row, owned for [`RuleFacts`].
struct RuleRow {
    name: String,
    source: String,
    tags: Vec<String>,
    definition: Value,
}

/// Python's `_active_rule_name_updates`, resolved per call: the sorted names, or nothing when
/// the stored list already holds the same set.
async fn active_rule_names(
    txn: &Transaction<'_>,
    variables: &Map<String, Value>,
    project: Uuid,
) -> Result<Option<BTreeSet<String>>, BodyError> {
    let agent = variables
        .get(AGENT_TYPE)
        .and_then(Value::as_str)
        .unwrap_or_default();
    let mut rows = Vec::new();
    for row in txn.query(RULE_ROWS, &[&project]).await? {
        let definition = match row.try_get::<_, Option<String>>(3).map_err(column)? {
            Some(text) => match serde_json::from_str(&text).map_err(|_| BodyError::Storage)? {
                Value::String(inner) => serde_json::from_str(&inner).unwrap_or(Value::Null),
                value => value,
            },
            None => Value::Null,
        };
        rows.push(RuleRow {
            name: row.try_get(0).map_err(column)?,
            source: row.try_get(1).map_err(column)?,
            tags: decode_tags(row.try_get(2).map_err(column)?),
            definition,
        });
    }
    let facts: Vec<RuleFacts<'_>> = rows
        .iter()
        .map(|row| RuleFacts {
            name: &row.name,
            source: &row.source,
            tags: &row.tags,
            definition: &row.definition,
        })
        .collect();
    let found = if agent.is_empty() {
        None
    } else {
        match resolve_definition(txn, agent, Some(project))
            .await
            .map_err(|_| BodyError::Storage)?
        {
            Definition::Found(found) if found.enabled => Some(found),
            Definition::Found(_) | Definition::Missing => None,
            Definition::Invalid => return Err(BodyError::InvalidDefinition),
        }
    };
    let active: BTreeSet<String> = match found {
        Some(found) => resolve_rules_for_agent(found.body.normalized(), &facts),
        // A named seat whose definition is gone fails closed: mandatory rules only.
        None if binds_named_definition(Some(agent)) => facts
            .iter()
            .filter(|rule| is_mandatory_rule(rule))
            .map(|rule| rule.name.to_owned())
            .collect(),
        None => facts
            .iter()
            .filter(|rule| rule.tags.iter().any(|tag| tag == "default"))
            .map(|rule| rule.name.to_owned())
            .collect(),
    };
    let unchanged = variables
        .get(ACTIVE_RULES)
        .and_then(Value::as_array)
        .is_some_and(|current| {
            current
                .iter()
                .map(|name| name.as_str().map(str::to_owned))
                .collect::<Option<BTreeSet<String>>>()
                .is_some_and(|names| names == active)
        });
    Ok((!unchanged).then_some(active))
}
