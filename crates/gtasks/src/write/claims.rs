//! Task claim writes (src/gobby/storage/tasks/_transitions.py:142-297).
//!
//! The public HTTP and MCP claim routes stay on Python. Two activation preconditions
//! hold them there: task 26195 (team claim refusals move into a rule) and the shared
//! edit-ledger contract (S8) for adopting a session's unclaimed edits
//! (src/gobby/workflows/task_claim_state.py:802-848). Until both land, the native claim
//! refuses a team-lineage claimant and a claimant with unadopted edits, writing nothing.

use gobby_core::postgres_pool::{LockTarget, Pool, Transaction};
use gobby_core::session_variables::{SessionVariableTransfer, mutate_in};
use serde_json::{Map, Value};
use uuid::Uuid;

use super::{WriteError, column, task_json};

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
        refuse_team_claim(tx, &session_id).await?;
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
        tx.execute(
            "INSERT INTO session_tasks (session_id, task_id, action) VALUES ($1, $2, $3)
             ON CONFLICT (session_id, task_id, action) DO NOTHING",
            &[&session_id, &task_id, &action],
        )
        .await?;
        Ok(())
    })
    .await
}

/// Python's `AgentTaskClaimMutation` (src/gobby/storage/hub/protocol.py:96-101).
pub(super) struct AgentTaskClaimMutation<'a>(pub(super) &'a str);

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

/// Any session above the seat, through its parent chain or the parents of its agent run and
/// the runs that run resumed, that is a pipeline session within the agent depth limit
/// (src/gobby/agents/team_lifecycle.py:501-556). The resume chain is followed through
/// distinct runs until it ends or repeats, as `_seat_parents`' seen set does. A fail-closed
/// superset of `seat_team`: it does not consult the team admission binding.
const TEAM_LINEAGE: &str = "WITH RECURSIVE runs(id, parent_session_id, previous, seen) AS (
         SELECT r.id, r.parent_session_id, r.resume_metadata_json ->> 'resume_previous_run_id',
                ARRAY[r.id]
         FROM sessions s JOIN agent_runs r ON r.id = s.agent_run_id
         WHERE s.id = $1::text::uuid
       UNION ALL
         SELECT r.id, r.parent_session_id, r.resume_metadata_json ->> 'resume_previous_run_id',
                runs.seen || r.id
         FROM runs JOIN agent_runs r ON r.id::text = runs.previous
         WHERE r.id <> ALL(runs.seen)
     ), parents(id) AS (
         SELECT parent_session_id FROM runs
       UNION
         SELECT parent_session_id FROM sessions
         WHERE id = $1::text::uuid AND parent_session_id IS NOT NULL
     ), lineage(source, parent, depth) AS (
         SELECT s.source, s.parent_session_id, 1 FROM parents p JOIN sessions s ON s.id = p.id
       UNION ALL
         SELECT s.source, s.parent_session_id, lineage.depth + 1
         FROM lineage JOIN sessions s ON s.id = lineage.parent
         WHERE lineage.depth < 5 AND lineage.source IS DISTINCT FROM 'pipeline'
     )
     SELECT EXISTS (SELECT 1 FROM lineage WHERE source = 'pipeline')";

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
        refuse_team_claim(tx, claim.session_id).await?;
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
    if let Some(project_id) = project_id
        && tx
            .query_opt(
                "SELECT 1 FROM sessions
                 WHERE id = $1 AND project_id = $2 AND status = 'active' FOR SHARE",
                &[&claimant, &project_id],
            )
            .await?
            .is_none()
    {
        return Err(WriteError::Invalid(
            "claim_task requires an active session in the task project".to_owned(),
        ));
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

async fn refuse_team_claim(tx: &Transaction<'_>, session_id: &str) -> Result<(), WriteError> {
    if column::<bool>(&tx.query_one(TEAM_LINEAGE, &[&session_id]).await?, 0)? {
        return Err(WriteError::TeamScopeUnported {
            session_id: session_id.to_owned(),
        });
    }
    Ok(())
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
        release_projection(tx, prior, task_id).await?;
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
        release_projection(tx, prior, task_id).await?;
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
/// (state_manager.py:602-614, task_claim_state.py:252-276); edit attribution is kept.
async fn release_projection(
    tx: &Transaction<'_>,
    session_id: Uuid,
    task_id: &str,
) -> Result<(), WriteError> {
    mutate_in(tx, session_id, RELEASE_KEYS, false, |variables| {
        let mut tasks = claimed_tasks(variables);
        tasks.remove(task_id);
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
