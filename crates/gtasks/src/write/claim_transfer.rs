//! Dormant release and hand-off of a held task claim by an acting session
//! (src/gobby/mcp_proxy/tools/tasks/_claim_release.py). No route reaches this module yet.
//!
//! The acting session's declared facts arrive as [`ActingAuthority`]: whether its installed
//! definition holds each claim capability, and its declared task scope. Every session, task
//! and run fact is read from the database inside the mutation. The holder's checkout state
//! comes from an injected [`CheckoutProbe`]; with none bound, every transfer refuses.

use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use serde_json::Value;

use super::WriteError;

/// The declared task scope of the acting session's definition (`AgentTaskScope`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClaimScope {
    pub task_types: Option<Vec<String>>,
    pub categories: Option<Vec<String>>,
    pub own_claim_only: bool,
    pub assigned_only: bool,
}

/// The acting session and its definition's declared claim facts.
#[derive(Debug, Clone, Copy)]
pub struct ActingAuthority<'a> {
    pub session_id: &'a str,
    /// This machine's id; the acting session must belong to it.
    pub local_machine_id: &'a str,
    /// The definition holds the claim coordination capability.
    pub manage_task_claims: bool,
    /// The definition holds the capability to release the session's own claim.
    pub release_own_claim: bool,
    pub scope: &'a ClaimScope,
}

/// The holder checkout's state for the task's attributed files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckoutState {
    Clean,
    /// Dirty attributed files, each as the probe names it.
    Dirty(Vec<String>),
    /// The checkout could not be inspected.
    Unresolved,
}

/// Inspects a holder's checkout for a task's uncommitted attributed files.
pub trait CheckoutProbe: Send + Sync {
    fn holder_checkout<'a>(
        &'a self,
        holder: &'a str,
        task_id: &'a str,
    ) -> BoxFut<'a, CheckoutState>;
}

/// Release `holder`'s claim on `task_id`.
#[derive(Debug, Clone, Copy)]
pub struct ClaimRelease<'a> {
    pub task_id: &'a str,
    pub holder: &'a str,
    pub reason: &'a str,
}

/// Move `holder`'s claim on `task_id` to `recipient`.
#[derive(Debug, Clone, Copy)]
pub struct ClaimHandOff<'a> {
    pub task_id: &'a str,
    pub holder: &'a str,
    pub recipient: &'a str,
    pub reason: &'a str,
}

/// A refusal that leaves every row unchanged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferRefusal {
    /// Not yet implemented.
    Unimplemented,
    SessionRequired,
    ReasonRequired,
    /// Release refused before the task lock.
    CoordinatorRequired,
    ClaimAuthorityRequired,
    ParticipantScope,
    TaskNotFound,
    /// The task is closed or the named holder no longer owns it.
    StaleHolder,
    SameSeat,
    CheckoutUnresolved,
    Uncommitted(Vec<String>),
}

#[derive(Debug)]
pub enum TransferError {
    Refused(TransferRefusal),
    Write(WriteError),
}

impl From<WriteError> for TransferError {
    fn from(error: WriteError) -> Self {
        Self::Write(error)
    }
}

/// A committed transfer: the task row and its lifecycle event id.
#[derive(Debug, Clone)]
pub struct Transferred {
    pub task: Value,
    pub event_id: i32,
}

/// Release a held claim for an authorized acting session.
pub async fn release_claim(
    _pool: &Pool,
    _acting: &ActingAuthority<'_>,
    _release: &ClaimRelease<'_>,
    _probe: Option<&dyn CheckoutProbe>,
) -> Result<Transferred, TransferError> {
    Err(TransferError::Refused(TransferRefusal::Unimplemented))
}

/// Hand a held claim to another session for an authorized acting session.
pub async fn hand_off_claim(
    _pool: &Pool,
    _acting: &ActingAuthority<'_>,
    _hand_off: &ClaimHandOff<'_>,
    _probe: Option<&dyn CheckoutProbe>,
) -> Result<Transferred, TransferError> {
    Err(TransferError::Refused(TransferRefusal::Unimplemented))
}
