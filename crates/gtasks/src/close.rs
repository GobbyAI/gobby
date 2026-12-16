//! The native close service: a transaction-captured closure snapshot, one evaluation through
//! the fallible [`ClosureEvaluator`] boundary, and the close write with its eligible ancestor
//! walk (tasks-family 3.7; D41; D63).
//!
//! Python's contract: `prepare_closure` (`src/gobby/tasks/closure_snapshot.py:138-269`),
//! `_close_task_in_txn` and `close_eligible_parent_chain`
//! (`src/gobby/storage/tasks/_close.py:32-220`), and the definition checks of `_evaluate_close`
//! (`src/gobby/mcp_proxy/tools/tasks/_lifecycle_close.py:92-105`). Every lock the capture
//! takes is held through evaluation and the write, in one fenced transaction. Git-derived
//! facts arrive in [`CloseRequest::facts`]; their derivation is a separate surface.

mod capture;
mod definition;
mod rules;

use std::fmt;

use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use serde_json::{Map, Value, json};

use crate::closure::{ClosureDecision, ClosureEvaluationError, ClosureEvaluator, ClosureSnapshot};
use crate::policy::ProtectionRefusal;

/// Python's `validate_task_close_reason` limit, in characters.
const MAX_REASON_CHARS: usize = 120;

/// One close or preview request. `facts` are the caller's observations, Python's `facts=`
/// argument; captured facts replace any caller fact of the same name.
#[derive(Debug, Clone, PartialEq)]
pub struct CloseRequest {
    pub task_id: String,
    pub session_id: Option<String>,
    pub reason: String,
    pub facts: Map<String, Value>,
    /// The commit list the close would record, replacing the task's `commits` in the snapshot.
    pub prospective_commits: Option<Vec<String>>,
    /// The `snapshot_revision` of an earlier preview; a different decision revision refuses.
    pub expected_closure_revision: Option<String>,
}

/// A committed close: the task and each ancestor the walk closed, nearest first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Closed {
    pub task_id: String,
    pub closed_ancestors: Vec<String>,
}

/// The evaluator inputs one capture produced. `agent` can hold a plaintext credential, so this
/// type has no `Debug`.
pub struct PreparedClosure {
    pub snapshot: ClosureSnapshot,
    pub agent: Value,
    pub rules: Vec<Value>,
}

/// Why a close or preview refused. Nothing is written on any variant. Only
/// [`CloseRefusal::Blocked`] carries the evaluated snapshot's decision; no other variant
/// carries a task row, a snapshot or a commit.
#[derive(Debug)]
pub enum CloseRefusal {
    /// The evaluated policy's ordered blockers (`TaskClosurePolicyError`).
    Blocked(ClosureDecision),
    /// The reason is blank or longer than Python allows.
    InvalidReason,
    /// The task does not exist.
    NotFound(String),
    /// The task or its subtree changed under the close, or the decision revision differs from
    /// the expected one (`TaskStaleStateError`).
    Stale(String),
    /// The snapshot could not be captured (Python's `AttestationError`).
    SnapshotUnavailable(&'static str),
    /// The evaluation boundary failed or timed out: no decision exists (D41). The refusal is
    /// generic; the boundary's cause never reaches it (see [`close_one`]).
    Unevaluated,
    /// A caller bound by task protections reached a protected task.
    Protected(ProtectionRefusal),
    /// A caller bound by task protections could not read the project's policy (D63).
    ProtectionPolicyUnavailable(String),
    /// A task of another project; the coordinator path is not ported and refuses.
    CrossProject,
    /// The transaction failed, including a stale write fence.
    Transaction(TransactionError),
}

impl CloseRefusal {
    /// The refusal code Python's close tool answers with.
    pub fn code(&self) -> &str {
        match self {
            Self::Blocked(_) => "closure_policy",
            Self::InvalidReason => "invalid_close_reason",
            Self::NotFound(_) => "task_not_found",
            Self::Stale(_) => "close_state_changed",
            Self::SnapshotUnavailable(_) | Self::Unevaluated => "closure_snapshot_unavailable",
            Self::Protected(_) => "task_protected",
            Self::ProtectionPolicyUnavailable(_) => "task_protection_policy_unavailable",
            Self::CrossProject => "cross_project_task_forbidden",
            Self::Transaction(_) => "close_failed",
        }
    }
}

impl fmt::Display for CloseRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            // src/gobby/tasks/closure_snapshot.py:131-135
            Self::Blocked(decision) => {
                write!(f, "Task closure blocked: {}", decision.blockers.join("; "))
            }
            // src/gobby/tasks/state_semantics.py:41-45
            Self::InvalidReason => {
                f.write_str("Task close reason must be nonblank text of at most 120 characters")
            }
            Self::NotFound(task_id) => write!(f, "Task {task_id} not found"),
            // src/gobby/storage/tasks/_models.py:80-87
            Self::Stale(task_id) => write!(
                f,
                "Task {task_id} changed before this transition committed; reload and retry."
            ),
            Self::SnapshotUnavailable(cause) => f.write_str(cause),
            Self::Unevaluated => {
                f.write_str("Task closure could not be evaluated; retry the close")
            }
            Self::Protected(refusal) => write!(f, "Task mutation refused: {refusal}."),
            Self::ProtectionPolicyUnavailable(cause) => {
                write!(f, "Task protection policy unavailable: {cause}")
            }
            Self::CrossProject => f.write_str("Task belongs to another project"),
            Self::Transaction(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for CloseRefusal {}

impl From<TransactionError> for CloseRefusal {
    fn from(error: TransactionError) -> Self {
        Self::Transaction(error)
    }
}

/// Capture the closure inputs without evaluating or writing. Locks are released when the
/// capture returns (Python's preview).
pub async fn prepare_closure(
    pool: &Pool,
    request: &CloseRequest,
) -> Result<PreparedClosure, CloseRefusal> {
    validate(request)?;
    pool.transaction(None, async |tx| {
        capture::capture(tx, &capture::Capture::preview(request)).await
    })
    .await
}

/// Close `request.task_id` under its evaluated decision, then each ancestor left with no open
/// child whose own evaluation allows it. An ancestor that is missing, blocked or stale stops
/// the walk open, as in `close_eligible_parent_chain`; so does one whose evaluation failed or
/// timed out (D41). The leaf's close still commits in those cases. Any other ancestor
/// refusal, a capture failure (`closure_snapshot_unavailable`) included, rolls the whole
/// transaction back, the leaf's close with it, as Python's `AttestationError` does.
pub async fn close_task(
    pool: &Pool,
    request: &CloseRequest,
    evaluator: &dyn ClosureEvaluator,
) -> Result<Closed, CloseRefusal> {
    validate(request)?;
    pool.fenced_transaction(None, async |tx| {
        let session = persisted_session(tx, request.session_id.as_deref()).await?;
        let closed = close_one(tx, request, "explicit", evaluator).await?;
        let mut closed_ancestors = Vec::new();
        if closed {
            let mut parent = parent_of(tx, &request.task_id).await?;
            while let Some(parent_id) = parent {
                let ancestor = CloseRequest {
                    task_id: parent_id.clone(),
                    session_id: session.clone(),
                    reason: request.reason.clone(),
                    facts: Map::new(),
                    prospective_commits: None,
                    expected_closure_revision: None,
                };
                match close_one(tx, &ancestor, "ancestor", evaluator).await {
                    Ok(true) => closed_ancestors.push(parent_id.clone()),
                    Ok(false)
                    | Err(
                        CloseRefusal::NotFound(_)
                        | CloseRefusal::Blocked(_)
                        | CloseRefusal::Stale(_)
                        | CloseRefusal::Unevaluated,
                    ) => break,
                    Err(other) => return Err(other),
                }
                parent = parent_of(tx, &parent_id).await?;
            }
        }
        Ok(Closed {
            task_id: request.task_id.clone(),
            closed_ancestors,
        })
    })
    .await
}

/// The reason check (`validate_task_close_reason`) and a task id the statements can bind; a
/// malformed id would otherwise abort the transaction at its first cast.
fn validate(request: &CloseRequest) -> Result<(), CloseRefusal> {
    let reason = &request.reason;
    if reason.trim().is_empty() || reason.chars().count() > MAX_REASON_CHARS {
        return Err(CloseRefusal::InvalidReason);
    }
    if uuid::Uuid::parse_str(&request.task_id).is_err() {
        return Err(CloseRefusal::NotFound(request.task_id.clone()));
    }
    Ok(())
}

/// The generic refusal for an evaluation with no decision. The boundary's cause text can
/// echo the captured definition, which may hold a credential, so it is dropped here: the
/// diagnostic records only the task, the intent and whether the owner failed or timed out.
/// The owner behind the boundary keeps its own diagnostics.
fn unevaluated(task_id: &str, intent: &str, error: &ClosureEvaluationError) -> CloseRefusal {
    let outcome = match error {
        ClosureEvaluationError::Failed(_) => "failed",
        ClosureEvaluationError::TimedOut => "timed_out",
    };
    tracing::warn!(target: "gobby.tasks", %task_id, intent, outcome, "closure evaluation produced no decision");
    CloseRefusal::Unevaluated
}

/// `_close_task_in_txn` for one task: `Ok(false)` when it was already closed.
async fn close_one(
    tx: &Transaction<'_>,
    request: &CloseRequest,
    intent: &str,
    evaluator: &dyn ClosureEvaluator,
) -> Result<bool, CloseRefusal> {
    let open = tx
        .query_opt(
            "SELECT closed_at IS NULL FROM tasks WHERE id = $1::text::uuid FOR NO KEY UPDATE",
            &[&request.task_id],
        )
        .await?
        .map(|row| row.try_get::<_, bool>(0))
        .transpose()
        .map_err(row_error)?;
    match open {
        None => return Err(CloseRefusal::NotFound(request.task_id.clone())),
        Some(false) => return Ok(false),
        Some(true) => {}
    }
    let mut facts = request.facts.clone();
    facts.insert("closure_intent".to_owned(), json!(intent));
    let prepared = capture::capture(
        tx,
        &capture::Capture {
            request,
            facts: &facts,
            check_protections: intent == "explicit",
        },
    )
    .await?;
    let decision = evaluator
        .evaluate(&prepared.snapshot, &prepared.agent, &prepared.rules)
        .await
        .map_err(|error| unevaluated(&request.task_id, intent, &error))?;
    if let Some(expected) = &request.expected_closure_revision
        && decision.snapshot_revision != *expected
    {
        return Err(CloseRefusal::Stale(request.task_id.clone()));
    }
    if !decision.allowed {
        return Err(CloseRefusal::Blocked(decision));
    }
    let session = persisted_session(tx, request.session_id.as_deref()).await?;
    let updated = tx
        .execute(
            "UPDATE tasks
                SET closed_at = now(), closed_reason = $2, closed_in_session_id = $3::text::uuid,
                    closed_commit_sha = NULL, escalated_at = NULL, escalation_reason = NULL,
                    is_escalated = FALSE, claimed_by_session_id = NULL, updated_at = now()
              WHERE id = $1::text::uuid AND closed_at IS NULL",
            &[&request.task_id, &request.reason, &session],
        )
        .await?;
    if updated == 0 {
        return Err(CloseRefusal::Stale(request.task_id.clone()));
    }
    Ok(true)
}

/// `_session_exists`: the session id the close records, when it names a stored session.
async fn persisted_session(
    tx: &Transaction<'_>,
    session_id: Option<&str>,
) -> Result<Option<String>, CloseRefusal> {
    let Some(session) = session_id.and_then(|id| uuid::Uuid::parse_str(id).ok()) else {
        return Ok(None);
    };
    tx.query_opt("SELECT id::text FROM sessions WHERE id = $1", &[&session])
        .await?
        .map(|row| row.try_get::<_, String>(0))
        .transpose()
        .map_err(row_error)
}

async fn parent_of(tx: &Transaction<'_>, task_id: &str) -> Result<Option<String>, CloseRefusal> {
    Ok(tx
        .query_opt(
            "SELECT parent_task_id::text FROM tasks WHERE id = $1::text::uuid",
            &[&task_id],
        )
        .await?
        .map(|row| row.try_get::<_, Option<String>>(0))
        .transpose()
        .map_err(row_error)?
        .flatten())
}

pub(crate) fn row_error(error: tokio_postgres::Error) -> CloseRefusal {
    CloseRefusal::Transaction(gobby_core::postgres_pool::RowError::from(error).into())
}
