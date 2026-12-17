//! Task claim writes (src/gobby/storage/tasks/_transitions.py:142-297).
//!
//! Claims with unadopted edits are refused until the shared edit-ledger contract (S8)
//! can adopt them (src/gobby/workflows/task_claim_state.py:802-848).

use gobby_core::postgres_pool::{LockTarget, Pool, Transaction, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_core::session_variables::{
    SessionVariableError, SessionVariableTransfer, load_defaults, mutate_in,
};
use gobby_templates::read_enabled_agent_definition_fenced;
use serde_json::{Map, Value};
use uuid::Uuid;

use super::{WriteError, column, task_json};

mod authority;
mod delegation;
mod escalation;

pub(crate) use authority::{ClaimAuthorityRefusal, require_claim_authority_locked};
pub(crate) use delegation::{TaskDelegation, delegate_task};
pub(crate) use escalation::{
    EscalationOutcome, ParentNotice, TaskEscalation, de_escalate_claimed, escalate_claimed,
};

/// How the claim treats a current owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimMode<'a> {
    /// Claim only an unowned task, or one the claimant already holds.
    Guarded,
    /// Take the claim from any current owner.
    Force,
    /// Take the claim only from this owner (or re-claim one already held).
    ExpectedOwner(&'a str),
}

/// Which caller path the claim serves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimPath {
    /// The HTTP claim route: no per-claimant claim lock.
    Http,
    /// The MCP claim tool and hand-off: the claimant's `agent_task_claim` lock first.
    Agent,
}

/// A claim of a resolved task by a resolved session.
#[derive(Debug, Clone)]
pub struct Claim<'a> {
    pub task_id: &'a str,
    pub session_id: &'a str,
    pub mode: ClaimMode<'a>,
    pub path: ClaimPath,
    /// The claim was handed over (`claim_handed` origin row).
    pub handed: bool,
}

/// Confirms that a session is active before it claims a task. The sessions crate owns that write
/// and depends on this one, so the daemon binds it.
pub trait SessionActivity: Send + Sync {
    /// Python's `update_session_status(session, "active", activity_confirmed=True)`
    /// (src/gobby/storage/sessions/_manager.py:313-358), committed before this answers. The
    /// write applies only while the session is in `project`, the caller's, and within the
    /// sessions crate's revival horizon. True only when the session is active afterwards, so
    /// one past the horizon answers false where Python's unchanged row counts as confirmed
    /// (coordinator ruling 445eaa37).
    fn confirm(&self, session: Uuid, project: Uuid) -> BoxFut<'_, bool>;
}

/// The session-task links written by lifecycle observers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObserverLinkAction {
    Claimed,
    WorkedOn,
}

/// Repair a claim after the observer verifies session lineage. Returns false if
/// the task or session state no longer permits repair, leaving all rows unchanged.
pub async fn claim_lineage_task(
    pool: &Pool,
    task_id: Uuid,
    claimant: Uuid,
    expected_owner: Uuid,
) -> Result<bool, WriteError> {
    let session_id = claimant.to_string();
    let agent_lock = AgentTaskClaimMutation(&session_id);
    pool.transaction(Some(&agent_lock), async |tx| {
        let Some(row) = tx
            .query_opt(
                "SELECT project_id FROM tasks
                 WHERE id = $1 AND claimed_by_session_id = $2 AND closed_at IS NULL
                   AND is_escalated IS NOT TRUE AND escalated_at IS NULL
                 FOR UPDATE",
                &[&task_id, &expected_owner],
            )
            .await?
        else {
            return Ok(false);
        };
        let Some(project_id) = column::<Option<Uuid>>(&row, 0)? else {
            return Ok(false);
        };
        let session_lock = SessionVariableTransfer::new([claimant, expected_owner]);
        tx.acquire_lock(&session_lock).await?;
        let sessions = tx
            .query(
                "SELECT id FROM sessions WHERE project_id = $3
                   AND ((id = $1 AND status = 'active') OR (id = $2 AND id <> $1))
                 ORDER BY id FOR SHARE",
                &[&claimant, &expected_owner, &project_id],
            )
            .await?;
        if sessions.len() != session_lock.session_ids().len() {
            return Ok(false);
        }
        refuse_unadopted_edits(tx, claimant, &session_id).await?;

        let updated = tx
            .execute(
                "UPDATE tasks SET claimed_by_session_id = $2, updated_at = now() WHERE id = $1",
                &[&task_id, &claimant],
            )
            .await?;
        let task_id = task_id.to_string();
        if updated != 1 {
            return Err(WriteError::ClaimUnresolved(task_id));
        }
        record_successful_claim(tx, &task_id, claimant, Some(expected_owner), false).await?;
        Ok(true)
    })
    .await
}

/// Record an observer's action once for a session and task in the same project.
pub async fn link_session_task(
    pool: &Pool,
    session_id: Uuid,
    task_id: Uuid,
    action: ObserverLinkAction,
) -> Result<(), WriteError> {
    let action = match action {
        ObserverLinkAction::Claimed => "claimed",
        ObserverLinkAction::WorkedOn => "worked_on",
    };
    pool.transaction(None, async |tx| {
        if tx
            .query_opt(
                "SELECT 1 FROM tasks t JOIN sessions s ON s.project_id = t.project_id
                 WHERE t.id = $1 AND s.id = $2 FOR SHARE OF t, s",
                &[&task_id, &session_id],
            )
            .await?
            .is_none()
        {
            return Err(WriteError::NotFound(task_id.to_string()));
        }
        insert_session_task(tx, session_id, task_id, action).await
    })
    .await
}

/// Python's `AgentTaskClaimMutation` (src/gobby/storage/hub/protocol.py:96-101).
pub(crate) struct AgentTaskClaimMutation<'a>(pub(crate) &'a str);

impl LockTarget for AgentTaskClaimMutation<'_> {
    fn priority(&self) -> i32 {
        150
    }

    fn keys(&self) -> Vec<String> {
        vec![format!("agent_task_claim:{}", self.0)]
    }
}

/// `select_task_claim`'s declared keys (src/gobby/workflows/state_manager.py:576-600 with
/// TASK_EDIT_LEDGER_KEYS, task_claim_state.py:686-695).
const SELECT_KEYS: &[&str] = &[
    "claimed_tasks",
    "task_claimed",
    "session_dirty_file_checkouts",
    "session_unclaimed_edits",
    "task_edited_files",
    "task_edited_file_times",
    "task_edited_checkout_times",
    "task_edited_checkout_hashes",
    "task_live_edit_starts",
    "task_edited_file_checkouts",
    "task_edited_file_checkouts_history",
    "task_edited_file_checkouts_history_started_at",
];

/// `release_task_claim`'s declared keys (state_manager.py:602-614).
const RELEASE_KEYS: &[&str] = &["claimed_tasks", "task_claimed", "task_has_commits"];

/// Claim `claim.task_id` for `claim.session_id` and select it in the claimant's session
/// projection, in one fenced transaction. Returns the committed task row.
pub async fn claim_task(pool: &Pool, claim: &Claim<'_>) -> Result<Value, WriteError> {
    claim_task_in_scope(pool, claim, None).await
}

pub(crate) async fn claim_guarded_in_project(
    pool: &Pool,
    task_id: &str,
    session_id: Uuid,
    project_id: Uuid,
) -> Result<Value, WriteError> {
    let session_id = session_id.to_string();
    let claim = Claim {
        task_id,
        session_id: &session_id,
        mode: ClaimMode::Guarded,
        path: ClaimPath::Agent,
        handed: false,
    };
    claim_task_in_scope(pool, &claim, Some(project_id)).await
}

async fn claim_task_in_scope(
    pool: &Pool,
    claim: &Claim<'_>,
    project_id: Option<Uuid>,
) -> Result<Value, WriteError> {
    let claimant = parse_session(claim.session_id)?;
    let agent_lock = AgentTaskClaimMutation(claim.session_id);
    let lock: Option<&dyn LockTarget> = match claim.path {
        ClaimPath::Agent => Some(&agent_lock),
        ClaimPath::Http => None,
    };
    pool.transaction(lock, async |tx| {
        // _transitions.py:158-159 reads closure unlocked; under the row lock here.
        let row = tx
            .query_opt(
                "SELECT claimed_by_session_id, closed_at IS NOT NULL FROM tasks
                 WHERE id = $1::text::uuid AND ($2::uuid IS NULL OR project_id = $2)
                 FOR UPDATE",
                &[&claim.task_id, &project_id],
            )
            .await?
            .ok_or_else(|| WriteError::NotFound(claim.task_id.to_owned()))?;
        let prior: Option<Uuid> = column(&row, 0)?;
        let closed: bool = column(&row, 1)?;
        if closed {
            return Err(WriteError::TaskClosed(claim.task_id.to_owned()));
        }
        claim_locked(tx, claim, claimant, prior, project_id).await
    })
    .await
}

/// The claim write once the task row is locked and open with owner `prior`: the
/// session-variable transfer lock, the claimant checks, the owner-checked update and the
/// claimant's records. The caller applies its own claimant gate. Returns the task row.
pub(super) async fn claim_locked(
    tx: &Transaction<'_>,
    claim: &Claim<'_>,
    claimant: Uuid,
    prior: Option<Uuid>,
    project_id: Option<Uuid>,
) -> Result<Value, WriteError> {
    tx.acquire_lock(&SessionVariableTransfer::new(
        std::iter::once(claimant).chain(prior),
    ))
    .await?;
    if let Some(project_id) = project_id {
        require_active_claimant(tx, claimant, project_id).await?;
    }
    refuse_unadopted_edits(tx, claimant, claim.session_id).await?;

    let updated = match claim.mode {
        ClaimMode::Force => {
            tx.execute(
                "UPDATE tasks SET claimed_by_session_id = $2::text::uuid, updated_at = now()
                 WHERE id = $1::text::uuid AND closed_at IS NULL",
                &[&claim.task_id, &claim.session_id],
            )
            .await?
        }
        ClaimMode::Guarded | ClaimMode::ExpectedOwner(_) => {
            let mut permitted = vec![claim.session_id];
            if let ClaimMode::ExpectedOwner(owner) = claim.mode {
                permitted.push(owner);
            }
            tx.execute(
                "UPDATE tasks SET claimed_by_session_id = $2::text::uuid, updated_at = now()
                 WHERE id = $1::text::uuid AND closed_at IS NULL
                   AND (claimed_by_session_id IS NULL
                        OR claimed_by_session_id::text = ANY($3::text[]))",
                &[&claim.task_id, &claim.session_id, &permitted],
            )
            .await?
        }
    };
    if updated == 0 {
        // _transitions.py:225-232; the row lock leaves only a foreign owner.
        return Err(match prior {
            Some(owner) => WriteError::AlreadyClaimed {
                task_id: claim.task_id.to_owned(),
                claimed_by: owner.to_string(),
            },
            None => WriteError::ClaimUnresolved(claim.task_id.to_owned()),
        });
    }

    record_successful_claim(tx, claim.task_id, claimant, prior, claim.handed).await?;
    task_json(tx, claim.task_id).await
}

/// Hold the claimant active in `project_id` until `tx` ends.
async fn require_active_claimant(
    tx: &Transaction<'_>,
    claimant: Uuid,
    project_id: Uuid,
) -> Result<(), WriteError> {
    tx.query_opt(
        "SELECT 1 FROM sessions
         WHERE id = $1 AND project_id = $2 AND status = 'active' FOR SHARE",
        &[&claimant, &project_id],
    )
    .await?
    .map(|_| ())
    .ok_or_else(|| {
        WriteError::Invalid("A claim requires an active session in the task project".to_owned())
    })
}

/// The claimant's records of a task `tx` inserted already owned by it, under the checks
/// [`claim_locked`] makes. It takes the session-variable lock, so it comes after `tx`'s other
/// locks and task rows, as that lock does in a claim.
pub(crate) async fn record_created_claim(
    tx: &Transaction<'_>,
    task_id: &str,
    claimant: Uuid,
    project_id: Uuid,
) -> Result<(), WriteError> {
    tx.acquire_lock(&SessionVariableTransfer::new([claimant]))
        .await?;
    require_active_claimant(tx, claimant, project_id).await?;
    refuse_unadopted_edits(tx, claimant, &claimant.to_string()).await?;
    record_successful_claim(tx, task_id, claimant, None, false).await
}

async fn record_successful_claim(
    tx: &Transaction<'_>,
    task_id: &str,
    claimant: Uuid,
    prior: Option<Uuid>,
    handed: bool,
) -> Result<(), WriteError> {
    let session_id = claimant.to_string();
    record_claim_origin(tx, task_id, &session_id, handed).await?;
    record_claim(tx, task_id, &session_id, prior != Some(claimant)).await?;
    if let Some(prior) = prior.filter(|prior| *prior != claimant) {
        release_projection(tx, prior, &[task_id]).await?;
    }
    let seq: Option<i32> = column(
        &tx.query_one(
            "SELECT seq_num FROM tasks WHERE id = $1::text::uuid",
            &[&task_id],
        )
        .await?,
        0,
    )?;
    let reference = match seq {
        Some(seq) if seq != 0 => format!("#{seq}"),
        _ => task_id.to_owned(),
    };
    select_projection(tx, claimant, task_id, &reference).await
}

/// Release the task's claim (the HTTP release route: no holder, authority or reason
/// guard) and the prior owner's projection of it. Returns the committed task row.
pub async fn release_task_claim(pool: &Pool, task_id: &str) -> Result<Value, WriteError> {
    pool.transaction(None, async |tx| {
        let row = tx
            .query_opt(
                "SELECT claimed_by_session_id FROM tasks WHERE id = $1::text::uuid FOR UPDATE",
                &[&task_id],
            )
            .await?
            .ok_or_else(|| WriteError::NotFound(task_id.to_owned()))?;
        release_locked(tx, task_id, column(&row, 0)?).await?;
        task_json(tx, task_id).await
    })
    .await
}

/// Clear the claim of a task whose row is locked with owner `prior`, under the prior
/// owner's session-variable transfer lock, and release that owner's projection of it.
pub(super) async fn release_locked(
    tx: &Transaction<'_>,
    task_id: &str,
    prior: Option<Uuid>,
) -> Result<(), WriteError> {
    if let Some(prior) = prior {
        tx.acquire_lock(&SessionVariableTransfer::new([prior]))
            .await?;
    }
    tx.execute(
        "UPDATE tasks SET claimed_by_session_id = NULL, updated_at = now()
         WHERE id = $1::text::uuid",
        &[&task_id],
    )
    .await?;
    if let Some(prior) = prior {
        release_projection(tx, prior, &[task_id]).await?;
    }
    Ok(())
}

fn parse_session(session_id: &str) -> Result<Uuid, WriteError> {
    Uuid::parse_str(session_id)
        .map_err(|_| WriteError::Invalid(format!("Invalid session id: {session_id}")))
}

/// Ruling e17e1005: a claimant whose `session_unclaimed_edits` holds any record would have
/// them adopted (task_claim_state.py:802-848), which needs the S8 edit-ledger contract.
async fn refuse_unadopted_edits(
    tx: &Transaction<'_>,
    claimant: Uuid,
    session_id: &str,
) -> Result<(), WriteError> {
    let row = tx
        .query_opt(
            "SELECT variables -> 'session_unclaimed_edits' FROM session_variables
             WHERE session_id = $1 AND jsonb_typeof(variables) = 'object'",
            &[&claimant],
        )
        .await?;
    let edits: Option<Value> = match &row {
        Some(row) => column(row, 0)?,
        None => None,
    };
    let pending = matches!(&edits, Some(Value::Object(roots)) if roots
        .values()
        .any(|records| matches!(records, Value::Object(records) if !records.is_empty())));
    if pending {
        return Err(WriteError::UnadoptedEdits {
            session_id: session_id.to_owned(),
        });
    }
    Ok(())
}

/// `record_claim_origin` (src/gobby/storage/session_tasks.py:63-88).
async fn record_claim_origin(
    tx: &Transaction<'_>,
    task_id: &str,
    session_id: &str,
    handed: bool,
) -> Result<(), WriteError> {
    let sql = if handed {
        "INSERT INTO session_tasks (session_id, task_id, action)
         SELECT $1::text::uuid, $2::text::uuid, 'claim_handed'
         WHERE NOT EXISTS (SELECT 1 FROM session_tasks WHERE session_id = $1::text::uuid
                           AND task_id = $2::text::uuid AND action = 'claimed')
         ON CONFLICT (session_id, task_id, action) DO NOTHING"
    } else {
        "DELETE FROM session_tasks WHERE session_id = $1::text::uuid
         AND task_id = $2::text::uuid AND action = 'claim_handed'"
    };
    tx.execute(sql, &[&session_id, &task_id]).await?;
    Ok(())
}

/// `record_claim` (session_tasks.py:19-48): the claim row, its start reset only on a new
/// claim, and the task's first-ever `claim:started` lifecycle event.
async fn record_claim(
    tx: &Transaction<'_>,
    task_id: &str,
    session_id: &str,
    new_claim: bool,
) -> Result<(), WriteError> {
    tx.execute(
        "INSERT INTO session_tasks (session_id, task_id, action)
         VALUES ($1::text::uuid, $2::text::uuid, 'claimed')
         ON CONFLICT (session_id, task_id, action) DO UPDATE
         SET created_at = EXCLUDED.created_at WHERE $3",
        &[&session_id, &task_id, &new_claim],
    )
    .await?;
    tx.execute(
        "INSERT INTO task_lifecycle_events (task_id, to_state, reason, by_actor, created_at)
         SELECT task_id, 'claim:started', 'First task claim', session_id::text, created_at
         FROM session_tasks
         WHERE task_id = $1::text::uuid AND action = 'claimed'
           AND NOT EXISTS (SELECT 1 FROM task_lifecycle_events
                           WHERE task_id = $1::text::uuid AND to_state = 'claim:started')
         ORDER BY created_at, session_id LIMIT 1",
        &[&task_id],
    )
    .await?;
    Ok(())
}

/// `select_task_claim` (state_manager.py:576-600): `add_claimed_task`, then
/// `adopt_unclaimed_edits`, which with no pending record only settles the ledger to null.
async fn select_projection(
    tx: &Transaction<'_>,
    session_id: Uuid,
    task_id: &str,
    reference: &str,
) -> Result<(), WriteError> {
    mutate_in(tx, session_id, SELECT_KEYS, false, |variables| {
        let mut tasks = claimed_tasks(variables);
        tasks.insert(task_id.to_owned(), Value::String(reference.to_owned()));
        variables.insert("task_claimed".into(), Value::Bool(true));
        variables.insert("claimed_tasks".into(), Value::Object(tasks));
        variables.insert("active_task_id".into(), Value::String(task_id.to_owned()));
        variables.insert("session_unclaimed_edits".into(), Value::Null);
        ((), true)
    })
    .await?;
    Ok(())
}

/// `SessionVariableManager.release_task_claim` with `release_claimed_task`
/// (state_manager.py:602-614, task_claim_state.py:252-276) for each of `task_ids`; edit
/// attribution is kept.
pub(super) async fn release_projection(
    tx: &Transaction<'_>,
    session_id: Uuid,
    task_ids: &[impl AsRef<str>],
) -> Result<(), WriteError> {
    mutate_in(tx, session_id, RELEASE_KEYS, false, |variables| {
        let mut tasks = claimed_tasks(variables);
        for task_id in task_ids {
            tasks.remove(task_id.as_ref());
        }
        let active = variables
            .get("active_task_id")
            .filter(|active| active.as_str().is_some_and(|id| tasks.contains_key(id)))
            .cloned()
            .unwrap_or(Value::Null);
        let mut updates = vec![
            ("task_claimed", Value::Bool(!tasks.is_empty())),
            ("active_task_id", active),
        ];
        if tasks.is_empty() {
            updates.push(("task_has_commits", Value::Bool(false)));
        }
        updates.push(("claimed_tasks", Value::Object(tasks)));
        let mut changed = false;
        for (key, value) in updates {
            changed |= variables.get(key).unwrap_or(&Value::Null) != &value;
            variables.insert(key.to_owned(), value);
        }
        ((), changed)
    })
    .await?;
    Ok(())
}

/// `_claimed_tasks` (task_claim_state.py:158-162): the stored map with every ref as
/// Python's `str`. Both writers store string refs, so only scalars get Python's spelling; an
/// array or object ref is a hand-set ledger outside the contract and keeps its JSON text.
fn claimed_tasks(variables: &Map<String, Value>) -> Map<String, Value> {
    let Some(Value::Object(stored)) = variables.get("claimed_tasks") else {
        return Map::new();
    };
    stored
        .iter()
        .map(|(task_id, reference)| {
            let text = match reference {
                Value::String(text) => text.clone(),
                Value::Null => "None".to_owned(),
                Value::Bool(true) => "True".to_owned(),
                Value::Bool(false) => "False".to_owned(),
                other => other.to_string(),
            };
            (task_id.clone(), Value::String(text))
        })
        .collect()
}

/// Record discovery with the project and any task-bound delegation checked under row locks.
/// A discovery link supplies no claim authority and leaves the owner untouched.
pub(crate) struct TaskSessionLink<'a> {
    pub project_id: Uuid,
    pub task_id: Uuid,
    pub caller: Uuid,
    /// `None` when the session reference did not resolve; refused after the claim check.
    pub target: Option<Uuid>,
    pub action: &'a str,
    pub current_machine: Uuid,
}

pub(crate) enum LinkOutcome {
    Linked,
    InvalidTarget,
    TargetConflict { target: Uuid },
    ClaimConflict { owner: Uuid, seq: Option<i32> },
}

// The storage action set is broader than the examples in the public tool schema.
const SESSION_LINK_ACTIONS: &[&str] = &[
    "worked_on",
    "discovered",
    "mentioned",
    "closed",
    "created",
    "claimed",
    "escalated",
    "needs_review",
    "review_approved",
    "reopened",
    "de_escalated",
    "review_rejected",
    "plan_enhanced",
    "reviewing",
];

/// Why a link transaction rolled back.
enum LinkRefusal {
    Write(WriteError),
    /// Another session holds the claim and the caller has no grant to override it. The
    /// transaction rolls back first, so a fenced read PostgreSQL aborted is never committed.
    Claim {
        owner: Uuid,
        seq: Option<i32>,
    },
}

impl From<WriteError> for LinkRefusal {
    fn from(error: WriteError) -> Self {
        Self::Write(error)
    }
}

impl From<TransactionError> for LinkRefusal {
    fn from(error: TransactionError) -> Self {
        Self::Write(error.into())
    }
}

/// Link in Python's refusal order (`_session.py:105-151`): the task, the claim, the target
/// session, its delegation, then the action.
pub(crate) async fn link_task(
    pool: &Pool,
    link: &TaskSessionLink<'_>,
) -> Result<LinkOutcome, WriteError> {
    match pool
        .transaction(None, async |tx| link_in_scope(tx, link).await)
        .await
    {
        Ok(outcome) => Ok(outcome),
        Err(LinkRefusal::Claim { owner, seq }) => Ok(LinkOutcome::ClaimConflict { owner, seq }),
        Err(LinkRefusal::Write(error)) => Err(error),
    }
}

/// A reopen by a verified session through the MCP tool (`_lifecycle_status.py:47-117`).
pub(crate) struct TaskReopen<'a> {
    pub project_id: Uuid,
    pub task_id: Uuid,
    pub caller: Uuid,
    pub reason: Option<&'a str>,
    pub current_machine: Uuid,
}

pub(crate) enum ReopenOutcome {
    Reopened,
    /// Another session holds the claim and the caller has no delegation or grant over it.
    ClaimConflict {
        owner: Uuid,
        seq: Option<i32>,
    },
}

/// Reopen in Python's order: claim authority, then the reopen, the prior owner's release and
/// both 'reopened' links. Python runs the release and links best-effort after its reopen
/// commits; here they share its transaction, so a failure refuses the whole reopen. Memory
/// reviews are withdrawn after commit, as the HTTP path withdraws them.
pub(crate) async fn reopen_claimed(
    pool: &Pool,
    reopen: &TaskReopen<'_>,
) -> Result<ReopenOutcome, WriteError> {
    let task_id = reopen.task_id.to_string();
    let reopened = pool
        .transaction(None, async |tx| {
            tx.acquire_lock(&ClaimedTransition).await?;
            let Some(row) = tx
                .query_opt(
                    "SELECT claimed_by_session_id, seq_num FROM tasks
                     WHERE id = $1 FOR UPDATE",
                    &[&reopen.task_id],
                )
                .await?
            else {
                return Err(WriteError::NotFound(task_id.clone()).into());
            };
            let owner: Option<Uuid> = column(&row, 0)?;
            // Every row this transaction later locks or references is held before the grant
            // read's SHARE locks, in release_task_claim's task-rows-then-transfer order and
            // the link path's sessions-then-variables order. After them it writes only held
            // rows, so only another SHARE holder can make it wait: a reopen (serialized above)
            // or a link, which holds its own rows before its grant read and never upgrades.
            // The ancestor scope is locked here, under the task's row lock, and reopen_in
            // clears exactly this scope without walking again.
            let closed_ancestors = super::transitions::lock_closed_ancestors(tx, &task_id).await?;
            if let Some(owner) = owner {
                tx.acquire_lock(&SessionVariableTransfer::new([owner]))
                    .await?;
            }
            let sessions: Vec<Uuid> = [Some(reopen.caller), owner].into_iter().flatten().collect();
            tx.query(
                "SELECT 1 FROM sessions WHERE id = ANY($1) ORDER BY id FOR SHARE",
                &[&sessions],
            )
            .await?;
            if let Some(owner) = owner {
                // Python's handoff writers lock this row FOR UPDATE without the transfer lock
                // (src/gobby/sessions/handoff.py:491, 515, 679, 755, 800).
                tx.query(
                    "SELECT 1 FROM session_variables WHERE session_id = $1 FOR UPDATE",
                    &[&owner],
                )
                .await?;
            }
            if let Some(owner) = owner.filter(|owner| *owner != reopen.caller)
                && !has_link_delegation(tx, reopen.task_id, reopen.caller, owner).await?
                && !holds_claim_grant(tx, reopen.project_id, reopen.caller, reopen.current_machine)
                    .await
            {
                return Err(LinkRefusal::Claim {
                    owner,
                    seq: column(&row, 1)?,
                });
            }
            super::transitions::reopen_in(tx, &task_id, reopen.reason, Some(&closed_ancestors))
                .await?;
            release_locked(tx, &task_id, owner).await?;
            if let Some(owner) = owner {
                insert_session_task(tx, owner, reopen.task_id, "reopened").await?;
            }
            insert_session_task(tx, reopen.caller, reopen.task_id, "reopened").await?;
            Ok(())
        })
        .await;
    match reopened {
        Ok(()) => {
            super::transitions::withdraw_memory_reviews(pool, &task_id).await;
            Ok(ReopenOutcome::Reopened)
        }
        Err(LinkRefusal::Claim { owner, seq }) => Ok(ReopenOutcome::ClaimConflict { owner, seq }),
        Err(LinkRefusal::Write(error)) => Err(error),
    }
}

/// Serializes the claim-authority transitions ([`reopen_claimed`], [`escalate_claimed`] and
/// [`de_escalate_claimed`]), taken before any other lock, so a waiter holds nothing. A caller
/// with no variables row has its grant held by a table SHARE lock (`local_claim_role`), and a
/// reopen's or escalation's release then writes that table; two such transitions holding SHARE
/// at once would deadlock on that upgrade. A link or a de-escalation takes the same SHARE lock
/// but never writes the table, so it never upgrades; a de-escalation takes this lock anyway so
/// the three transitions share one lock order. A claim release or hand-off that reads its
/// acting session's grant in its write transaction ([`super::claim_transfer`]) writes the table
/// too, so it takes this lock as well.
/// The absent row cannot be held by the session's advisory lock instead, because not every first
/// insert takes it (src/gobby/sessions/handoff.py:429-469 inserts under the sessions row lock).
pub(super) struct ClaimedTransition;

impl LockTarget for ClaimedTransition {
    /// Below every other target, so it is always the first a transition takes.
    fn priority(&self) -> i32 {
        100
    }

    fn keys(&self) -> Vec<String> {
        vec!["task_claimed_transition".to_owned()]
    }
}

/// Whether the caller is a local root session whose installed definition grants
/// `manage_task_claims`. The definition is read fenced, so a revocation in flight answers Busy
/// and the grant stays held until the caller's transaction commits. Every failure denies.
async fn holds_claim_grant(
    tx: &Transaction<'_>,
    project_id: Uuid,
    caller: Uuid,
    current_machine: Uuid,
) -> bool {
    let Some(role) = local_claim_role(tx, project_id, caller, current_machine)
        .await
        .ok()
        .flatten()
    else {
        return false;
    };
    read_enabled_agent_definition_fenced(tx, &role, Some(project_id))
        .await
        .is_ok_and(|definition| {
            definition.is_some_and(|definition| definition.body.holds("manage_task_claims"))
        })
}

/// The role a local root caller's grant rests on, held until the caller's transaction ends. An
/// existing variable row is held FOR SHARE by the statement that reads the role; with no row,
/// the table is held against a first insert; an inherited role is read with the defaults held.
/// Every lock is NOWAIT, so a change in flight fails the read and the grant is denied.
async fn local_claim_role(
    tx: &Transaction<'_>,
    project_id: Uuid,
    caller: Uuid,
    current_machine: Uuid,
) -> Result<Option<String>, SessionVariableError> {
    if tx
        .query_opt(
            "SELECT 1 FROM sessions
             WHERE id = $1 AND project_id = $2 AND machine_id = $3
               AND agent_run_id IS NULL AND COALESCE(agent_depth, 0) = 0",
            &[&caller, &project_id, &current_machine],
        )
        .await?
        .is_none()
    {
        return Ok(None);
    }
    session_role(tx, caller).await
}

/// The role (`_agent_type`) of any session, held as [`local_claim_role`] holds it: the stored
/// variable row FOR SHARE, else the defaults with the tables held against a first write.
pub(crate) async fn session_role(
    tx: &Transaction<'_>,
    caller: Uuid,
) -> Result<Option<String>, SessionVariableError> {
    let mut stored = stored_role(tx, caller).await?;
    if stored.is_none() {
        tx.execute("LOCK TABLE session_variables IN SHARE MODE NOWAIT", &[])
            .await?;
        // A row committed before the lock is read, and held, now.
        stored = stored_role(tx, caller).await?;
    }
    let role = match stored.flatten() {
        Some(role) => Some(role),
        None => {
            tx.execute(
                "LOCK TABLE session_variable_defaults IN SHARE MODE NOWAIT",
                &[],
            )
            .await?;
            load_defaults(tx, caller).await?.remove("_agent_type")
        }
    };
    Ok(match role {
        Some(Value::String(role)) if !role.is_empty() => Some(role),
        _ => None,
    })
}

/// The session's stored `_agent_type`, its row held FOR SHARE NOWAIT: `None` with no row,
/// `Some(None)` when the row holds no role.
async fn stored_role(
    tx: &Transaction<'_>,
    session_id: Uuid,
) -> Result<Option<Option<Value>>, TransactionError> {
    Ok(tx
        .query_opt(
            "SELECT variables -> '_agent_type' FROM session_variables
             WHERE session_id = $1 FOR SHARE NOWAIT",
            &[&session_id],
        )
        .await?
        .map(|row| row.get(0)))
}

async fn link_in_scope(
    tx: &Transaction<'_>,
    link: &TaskSessionLink<'_>,
) -> Result<LinkOutcome, LinkRefusal> {
    let Some(task) = tx
        .query_opt(
            "SELECT claimed_by_session_id, seq_num FROM tasks
             WHERE id = $1 AND project_id = $2 FOR SHARE",
            &[&link.task_id, &link.project_id],
        )
        .await?
    else {
        return Err(WriteError::NotFound(link.task_id.to_string()).into());
    };
    let reviewing = link.action == "reviewing";
    // Lock in UUID order so reciprocal cross-session requests use the same order.
    // Reviews take the exclusive lock up front, including when caller equals target.
    // An unresolved target locks the caller alone.
    let lock_sessions = if reviewing {
        "SELECT id FROM sessions WHERE project_id = $1 AND id IN ($2, $3) ORDER BY id FOR UPDATE"
    } else {
        "SELECT id FROM sessions WHERE project_id = $1 AND id IN ($2, $3) ORDER BY id FOR SHARE"
    };
    let peer = link.target.unwrap_or(link.caller);
    let sessions = tx
        .query(lock_sessions, &[&link.project_id, &link.caller, &peer])
        .await?;
    let owner: Option<Uuid> = task.get(0);
    if !matches!(link.action, "discovered" | "reviewing")
        && let Some(owner) = owner.filter(|owner| *owner != link.caller)
        && !has_link_delegation(tx, link.task_id, link.caller, owner).await?
        && !holds_claim_grant(tx, link.project_id, link.caller, link.current_machine).await
    {
        return Err(LinkRefusal::Claim {
            owner,
            seq: task.get(1),
        });
    }
    // A session missing from the project is refused after the claim check, as Python refuses it.
    let expected_sessions = if peer == link.caller { 1 } else { 2 };
    if sessions.len() != expected_sessions {
        return Err(WriteError::NotFound(link.task_id.to_string()).into());
    }
    let Some(target) = link.target else {
        return Ok(LinkOutcome::InvalidTarget);
    };
    if link.caller != target && !has_link_delegation(tx, link.task_id, link.caller, target).await? {
        return Ok(LinkOutcome::TargetConflict { target });
    }
    if !SESSION_LINK_ACTIONS.contains(&link.action) {
        let allowed = SESSION_LINK_ACTIONS.join("', '");
        return Err(WriteError::Invalid(format!(
            "Invalid action '{}'. Must be one of {{'{allowed}'}}",
            link.action
        ))
        .into());
    }
    if reviewing {
        tx.execute(
            "DELETE FROM session_tasks WHERE session_id = $1 AND action = 'reviewing'",
            &[&target],
        )
        .await?;
    }
    insert_session_task(tx, target, link.task_id, link.action).await?;
    Ok(LinkOutcome::Linked)
}

async fn has_link_delegation(
    tx: &Transaction<'_>,
    task_id: Uuid,
    caller: Uuid,
    peer: Uuid,
) -> Result<bool, WriteError> {
    Ok(tx
        .query_opt(
            "SELECT 1 FROM agent_runs WHERE task_id = $1
               AND status IN ('pending', 'running')
               AND ((parent_session_id = $2 AND child_session_id = $3)
                 OR (parent_session_id = $3 AND child_session_id = $2))
             ORDER BY created_at DESC LIMIT 1 FOR SHARE",
            &[&task_id, &caller, &peer],
        )
        .await?
        .is_some())
}

async fn insert_session_task(
    tx: &Transaction<'_>,
    session_id: Uuid,
    task_id: Uuid,
    action: &str,
) -> Result<(), WriteError> {
    tx.execute(
        "INSERT INTO session_tasks (session_id, task_id, action) VALUES ($1, $2, $3)
         ON CONFLICT (session_id, task_id, action) DO NOTHING",
        &[&session_id, &task_id, &action],
    )
    .await?;
    Ok(())
}
