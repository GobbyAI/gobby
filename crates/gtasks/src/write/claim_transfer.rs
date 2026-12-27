//! Dormant release and hand-off of a held task claim by an acting session
//! (src/gobby/mcp_proxy/tools/tasks/_claim_release.py). No route reaches this module yet.
//!
//! The acting session's facts are whether its installed definition holds each claim
//! capability, and its declared task scope. They arrive declared as [`ActingAuthority`], or
//! are read from the installed definition, fenced, inside each transaction that checks them
//! (`Authority`). Every session, task and run fact is read from the database inside the
//! mutation. The holder's checkout state
//! comes from an injected [`CheckoutProbe`]; with none bound, every transfer refuses.
//!
//! The probe runs after the authority checks and before the task row lock, so the move
//! rechecks the named holder under the lock. It judges the holder's stored evidence
//! ([`HolderEvidence`]), which the move reads again under its lock after the authority checks;
//! evidence that changed, or a row of it another writer holds, refuses
//! [`TransferRefusal::HolderCheckoutChanged`] and writes nothing. A hand-off writes the
//! recipient's claim through the shared locked claim body. Before that body, the recipient
//! adopts its pre-claim edits ([`edit_adoption`]): the probe's
//! [`CheckoutProbe::recipient_fingerprints`] runs before any lock, and the ledger it read and
//! the rows binding the recipient to that checkout ([`checkout_binding`]) are rechecked under
//! the transfer lock. The binding is rechecked before the holder's evidence, so a row both read
//! refuses [`TransferRefusal::RecipientEditsChanged`]; neither recheck writes. A recipient
//! whose pending edits could not be observed keeps them, and the shared body refuses it as an
//! ordinary claim would.
//!
//! The final authorization is one point in time inside the write transaction. Its locks
//! come in this order: the claim-authority transition lock (`ClaimedTransition`), the
//! recipient's claim lock (hand-off), the task row, the session-variable transfer lock, and
//! the participants' session rows FOR NO KEY UPDATE in id order. Then an installed grant is read
//! fenced (its role row or table and definition held SHARE, NOWAIT), the acting session's
//! newest active run is read, and the effect follows. The task, the participants' identity
//! and an installed grant stay locked through commit, so a revocation committed while the
//! transfer waits refuses it, and one in flight denies the grant. A run inserted, rebound or ended after that read orders
//! after the transfer. Whole-operation serializability is not claimed. Python
//! (`_claim_release.py`) reads these facts unlocked before its transfer lock and stays
//! exposed. Recipient status is not checked (Python parity), so a recipient that expires
//! concurrently can still receive the claim.
//!
//! Activation prerequisite: the Python team teardown read claims and later ended runs, a
//! check-to-effect race this module does not close. That teardown is removed (#26032); the
//! route stays dormant until its activation is reviewed against the remaining claim policy.

mod checkout_binding;
pub(crate) mod edit_adoption;
mod holder_evidence;

use std::collections::BTreeSet;

use gobby_core::postgres_pool::{LockTarget, Pool, Transaction, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_core::session_variables::SessionVariableTransfer;
use gobby_templates::read_enabled_agent_definition_fenced;
use serde_json::Value;
use uuid::Uuid;

use super::claims::{
    AgentTaskClaimMutation, Claim, ClaimMode, ClaimPath, ClaimedTransition, claim_locked,
    release_locked, session_role,
};
use super::{WriteError, column, task_json};

pub use edit_adoption::{Fingerprint, FingerprintRead};
pub use holder_evidence::HolderEvidence;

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

/// Where a transfer's acting facts come from: declared by this module's caller, or read from
/// the acting session's enabled installed definition in its project, as Python's
/// `session_agent_definition` (workflows/agent_resolver.py:22-45) reads it for any session,
/// inside each transaction that checks them, after that transaction's row locks.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Authority<'a> {
    Declared(ActingAuthority<'a>),
    Installed {
        session_id: &'a str,
        local_machine_id: &'a str,
        project: Uuid,
    },
}

/// One transaction's reading of an [`Authority`].
struct Grant<'a> {
    session_id: &'a str,
    local_machine_id: &'a str,
    manage_task_claims: bool,
    release_own_claim: bool,
    scope: ClaimScope,
}

impl<'a> Authority<'a> {
    /// The project an installed authority was admitted in.
    fn admitted(&self) -> Option<Uuid> {
        match self {
            Self::Declared(_) => None,
            Self::Installed { project, .. } => Some(*project),
        }
    }

    fn local_machine_id(&self) -> &'a str {
        match self {
            Self::Declared(acting) => acting.local_machine_id,
            Self::Installed {
                local_machine_id, ..
            } => local_machine_id,
        }
    }

    fn session_id(&self) -> &'a str {
        match self {
            Self::Declared(acting) => acting.session_id,
            Self::Installed { session_id, .. } => session_id,
        }
    }

    /// The role and definition are read fenced, so a revocation in flight answers Busy and the
    /// grant stays held until the transaction ends. Every failure grants nothing; a failed read
    /// leaves the transaction failed, and every check of an empty grant refuses before another
    /// statement runs. An installed grant belongs to the admitted project only while the
    /// caller's current session row, as this transaction read it, is still in that project; a
    /// caller moved elsewhere is granted nothing.
    async fn grant(&self, tx: &Transaction<'_>, caller: &Seat) -> Grant<'a> {
        let (session_id, local_machine_id, project) = match *self {
            Self::Declared(acting) => {
                return Grant {
                    session_id: acting.session_id,
                    local_machine_id: acting.local_machine_id,
                    manage_task_claims: acting.manage_task_claims,
                    release_own_claim: acting.release_own_claim,
                    scope: acting.scope.clone(),
                };
            }
            Self::Installed {
                session_id,
                local_machine_id,
                project,
            } => (session_id, local_machine_id, project),
        };
        let mut grant = Grant {
            session_id,
            local_machine_id,
            manage_task_claims: false,
            release_own_claim: false,
            scope: ClaimScope::default(),
        };
        if caller.project.as_deref() != Some(project.to_string().as_str()) {
            return grant;
        }
        let Ok(Some(role)) = session_role(tx, caller.id).await else {
            return grant;
        };
        let Ok(Some(definition)) =
            read_enabled_agent_definition_fenced(tx, &role, Some(project)).await
        else {
            return grant;
        };
        let body = &definition.body;
        grant.manage_task_claims = body.holds("manage_task_claims");
        grant.release_own_claim = body.holds("release_own_claim");
        grant.scope = claim_scope(&body.normalized()["task_claim_scope"]);
        grant
    }
}

impl Grant<'_> {
    fn acting(&self) -> ActingAuthority<'_> {
        ActingAuthority {
            session_id: self.session_id,
            local_machine_id: self.local_machine_id,
            manage_task_claims: self.manage_task_claims,
            release_own_claim: self.release_own_claim,
            scope: &self.scope,
        }
    }
}

/// The normalized `task_claim_scope` (`AgentTaskScope`).
fn claim_scope(scope: &Value) -> ClaimScope {
    let names = |key: &str| {
        scope[key].as_array().map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
    };
    ClaimScope {
        task_types: names("task_types"),
        categories: names("categories"),
        own_claim_only: scope["own_claim_only"] == true,
        assigned_only: scope["assigned_only"] == true,
    }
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

/// Inspects a holder's checkout for a task's uncommitted attributed files, and a claimant's
/// checkout for the content of its pending pre-claim edits. The claimant, named `recipient`
/// here, is a hand-off's recipient or the session `claim_task` or `create_task` claims for.
pub trait CheckoutProbe: Send + Sync {
    /// The holder checkout's state, judged from `evidence` alone: the probe reads no rows. The
    /// transfer compares the same evidence again under its lock.
    fn holder_checkout<'a>(&'a self, evidence: &'a HolderEvidence) -> BoxFut<'a, CheckoutState>;

    /// The absolute checkout root trusted code binds the `recipient` session to, spelled as
    /// the edit ledger stores roots. Never derived from the recipient's ledger. It must be the
    /// checkout the recipient's stored rows select, or nothing is adopted; those rows are
    /// proven unchanged under the claim's locks. Unbound by default: nothing is adopted.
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
    /// The holder's checkout evidence changed between the probe and the lock, or a row of it
    /// was locked by another writer.
    HolderCheckoutChanged,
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
    release_claim_as(pool, Authority::Declared(*acting), release, probe).await
}

/// [`release_claim`] with the acting facts from `authority`.
pub(crate) async fn release_claim_as(
    pool: &Pool,
    authority: Authority<'_>,
    release: &ClaimRelease<'_>,
    probe: Option<&dyn CheckoutProbe>,
) -> Result<Transferred, TransferError> {
    let reason = required_reason(release.reason)?;
    let caller_id = caller_id(authority.session_id())?;
    let holder_id = Uuid::parse_str(release.holder).ok();
    let task_id = task_id(release.task_id)?;
    pool.transaction(None, async |tx| -> Result<(), TransferError> {
        let mut parties = parties(tx, caller_id, holder_id, task_id).await?;
        let grant = granted(tx, &authority, caller_id, &mut parties).await?;
        let acting = grant.acting();
        match &parties.holder {
            Some(holder) if may_release(&acting, &parties, holder) => {}
            _ => return Err(TransferRefusal::CoordinatorRequired.into()),
        }
        if stale(&parties.task, holder_id) {
            return Err(TransferRefusal::StaleHolder.into());
        }
        Ok(())
    })
    .await?;
    let evidence = inspect(
        pool,
        probe,
        authority.local_machine_id(),
        release.holder,
        release.task_id,
    )
    .await?;
    pool.transaction(Some(&ClaimedTransition), async |tx| {
        let (mut parties, _) =
            locked_parties(tx, &authority, caller_id, holder_id, None, task_id).await?;
        let grant = granted(tx, &authority, caller_id, &mut parties).await?;
        let acting = grant.acting();
        let holder = match &parties.holder {
            Some(holder) if may_release(&acting, &parties, holder) => holder,
            _ => return Err(TransferRefusal::ClaimAuthorityRequired.into()),
        };
        if !evidence.holds(tx).await? {
            return Err(TransferRefusal::HolderCheckoutChanged.into());
        }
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
    hand_off_claim_as(pool, Authority::Declared(*acting), hand_off, probe).await
}

/// [`hand_off_claim`] with the acting facts from `authority`.
pub(crate) async fn hand_off_claim_as(
    pool: &Pool,
    authority: Authority<'_>,
    hand_off: &ClaimHandOff<'_>,
    probe: Option<&dyn CheckoutProbe>,
) -> Result<Transferred, TransferError> {
    let prepared = prepare_hand_off(pool, &authority, hand_off, probe).await?;
    pool.transaction(Some(&ClaimedTransition), async |tx| {
        prepared.lock_recipient(tx, hand_off).await?;
        prepared.apply(tx, &authority, hand_off).await
    })
    .await
}

/// Checkout observations are made outside the transaction that moves the claim.
pub(crate) struct PreparedHandOff {
    evidence: HolderEvidence,
    observed: edit_adoption::Observed,
}

pub(crate) async fn prepare_hand_off(
    pool: &Pool,
    authority: &Authority<'_>,
    hand_off: &ClaimHandOff<'_>,
    probe: Option<&dyn CheckoutProbe>,
) -> Result<PreparedHandOff, TransferError> {
    required_reason(hand_off.reason)?;
    let caller_id = caller_id(authority.session_id())?;
    let holder_id = Uuid::parse_str(hand_off.holder).ok();
    let recipient_id = Uuid::parse_str(hand_off.recipient).ok();
    let task_id = task_id(hand_off.task_id)?;
    pool.transaction(None, async |tx| -> Result<(), TransferError> {
        let mut parties = parties(tx, caller_id, holder_id, task_id).await?;
        let grant = granted(tx, authority, caller_id, &mut parties).await?;
        if !may_manage(&grant.acting(), &parties) {
            return Err(TransferRefusal::ClaimAuthorityRequired.into());
        }
        let recipient = seat(tx, recipient_id).await?;
        match (&parties.holder, &recipient) {
            (Some(holder), Some(recipient))
                if holder.beside(&parties.caller) && recipient.beside(&parties.caller) =>
            {
                if stale(&parties.task, holder_id) {
                    return Err(TransferRefusal::StaleHolder.into());
                }
                if holder.id == recipient.id {
                    return Err(TransferRefusal::SameSeat.into());
                }
                Ok(())
            }
            _ => Err(TransferRefusal::ParticipantScope.into()),
        }
    })
    .await?;
    let evidence = inspect(
        pool,
        probe,
        authority.local_machine_id(),
        hand_off.holder,
        hand_off.task_id,
    )
    .await?;
    let observed = edit_adoption::observe(pool, recipient_id, hand_off.task_id, probe).await?;
    Ok(PreparedHandOff { evidence, observed })
}

impl PreparedHandOff {
    pub(crate) async fn lock_recipient(
        &self,
        tx: &Transaction<'_>,
        hand_off: &ClaimHandOff<'_>,
    ) -> Result<(), TransferError> {
        let recipient_lock = AgentTaskClaimMutation(hand_off.recipient);
        let lock: &dyn LockTarget = &recipient_lock;
        tx.acquire_lock(lock).await?;
        Ok(())
    }

    pub(crate) async fn apply(
        &self,
        tx: &Transaction<'_>,
        authority: &Authority<'_>,
        hand_off: &ClaimHandOff<'_>,
    ) -> Result<Transferred, TransferError> {
        let reason = required_reason(hand_off.reason)?;
        let caller_id = caller_id(authority.session_id())?;
        let holder_id = Uuid::parse_str(hand_off.holder).ok();
        let recipient_id = Uuid::parse_str(hand_off.recipient).ok();
        let task_id = task_id(hand_off.task_id)?;
        let (mut parties, recipient) =
            locked_parties(tx, authority, caller_id, holder_id, recipient_id, task_id).await?;
        let grant = granted(tx, authority, caller_id, &mut parties).await?;
        let acting = grant.acting();
        let (holder, recipient) = match (&parties.holder, &recipient) {
            (Some(holder), Some(recipient))
                if recipient.beside(&parties.caller) && can_release(&acting, &parties, holder) =>
            {
                (holder, recipient)
            }
            _ => return Err(TransferRefusal::ClaimAuthorityRequired.into()),
        };
        if holder.id == recipient.id {
            return Err(TransferRefusal::SameSeat.into());
        }
        // The recipient's binding first: a moved or held row that both rechecks read is the
        // recipient's conflict. Neither recheck writes.
        if !edit_adoption::bound(tx, &self.observed).await? {
            return Err(TransferRefusal::RecipientEditsChanged.into());
        }
        if !self.evidence.holds(tx).await? {
            return Err(TransferRefusal::HolderCheckoutChanged.into());
        }
        if !edit_adoption::adopt(tx, recipient.id, hand_off.task_id, &self.observed).await? {
            return Err(TransferRefusal::RecipientEditsChanged.into());
        }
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
    }
}

fn required_reason(reason: &str) -> Result<&str, TransferRefusal> {
    match reason.trim() {
        "" => Err(TransferRefusal::ReasonRequired),
        reason => Ok(reason),
    }
}

fn caller_id(session_id: &str) -> Result<Uuid, TransferRefusal> {
    Uuid::parse_str(session_id).map_err(|_| TransferRefusal::SessionRequired)
}

/// Read `authority` after `parties`' row reads, then the acting session's newest active run
/// when its scope is assigned-only.
async fn granted<'a>(
    tx: &Transaction<'_>,
    authority: &Authority<'a>,
    caller_id: Uuid,
    parties: &mut Parties,
) -> Result<Grant<'a>, WriteError> {
    let grant = authority.grant(tx, &parties.caller).await;
    parties.assigned = assigned_task(tx, &grant.acting(), caller_id).await?;
    Ok(grant)
}

fn task_id(task_id: &str) -> Result<Uuid, TransferRefusal> {
    Uuid::parse_str(task_id).map_err(|_| TransferRefusal::TaskNotFound)
}

/// Ask the probe about the holder's checkout from its stored evidence; with none bound, refuse.
async fn inspect(
    pool: &Pool,
    probe: Option<&dyn CheckoutProbe>,
    machine: &str,
    holder: &str,
    task_id: &str,
) -> Result<HolderEvidence, TransferError> {
    let Some(probe) = probe else {
        return Err(TransferRefusal::CheckoutUnresolved.into());
    };
    let evidence = HolderEvidence::read(pool, machine, holder, task_id).await?;
    match probe.holder_checkout(&evidence).await {
        CheckoutState::Clean => Ok(evidence),
        CheckoutState::Dirty(paths) if paths.is_empty() => Ok(evidence),
        CheckoutState::Dirty(paths) => Err(TransferRefusal::Uncommitted(paths).into()),
        CheckoutState::Unresolved => Err(TransferRefusal::CheckoutUnresolved.into()),
    }
}

/// Read the parties before any lock, refusing a missing caller or task.
/// The assigned run is read with the grant ([`granted`]).
async fn parties(
    tx: &Transaction<'_>,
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
    Ok(Parties {
        caller,
        holder,
        task,
        assigned: None,
    })
}

/// The final authorization's facts, read under the transfer's locks in order: the task row,
/// the holder's and recipient's session-variable transfer lock, the participants' session
/// rows FOR NO KEY UPDATE in id order; then [`granted`] reads the acting session's grant and last its
/// newest active run. The task and every participant's identity stay locked through commit;
/// the run is read at that point in time. A task outside the caller's project, or outside an
/// installed authority's admitted project (`_claim_release.py:138`, `:251`), is not found, and
/// a closed task or another owner is a stale holder. Returns the parties and the recipient's
/// seat.
async fn locked_parties(
    tx: &Transaction<'_>,
    authority: &Authority<'_>,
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
    let seats = locked_seats(tx, &ids).await?;
    let pick =
        |id: Option<Uuid>| id.and_then(|id| seats.iter().find(|seat| seat.id == id).cloned());
    let caller = pick(Some(caller_id)).ok_or(TransferRefusal::ClaimAuthorityRequired)?;
    let admitted = authority.admitted().map(|project| project.to_string());
    if task.project != caller.project
        || admitted.is_some_and(|admitted| task.project.as_deref() != Some(admitted.as_str()))
    {
        return Err(TransferRefusal::TaskNotFound.into());
    }
    if stale(&task, holder_id) {
        return Err(TransferRefusal::StaleHolder.into());
    }
    let holder = pick(holder_id);
    let recipient = pick(recipient_id);
    Ok((
        Parties {
            caller,
            holder,
            task,
            assigned: None,
        },
        recipient,
    ))
}

/// A closed task, or one the named holder no longer owns. Checked before the probe, as Python
/// checks it before the dirty-file check (`_claim_release.py:140-141` before `:151`, `:252-253`
/// before `:273`), and again under the task lock.
fn stale(task: &TaskFacts, holder_id: Option<Uuid>) -> bool {
    task.closed || holder_id.is_none() || task.owner != holder_id
}

/// The session rows of `ids`, held FOR NO KEY UPDATE (locked in id order) through commit. The
/// transfer may lock a party's row again later, and two upgrades of a shared lock would deadlock.
async fn locked_seats(tx: &Transaction<'_>, ids: &[Uuid]) -> Result<Vec<Seat>, WriteError> {
    tx.query(
        "SELECT id, project_id::text, machine_id::text FROM sessions
         WHERE id = ANY($1) ORDER BY id FOR NO KEY UPDATE",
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
