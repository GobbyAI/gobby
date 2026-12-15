//! Dormant release and hand-off of a held task claim by an acting session
//! (src/gobby/mcp_proxy/tools/tasks/_claim_release.py). No route reaches this module yet.
//!
//! The acting session's declared facts arrive as [`ActingAuthority`]: whether its installed
//! definition holds each claim capability, and its declared task scope. Every session, task
//! and run fact is read from the database inside the mutation. The holder's checkout state
//! comes from an injected [`CheckoutProbe`]; with none bound, every transfer refuses.
//!
//! The probe runs after the authority checks and before the task row lock, so the move
//! rechecks the named holder under the lock. A hand-off writes the recipient's claim
//! through the shared locked claim body without the ordinary team-lineage gate. Before that
//! body, the recipient adopts its pre-claim edits ([`edit_adoption`]): the probe's
//! [`CheckoutProbe::recipient_fingerprints`] runs before any lock, and the ledger it read is
//! rechecked under the transfer lock. A recipient whose pending edits could not be observed
//! keeps them, and the shared body refuses it as an ordinary claim would.
//!
//! The final authorization is one point in time inside the write transaction. Its locks
//! come in this order: the recipient's claim lock (hand-off), the task row, the
//! session-variable transfer lock, and the participants' session rows FOR SHARE in id order.
//! Then the acting session's newest active run is read and the effect follows. The task and
//! the participants' identity stay locked through commit, so a revocation committed while
//! the transfer waits refuses it. A run inserted, rebound or ended after that read orders
//! after the transfer. Whole-operation serializability is not claimed. Python
//! (`_claim_release.py`) reads these facts unlocked before its transfer lock and stays
//! exposed. Recipient status is not checked (Python parity), so a recipient that expires
//! concurrently can still receive the claim.
//!
//! Activation prerequisite: the run teardown's claim check reads claims and later ends runs
//! (`team_teardown.py:174-194`), a check-to-effect race this module does not close. The
//! route stays dormant until the live teardown/claim policy resolves the overlap.

mod edit_adoption;

use std::collections::BTreeSet;

use gobby_core::postgres_pool::{LockTarget, Pool, Transaction, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_core::session_variables::SessionVariableTransfer;
use serde_json::Value;
use uuid::Uuid;

use super::claims::{
    AgentTaskClaimMutation, Claim, ClaimMode, ClaimPath, claim_locked, release_locked,
};
use super::{WriteError, column, task_json};

pub use edit_adoption::{Fingerprint, FingerprintRead};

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

/// Inspects a holder's checkout for a task's uncommitted attributed files, and a hand-off
/// recipient's checkout for the content of its pending pre-claim edits.
pub trait CheckoutProbe: Send + Sync {
    fn holder_checkout<'a>(
        &'a self,
        holder: &'a str,
        task_id: &'a str,
    ) -> BoxFut<'a, CheckoutState>;

    /// The absolute checkout root trusted code binds the `recipient` session to, spelled as
    /// the edit ledger stores roots. Never derived from the recipient's ledger. Unbound by
    /// default: nothing is adopted.
    fn recipient_checkout<'a>(&'a self, _recipient: &'a str) -> BoxFut<'a, Option<String>> {
        Box::pin(async { None })
    }

    /// Each of `paths` under the checkout `root` as it is now
    /// (`path_fingerprints`, src/gobby/workflows/checkout_fingerprint.py:35-43). Asked only
    /// with the root [`Self::recipient_checkout`] returned and with lexically confined
    /// relative paths; the implementation keeps every read inside `root`, symlinks included.
    /// Unbound by default: no observation.
    fn recipient_fingerprints<'a>(
        &'a self,
        _root: &'a str,
        _paths: &'a BTreeSet<String>,
    ) -> BoxFut<'a, FingerprintRead> {
        Box::pin(async { FingerprintRead::Unavailable })
    }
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
    /// The recipient's pending edits changed between the fingerprint read and the lock.
    RecipientEditsChanged,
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

impl From<TransactionError> for TransferError {
    fn from(error: TransactionError) -> Self {
        Self::Write(error.into())
    }
}

impl From<TransferRefusal> for TransferError {
    fn from(refusal: TransferRefusal) -> Self {
        Self::Refused(refusal)
    }
}

/// A committed transfer: the task row and its lifecycle event id.
#[derive(Debug, Clone)]
pub struct Transferred {
    pub task: Value,
    pub event_id: i32,
}

/// A session row's identity facts.
#[derive(Clone)]
struct Seat {
    id: Uuid,
    project: Option<String>,
    machine: Option<String>,
}

impl Seat {
    fn beside(&self, other: &Seat) -> bool {
        self.project == other.project && self.machine == other.machine
    }
}

/// A task row's facts for the authority checks.
struct TaskFacts {
    id: Uuid,
    project: Option<String>,
    task_type: Option<String>,
    category: Option<String>,
    owner: Option<Uuid>,
    closed: bool,
}

/// The facts one authority check reads: the acting session, the named holder, the task and,
/// for an assigned-only scope, the task of the acting session's newest active run.
struct Parties {
    caller: Seat,
    holder: Option<Seat>,
    task: TaskFacts,
    assigned: Option<Uuid>,
}

/// Release a held claim for an authorized acting session.
pub async fn release_claim(
    pool: &Pool,
    acting: &ActingAuthority<'_>,
    release: &ClaimRelease<'_>,
    probe: Option<&dyn CheckoutProbe>,
) -> Result<Transferred, TransferError> {
    let reason = required_reason(release.reason)?;
    let caller_id = caller_id(acting)?;
    let holder_id = Uuid::parse_str(release.holder).ok();
    let task_id = task_id(release.task_id)?;
    pool.transaction(None, async |tx| -> Result<(), TransferError> {
        let parties = parties(tx, acting, caller_id, holder_id, task_id).await?;
        match &parties.holder {
            Some(holder) if may_release(acting, &parties, holder) => Ok(()),
            _ => Err(TransferRefusal::CoordinatorRequired.into()),
        }
    })
    .await?;
    inspect(probe, release.holder, release.task_id).await?;
    pool.transaction(None, async |tx| {
        let (parties, _) = locked_parties(tx, acting, caller_id, holder_id, None, task_id).await?;
        let holder = match &parties.holder {
            Some(holder) if may_release(acting, &parties, holder) => holder,
            _ => return Err(TransferRefusal::ClaimAuthorityRequired.into()),
        };
        release_locked(tx, release.task_id, Some(holder.id)).await?;
        let event_id = record_transfer(
            tx,
            task_id,
            "claim:released",
            &format!("Released claim held by {}: {reason}", holder.id),
            caller_id,
        )
        .await?;
        Ok(Transferred {
            task: task_json(tx, release.task_id).await?,
            event_id,
        })
    })
    .await
}

/// Hand a held claim to another session for an authorized acting session.
pub async fn hand_off_claim(
    pool: &Pool,
    acting: &ActingAuthority<'_>,
    hand_off: &ClaimHandOff<'_>,
    probe: Option<&dyn CheckoutProbe>,
) -> Result<Transferred, TransferError> {
    let reason = required_reason(hand_off.reason)?;
    let caller_id = caller_id(acting)?;
    let holder_id = Uuid::parse_str(hand_off.holder).ok();
    let recipient_id = Uuid::parse_str(hand_off.recipient).ok();
    let task_id = task_id(hand_off.task_id)?;
    pool.transaction(None, async |tx| -> Result<(), TransferError> {
        let parties = parties(tx, acting, caller_id, holder_id, task_id).await?;
        if !may_manage(acting, &parties) {
            return Err(TransferRefusal::ClaimAuthorityRequired.into());
        }
        let recipient = seat(tx, recipient_id).await?;
        match (&parties.holder, &recipient) {
            (Some(holder), Some(recipient))
                if holder.beside(&parties.caller) && recipient.beside(&parties.caller) =>
            {
                Ok(())
            }
            _ => Err(TransferRefusal::ParticipantScope.into()),
        }
    })
    .await?;
    inspect(probe, hand_off.holder, hand_off.task_id).await?;
    let observed = edit_adoption::observe(pool, recipient_id, hand_off.task_id, probe).await?;
    let recipient_lock = AgentTaskClaimMutation(hand_off.recipient);
    let lock: &dyn LockTarget = &recipient_lock;
    pool.transaction(Some(lock), async |tx| {
        let (parties, recipient) =
            locked_parties(tx, acting, caller_id, holder_id, recipient_id, task_id).await?;
        let (holder, recipient) = match (&parties.holder, &recipient) {
            (Some(holder), Some(recipient))
                if recipient.beside(&parties.caller) && can_release(acting, &parties, holder) =>
            {
                (holder, recipient)
            }
            _ => return Err(TransferRefusal::ClaimAuthorityRequired.into()),
        };
        if holder.id == recipient.id {
            return Err(TransferRefusal::SameSeat.into());
        }
        edit_adoption::adopt(tx, recipient.id, hand_off.task_id, &observed).await?;
        let claim = Claim {
            task_id: hand_off.task_id,
            session_id: hand_off.recipient,
            mode: ClaimMode::ExpectedOwner(hand_off.holder),
            path: ClaimPath::Agent,
            handed: true,
        };
        let task = claim_locked(tx, &claim, recipient.id, Some(holder.id), None).await?;
        let event_id = record_transfer(
            tx,
            task_id,
            "claim:handed_off",
            &format!(
                "Handed claim from {} to {}: {reason}",
                holder.id, recipient.id
            ),
            caller_id,
        )
        .await?;
        Ok(Transferred { task, event_id })
    })
    .await
}

fn required_reason(reason: &str) -> Result<&str, TransferRefusal> {
    match reason.trim() {
        "" => Err(TransferRefusal::ReasonRequired),
        reason => Ok(reason),
    }
}

fn caller_id(acting: &ActingAuthority<'_>) -> Result<Uuid, TransferRefusal> {
    Uuid::parse_str(acting.session_id).map_err(|_| TransferRefusal::SessionRequired)
}

fn task_id(task_id: &str) -> Result<Uuid, TransferRefusal> {
    Uuid::parse_str(task_id).map_err(|_| TransferRefusal::TaskNotFound)
}

/// Ask the probe about the holder's checkout; with none bound, refuse.
async fn inspect(
    probe: Option<&dyn CheckoutProbe>,
    holder: &str,
    task_id: &str,
) -> Result<(), TransferRefusal> {
    let Some(probe) = probe else {
        return Err(TransferRefusal::CheckoutUnresolved);
    };
    match probe.holder_checkout(holder, task_id).await {
        CheckoutState::Clean => Ok(()),
        CheckoutState::Dirty(paths) if paths.is_empty() => Ok(()),
        CheckoutState::Dirty(paths) => Err(TransferRefusal::Uncommitted(paths)),
        CheckoutState::Unresolved => Err(TransferRefusal::CheckoutUnresolved),
    }
}

/// Read the parties before any lock, refusing a missing caller or task.
async fn parties(
    tx: &Transaction<'_>,
    acting: &ActingAuthority<'_>,
    caller_id: Uuid,
    holder_id: Option<Uuid>,
    task_id: Uuid,
) -> Result<Parties, TransferError> {
    let caller = seat(tx, Some(caller_id))
        .await?
        .ok_or(TransferRefusal::SessionRequired)?;
    let task = task_facts(tx, task_id, false)
        .await?
        .ok_or(TransferRefusal::TaskNotFound)?;
    let holder = seat(tx, holder_id).await?;
    let assigned = assigned_task(tx, acting, caller_id).await?;
    Ok(Parties {
        caller,
        holder,
        task,
        assigned,
    })
}

/// The final authorization's facts, read under the transfer's locks in order: the task row,
/// the holder's and recipient's session-variable transfer lock, the participants' session
/// rows FOR SHARE in id order, and last the acting session's newest active run. The task and
/// every participant's identity stay locked through commit; the run is read at this point in
/// time. A task outside the caller's project is not found, and a closed task or another
/// owner is a stale holder. Returns the parties and the recipient's seat.
async fn locked_parties(
    tx: &Transaction<'_>,
    acting: &ActingAuthority<'_>,
    caller_id: Uuid,
    holder_id: Option<Uuid>,
    recipient_id: Option<Uuid>,
    task_id: Uuid,
) -> Result<(Parties, Option<Seat>), TransferError> {
    let task = task_facts(tx, task_id, true)
        .await?
        .ok_or(TransferRefusal::TaskNotFound)?;
    // The set claim_locked and release_locked take, so their own acquire is a no-op.
    let transfer: Vec<Uuid> = holder_id.into_iter().chain(recipient_id).collect();
    if !transfer.is_empty() {
        tx.acquire_lock(&SessionVariableTransfer::new(transfer))
            .await?;
    }
    let ids: Vec<Uuid> = [Some(caller_id), holder_id, recipient_id]
        .into_iter()
        .flatten()
        .collect();
    let seats = seats_for_share(tx, &ids).await?;
    let pick =
        |id: Option<Uuid>| id.and_then(|id| seats.iter().find(|seat| seat.id == id).cloned());
    let caller = pick(Some(caller_id)).ok_or(TransferRefusal::ClaimAuthorityRequired)?;
    if task.project != caller.project {
        return Err(TransferRefusal::TaskNotFound.into());
    }
    if task.closed || holder_id.is_none() || task.owner != holder_id {
        return Err(TransferRefusal::StaleHolder.into());
    }
    let holder = pick(holder_id);
    let recipient = pick(recipient_id);
    let assigned = assigned_task(tx, acting, caller_id).await?;
    Ok((
        Parties {
            caller,
            holder,
            task,
            assigned,
        },
        recipient,
    ))
}

/// The session rows of `ids`, held FOR SHARE (locked in id order) through commit.
async fn seats_for_share(tx: &Transaction<'_>, ids: &[Uuid]) -> Result<Vec<Seat>, WriteError> {
    tx.query(
        "SELECT id, project_id::text, machine_id::text FROM sessions
         WHERE id = ANY($1) ORDER BY id FOR SHARE",
        &[&ids],
    )
    .await?
    .iter()
    .map(|row| {
        Ok(Seat {
            id: column(row, 0)?,
            project: column(row, 1)?,
            machine: column(row, 2)?,
        })
    })
    .collect()
}

/// `LocalAgentRunManager.get_by_session`: the task of the acting session's newest active
/// run, read only for an assigned-only scope.
async fn assigned_task(
    tx: &Transaction<'_>,
    acting: &ActingAuthority<'_>,
    caller_id: Uuid,
) -> Result<Option<Uuid>, WriteError> {
    if !acting.scope.assigned_only {
        return Ok(None);
    }
    let run = tx
        .query_opt(
            "SELECT task_id FROM agent_runs
             WHERE child_session_id = $1 AND status IN ('queued', 'running', 'pending')
             ORDER BY created_at DESC LIMIT 1",
            &[&caller_id],
        )
        .await?;
    match &run {
        Some(row) => column(row, 0),
        None => Ok(None),
    }
}

async fn seat(tx: &Transaction<'_>, id: Option<Uuid>) -> Result<Option<Seat>, WriteError> {
    let Some(id) = id else {
        return Ok(None);
    };
    let row = tx
        .query_opt(
            "SELECT project_id::text, machine_id::text FROM sessions WHERE id = $1",
            &[&id],
        )
        .await?;
    row.map(|row| {
        Ok(Seat {
            id,
            project: column(&row, 0)?,
            machine: column(&row, 1)?,
        })
    })
    .transpose()
}

async fn task_facts(
    tx: &Transaction<'_>,
    task_id: Uuid,
    lock: bool,
) -> Result<Option<TaskFacts>, WriteError> {
    let sql = if lock {
        "SELECT project_id::text, task_type, category, claimed_by_session_id,
                closed_at IS NOT NULL
         FROM tasks WHERE id = $1 FOR UPDATE"
    } else {
        "SELECT project_id::text, task_type, category, claimed_by_session_id,
                closed_at IS NOT NULL
         FROM tasks WHERE id = $1"
    };
    let row = tx.query_opt(sql, &[&task_id]).await?;
    row.map(|row| {
        Ok(TaskFacts {
            id: task_id,
            project: column(&row, 0)?,
            task_type: column(&row, 1)?,
            category: column(&row, 2)?,
            owner: column(&row, 3)?,
            closed: column(&row, 4)?,
        })
    })
    .transpose()
}

/// `_can_release` or `_may_release_own_claim` (_claim_release.py:31-55).
fn may_release(acting: &ActingAuthority<'_>, parties: &Parties, holder: &Seat) -> bool {
    let caller = &parties.caller;
    can_release(acting, parties, holder)
        || (caller.id == holder.id
            && local(acting, caller)
            && parties.task.project == caller.project
            && acting.release_own_claim
            && in_scope(acting.scope, parties))
}

/// `_can_release` (_claim_release.py:31-35): a claim coordinator beside the holder.
fn can_release(acting: &ActingAuthority<'_>, parties: &Parties, holder: &Seat) -> bool {
    parties.caller.beside(holder) && may_manage(acting, parties)
}

/// `_may_manage_claim` (_claim_release.py:195-209).
fn may_manage(acting: &ActingAuthority<'_>, parties: &Parties) -> bool {
    let caller = &parties.caller;
    acting.manage_task_claims
        && local(acting, caller)
        && parties.task.project == caller.project
        && in_scope(acting.scope, parties)
}

fn local(acting: &ActingAuthority<'_>, seat: &Seat) -> bool {
    seat.machine.as_deref() == Some(acting.local_machine_id)
}

/// `task_scope_refusal` is None (src/gobby/tasks/lifecycle_access.py:41-57).
fn in_scope(scope: &ClaimScope, parties: &Parties) -> bool {
    let task = &parties.task;
    let admits = |allowed: &Option<Vec<String>>, value: &Option<String>| {
        allowed
            .as_ref()
            .is_none_or(|allowed| value.as_ref().is_some_and(|value| allowed.contains(value)))
    };
    admits(&scope.task_types, &task.task_type)
        && admits(&scope.categories, &task.category)
        && (!scope.own_claim_only || task.owner == Some(parties.caller.id))
        && (!scope.assigned_only || parties.assigned == Some(task.id))
}

/// `record_lifecycle_event` from `claim:held` (_lifecycle_events.py:51-88).
async fn record_transfer(
    tx: &Transaction<'_>,
    task_id: Uuid,
    to_state: &str,
    reason: &str,
    actor: Uuid,
) -> Result<i32, WriteError> {
    column(
        &tx.query_one(
            "INSERT INTO task_lifecycle_events (task_id, from_state, to_state, reason, by_actor)
             VALUES ($1, 'claim:held', $2, $3, $4) RETURNING id",
            &[&task_id, &to_state, &reason, &actor.to_string()],
        )
        .await?,
        0,
    )
}
