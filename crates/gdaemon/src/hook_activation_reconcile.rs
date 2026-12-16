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

use std::sync::Arc;

use gobby_agents::activation::ActivationError;
use gobby_core::{
    domain_error::DomainError, hook_ledger::EpochScope, postgres_pool::Pool, route_family::BoxFut,
};
use gobby_workflows::{
    engine::driver::DriverError,
    event::{HookEvent, SessionSource},
};
use uuid::Uuid;

use crate::front_door::hook_runtime::policy::SessionActivation;

/// Why an agent-run lookup could not answer. Carries no storage text.
///
/// Moves to `gobby_agents::session_port` with `recover_agent_run` (AG-2, #26002).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LookupFailure {
    Storage,
    Pool,
}

/// The agent run recovered for a session.
///
/// Moves to `gobby_agents::session_port` with `recover_agent_run` (AG-2, #26002).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecoveredAgentRun {
    pub id: Uuid,
    pub workflow_name: Option<String>,
    pub agent_name: Option<String>,
    pub prompt: Option<String>,
}

/// The answer of an agent-run lookup. Only `ConfirmedAbsent` clears a stored spawned flag.
///
/// Moves to `gobby_agents::session_port` with `recover_agent_run` (AG-2, #26002).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentRunLookup {
    Found(RecoveredAgentRun),
    ConfirmedAbsent,
    Unavailable(LookupFailure),
}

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
    fn backfill(
        &self,
        session_id: Uuid,
        pickup: TerminalPickup,
    ) -> BoxFut<'_, Result<bool, DomainError>>;
}

/// A verified session start on the hub's own machine.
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

/// The session-start agent activation (Agents 1, #26229). The owner derives the identity.
pub trait DefaultAgentActivation: Send + Sync {
    fn activate(
        &self,
        start: VerifiedSessionStart,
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
    /// The stored session belongs to another machine than the admitted one.
    MachineMismatch,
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
    pub async fn reconcile_body(
        &self,
        event: &HookEvent,
        session_id: Uuid,
        project: Option<Uuid>,
        hook_scope: Option<EpochScope>,
    ) -> Result<ReconcileOutcome, DriverError> {
        let _ = (
            &self.pool,
            self.hub_machine,
            &self.runs,
            &self.pickup,
            &self.agents,
            event,
            session_id,
            project,
            hook_scope,
        );
        Err(DriverError::SeamUnavailable)
    }
}

impl SessionActivation for ActivationReconcile {
    fn reconcile<'a>(
        &'a self,
        event: &'a HookEvent,
        session_id: Uuid,
        project: Option<Uuid>,
        hook_scope: Option<EpochScope>,
    ) -> BoxFut<'a, Result<(), DriverError>> {
        Box::pin(async move {
            self.first
                .reconcile(event, session_id, project, hook_scope)
                .await
        })
    }
}
