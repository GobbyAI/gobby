//! The native close service: a transaction-captured closure snapshot, one evaluation through
//! the fallible [`ClosureEvaluator`] boundary, and the close write with its eligible ancestor
//! walk (tasks-family 3.7; D41; D63).
//!
//! Python's contract: `prepare_closure` (`src/gobby/tasks/closure_snapshot.py:138-269`),
//! `_close_task_in_txn` and `close_eligible_parent_chain`
//! (`src/gobby/storage/tasks/_close.py:32-220`), and the definition checks of `_evaluate_close`
//! (`src/gobby/mcp_proxy/tools/tasks/_lifecycle_close.py:92-105`). Git-derived facts arrive
//! in [`CloseRequest::facts`]; their derivation is a separate surface.
//!
//! No evaluation await holds a transaction, a row or table lock, or a pooled connection. Each
//! capture runs in a short transaction that ends before its evaluation. Only the close-only
//! per-task claim ([`inflight`]) is held across the awaits, and it serializes closes of the
//! task, nothing else. The close commits in one final fenced transaction that relocks and
//! recaptures every level it writes and compares the recapture with what was evaluated; any
//! change refuses or ends the walk, as a stale capture always has.

mod capture;
mod definition;
pub mod envelope;
mod envelope_git;
mod inflight;
mod landing;
pub(crate) mod plain;
pub(crate) mod repair;
mod rules;
pub use rules::read_installed_project_policy;
mod version_receipts;

pub use envelope_git::dirty_paths;

use std::fmt;

use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use serde_json::{Map, Value, json};

use crate::closure::{ClosureDecision, ClosureEvaluationError, ClosureEvaluator, ClosureSnapshot};
use crate::policy::ProtectionRefusal;
use crate::write::create::{TaskRowLock, task_rows_by_depth};

pub(crate) use definition::task_scope_refusal;
pub(crate) use landing::{Admission, admit, version_transform};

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

impl Closed {
    /// What a close of `task_id` answers; `None` is a task that was already closed.
    fn of(committed: Option<(Self, String)>, task_id: &str) -> Self {
        committed.map_or_else(
            || Self {
                task_id: task_id.to_owned(),
                closed_ancestors: Vec::new(),
            },
            |(closed, _)| closed,
        )
    }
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
    /// The explicit close SHA did not resolve to a commit.
    InvalidCommit,
    /// The close could not prove the supplied checkout belongs to the task.
    InvalidProjectPath(String),
    /// This daemon cannot inspect Git state for a caller on another machine.
    RemoteSession,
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
    /// The caller's installed definition excludes the task from its close scope.
    ScopeForbidden(String),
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
            Self::InvalidCommit => "invalid_commit_sha",
            Self::InvalidProjectPath(_) => "invalid_project_path",
            Self::RemoteSession => "remote_session_ownership",
            Self::NotFound(_) => "task_not_found",
            Self::Stale(_) => "close_state_changed",
            Self::SnapshotUnavailable(_) | Self::Unevaluated => "closure_snapshot_unavailable",
            Self::Protected(_) => "task_protected",
            Self::ScopeForbidden(_) => "task_close_scope_forbidden",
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
            Self::InvalidCommit => f.write_str("commit_sha must resolve to a commit."),
            Self::InvalidProjectPath(cause) => f.write_str(cause),
            Self::RemoteSession => f.write_str("The closing session belongs to another machine."),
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
            Self::ScopeForbidden(cause) => f.write_str(cause),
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
    prepare_with_git(pool, request, None).await
}

async fn prepare_with_git(
    pool: &Pool,
    request: &CloseRequest,
    evidence: Option<&envelope::GitEvidence>,
) -> Result<PreparedClosure, CloseRefusal> {
    validate(request)?;
    pool.transaction(None, async |tx| {
        capture::capture(tx, &capture::Capture::preview(request, evidence)).await
    })
    .await
}

/// Close `request.task_id` under its evaluated decision, then each ancestor left with no open
/// child whose own evaluation allows it. An ancestor that is missing, blocked or stale stops
/// the walk open, as in `close_eligible_parent_chain`; so does one whose evaluation failed or
/// timed out (D41), and one whose inputs changed during its evaluation. The leaf's close still
/// commits in those cases. Any other ancestor refusal, a capture failure
/// (`closure_snapshot_unavailable`) included, refuses the whole close with nothing written, as
/// Python's `AttestationError` does. A leaf whose inputs changed during its evaluation refuses
/// `Stale`, and so does a second close of a task whose close is in flight.
///
/// Every level is written with one close time: the first transaction to apply the leaf's close
/// fixes it, so an ancestor's evaluated capture, which embeds the leaf's closed row, matches
/// its final recapture. When the walk evaluates an ancestor, that time precedes the commit by
/// those evaluations.
pub async fn close_task(
    pool: &Pool,
    request: &CloseRequest,
    evaluator: &dyn ClosureEvaluator,
) -> Result<Closed, CloseRefusal> {
    let committed = commit_close(pool, request, evaluator, None, async || Ok(())).await?;
    Ok(Closed::of(committed, &request.task_id))
}

async fn commit_close(
    pool: &Pool,
    request: &CloseRequest,
    evaluator: &dyn ClosureEvaluator,
    evidence: Option<&envelope::GitEvidence>,
    recheck: impl AsyncFnOnce() -> Result<(), CloseRefusal>,
) -> Result<Option<(Closed, String)>, CloseRefusal> {
    let terms = Terms {
        evidence,
        commit: None,
        check_protections: true,
    };
    commit_close_on(pool, request, evaluator, terms, recheck).await
}

/// What an explicit close holds apart from its request and the policy facts.
#[derive(Clone, Copy)]
struct Terms<'a> {
    evidence: Option<&'a envelope::GitEvidence>,
    /// The closing commit, stored without showing it to the policy. Without one, the
    /// `candidate_commit_sha` fact is stored.
    commit: Option<&'a str>,
    /// Refuse a protected task to a caller bound by task protections, at the first capture
    /// and at the recheck.
    check_protections: bool,
}

async fn commit_close_on(
    pool: &Pool,
    request: &CloseRequest,
    evaluator: &dyn ClosureEvaluator,
    terms: Terms<'_>,
    recheck: impl AsyncFnOnce() -> Result<(), CloseRefusal>,
) -> Result<Option<(Closed, String)>, CloseRefusal> {
    let task = validate(request)?;
    let pool_identity = std::ptr::from_ref(pool).addr();
    let Some(_claim) = inflight::CLOSING.claim(pool_identity, task) else {
        return Err(CloseRefusal::Stale(request.task_id.clone()));
    };
    let mut facts = request.facts.clone();
    facts.insert("closure_intent".to_owned(), json!("explicit"));
    let first = pool
        .fenced_transaction(None, async |tx| {
            let session = persisted_session(tx, request.session_id.as_deref()).await?;
            match is_open(tx, &request.task_id).await? {
                None => return Err(CloseRefusal::NotFound(request.task_id.clone())),
                Some(false) => return Ok(None),
                Some(true) => {}
            }
            let capture = capture::Capture {
                request,
                facts: &facts,
                check_protections: terms.check_protections,
                evidence: terms.evidence,
                fence: false,
                landing: false,
            };
            let prepared = capture::capture(tx, &capture).await?;
            let parent = parent_of(tx, &request.task_id).await?;
            Ok(Some((session, prepared, parent)))
        })
        .await?;
    let Some((session, prepared, parent)) = first else {
        return Ok(None);
    };
    let decision = evaluator
        .evaluate(&prepared.snapshot, &prepared.agent, &prepared.rules)
        .await
        .map_err(|error| unevaluated(&request.task_id, "explicit", &error))?;
    if let Some(expected) = &request.expected_closure_revision
        && decision.snapshot_revision != *expected
    {
        return Err(CloseRefusal::Stale(request.task_id.clone()));
    }
    if !decision.allowed {
        return Err(CloseRefusal::Blocked(decision));
    }
    let mut walk = Walk {
        session,
        stamp: None,
        levels: vec![Level {
            request: request.clone(),
            facts,
            explicit: true,
            check_protections: terms.check_protections,
            commit: terms.commit.map(str::to_owned),
            evidence: terms.evidence.cloned(),
            prepared,
        }],
    };
    walk.collect_ancestors(pool, parent, &request.reason, evaluator)
        .await?;
    recheck().await?;
    pool.fenced_transaction(None, async |tx| {
        let held = walk.replay(tx, true, None).await?;
        let stamp = walk.stamp.take().ok_or(CloseRefusal::SnapshotUnavailable(
            "missing committed closure time",
        ))?;
        Ok(Some((
            Closed {
                task_id: request.task_id.clone(),
                closed_ancestors: walk.levels[1..held]
                    .iter()
                    .map(|level| level.request.task_id.clone())
                    .collect(),
            },
            stamp,
        )))
    })
    .await
}

/// The ancestors a vacated parent's walk closed, nearest first, and their committed close time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VacatedClose {
    pub closed: Vec<String>,
    pub stamp: String,
}

/// Applies the implicit close walk after a CRUD mutation has committed. `None` when the walk
/// closed nothing.
pub(crate) async fn close_vacated_parent(
    pool: &Pool,
    parent_id: &str,
    evaluator: &dyn ClosureEvaluator,
) -> Result<Option<VacatedClose>, CloseRefusal> {
    let mut walk = Walk {
        session: None,
        stamp: None,
        levels: Vec::new(),
    };
    walk.collect_ancestors(pool, Some(parent_id.to_owned()), "done", evaluator)
        .await?;
    if walk.levels.is_empty() {
        return Ok(None);
    }
    pool.fenced_transaction(None, async |tx| {
        let held = walk.replay(tx, false, None).await?;
        // A prospective replay can leave a stamp behind when this one closes nothing.
        Ok(walk
            .stamp
            .take()
            .filter(|_| held > 0)
            .map(|stamp| VacatedClose {
                closed: walk.levels[..held]
                    .iter()
                    .map(|level| level.request.task_id.clone())
                    .collect(),
                stamp,
            }))
    })
    .await
}

/// One level the close writes: its request and capture inputs, and the capture its evaluation
/// allowed.
struct Level {
    request: CloseRequest,
    facts: Map<String, Value>,
    explicit: bool,
    check_protections: bool,
    commit: Option<String>,
    evidence: Option<envelope::GitEvidence>,
    prepared: PreparedClosure,
}

impl Level {
    fn capture(&self) -> capture::Capture<'_> {
        capture::Capture {
            request: &self.request,
            facts: &self.facts,
            check_protections: self.check_protections,
            evidence: self.evidence.as_ref(),
            fence: false,
            landing: false,
        }
    }
}

/// The evaluated levels, leaf first, the session every level records, and the close time once
/// a transaction has fixed it.
struct Walk {
    session: Option<String>,
    stamp: Option<String>,
    levels: Vec<Level>,
}

impl Walk {
    async fn collect_ancestors(
        &mut self,
        pool: &Pool,
        mut parent: Option<String>,
        reason: &str,
        evaluator: &dyn ClosureEvaluator,
    ) -> Result<(), CloseRefusal> {
        while let Some(parent_id) = parent.take() {
            let ancestor = CloseRequest {
                task_id: parent_id,
                session_id: self.session.clone(),
                reason: reason.to_owned(),
                facts: Map::new(),
                prospective_commits: None,
                expected_closure_revision: None,
            };
            let mut facts = Map::new();
            facts.insert("closure_intent".to_owned(), json!("ancestor"));
            let Some((prepared, next)) = prospective(pool, self, &ancestor, &facts).await? else {
                break;
            };
            let allowed = match evaluator
                .evaluate(&prepared.snapshot, &prepared.agent, &prepared.rules)
                .await
            {
                Ok(decision) => decision.allowed,
                Err(error) => {
                    unevaluated(&ancestor.task_id, "ancestor", &error);
                    false
                }
            };
            if !allowed {
                break;
            }
            self.levels.push(Level {
                request: ancestor,
                facts,
                explicit: false,
                check_protections: false,
                commit: None,
                evidence: None,
                prepared,
            });
            parent = next;
        }
        Ok(())
    }

    /// Relocks, recaptures and compares each evaluated level in order, closing each one that
    /// still matches. A changed leaf refuses `Stale`; a missing, closed or changed ancestor
    /// ends the walk there. Returns how many levels it closed. `fence` marks the final replay,
    /// whose explicit level holds its scope's assignment until the close commits.
    async fn replay(
        &mut self,
        tx: &Transaction<'_>,
        fence: bool,
        prospective: Option<&CloseRequest>,
    ) -> Result<usize, CloseRefusal> {
        if let Some(leaf) = self.levels.first().filter(|level| level.explicit)
            && persisted_session(tx, leaf.request.session_id.as_deref()).await? != self.session
        {
            return Err(CloseRefusal::Stale(leaf.request.task_id.clone()));
        }
        // Capture takes session and ledger shares. Lock the entire walk before its first capture.
        let tasks: Vec<_> = self
            .levels
            .iter()
            .map(|level| level.request.task_id.clone())
            .chain(prospective.map(|ancestor| ancestor.task_id.clone()))
            .collect();
        task_rows_by_depth(tx, &tasks, None, TaskRowLock::NoKeyUpdate).await?;
        for (index, level) in self.levels.iter().enumerate() {
            let task_id = &level.request.task_id;
            let matches = is_open(tx, task_id).await? == Some(true)
                && match capture::capture(
                    tx,
                    &capture::Capture {
                        fence: fence && level.explicit,
                        ..level.capture()
                    },
                )
                .await
                {
                    Ok(current) => same(&current, &level.prepared),
                    Err(CloseRefusal::NotFound(_) | CloseRefusal::Stale(_)) if !level.explicit => {
                        false
                    }
                    Err(other) => return Err(other),
                };
            if !matches {
                if level.explicit {
                    return Err(CloseRefusal::Stale(task_id.clone()));
                }
                return Ok(index);
            }
            write_close(tx, level, &self.session, &mut self.stamp).await?;
        }
        Ok(self.levels.len())
    }
}

/// How a prospective pass ends: it always rolls back, carrying its answer out as the error.
enum Pass {
    /// The ancestor's capture, and its parent.
    Captured(Box<PreparedClosure>, Option<String>),
    /// The walk ends here: an evaluated level or the ancestor no longer qualifies.
    Stop,
    Refused(CloseRefusal),
}

impl From<CloseRefusal> for Pass {
    fn from(refusal: CloseRefusal) -> Self {
        Self::Refused(refusal)
    }
}

impl From<TransactionError> for Pass {
    fn from(error: TransactionError) -> Self {
        Self::Refused(error.into())
    }
}

/// Captures `ancestor` as it would be once the evaluated levels close: a short transaction
/// replays those closes, captures the ancestor, then rolls everything back. `None` ends the
/// walk; a capture failure refuses the whole close.
async fn prospective(
    pool: &Pool,
    walk: &mut Walk,
    ancestor: &CloseRequest,
    facts: &Map<String, Value>,
) -> Result<Option<(PreparedClosure, Option<String>)>, CloseRefusal> {
    let outcome = pool
        .fenced_transaction(None, async |tx| -> Result<std::convert::Infallible, Pass> {
            if walk.replay(tx, false, Some(ancestor)).await? < walk.levels.len()
                || is_open(tx, &ancestor.task_id).await? != Some(true)
            {
                return Err(Pass::Stop);
            }
            let capture = capture::Capture {
                request: ancestor,
                facts,
                check_protections: false,
                evidence: None,
                fence: false,
                landing: false,
            };
            let prepared = match capture::capture(tx, &capture).await {
                Ok(prepared) => prepared,
                Err(CloseRefusal::NotFound(_) | CloseRefusal::Stale(_)) => return Err(Pass::Stop),
                Err(other) => return Err(other.into()),
            };
            let parent = parent_of(tx, &ancestor.task_id).await?;
            Err(Pass::Captured(Box::new(prepared), parent))
        })
        .await;
    match outcome {
        Ok(never) => match never {},
        Err(Pass::Captured(prepared, parent)) => Ok(Some((*prepared, parent))),
        Err(Pass::Stop) => Ok(None),
        Err(Pass::Refused(refusal)) => Err(refusal),
    }
}

/// Whether a recapture equals the evaluated capture, input for input. Compared in memory only:
/// `agent` can hold a credential.
fn same(current: &PreparedClosure, evaluated: &PreparedClosure) -> bool {
    current.snapshot == evaluated.snapshot
        && current.agent == evaluated.agent
        && current.rules == evaluated.rules
}

/// The reason check (`validate_task_close_reason`) and a task id the statements can bind; a
/// malformed id would otherwise abort the transaction at its first cast. Returns the canonical
/// id, so every spelling of one task claims the same key.
fn validate(request: &CloseRequest) -> Result<uuid::Uuid, CloseRefusal> {
    validate_reason(&request.reason)?;
    uuid::Uuid::parse_str(&request.task_id)
        .map_err(|_| CloseRefusal::NotFound(request.task_id.clone()))
}

pub(crate) fn validate_reason(reason: &str) -> Result<(), CloseRefusal> {
    if reason.trim().is_empty() || reason.chars().count() > MAX_REASON_CHARS {
        return Err(CloseRefusal::InvalidReason);
    }
    Ok(())
}

/// The generic refusal for an evaluation with no decision. The boundary's cause text can
/// echo the captured definition, which may hold a credential, so it is dropped here: the
/// diagnostic records only the task, the intent and whether the owner failed or timed out.
/// The owner behind the boundary keeps its own diagnostics.
pub(crate) fn unevaluated(
    task_id: &str,
    intent: &str,
    error: &ClosureEvaluationError,
) -> CloseRefusal {
    let outcome = match error {
        ClosureEvaluationError::Failed(_) => "failed",
        ClosureEvaluationError::TimedOut => "timed_out",
    };
    tracing::warn!(target: "gobby.tasks", %task_id, intent, outcome, "closure evaluation produced no decision");
    CloseRefusal::Unevaluated
}

/// The task row locked for the close: whether it is open, `None` when it does not exist.
async fn is_open(tx: &Transaction<'_>, task_id: &str) -> Result<Option<bool>, CloseRefusal> {
    tx.query_opt(
        "SELECT closed_at IS NULL FROM tasks WHERE id = $1::text::uuid FOR NO KEY UPDATE",
        &[&task_id],
    )
    .await?
    .map(|row| row.try_get::<_, bool>(0))
    .transpose()
    .map_err(row_error)
}

/// `_close_task_in_txn`'s write for one locked, open task, at the close time `stamp`; the
/// first write, when no time is fixed yet, fixes it as its transaction's `now()`.
async fn write_close(
    tx: &Transaction<'_>,
    level: &Level,
    session: &Option<String>,
    stamp: &mut Option<String>,
) -> Result<(), CloseRefusal> {
    let request = &level.request;
    let commits = request
        .prospective_commits
        .as_ref()
        .map(|commits| json!(commits));
    let candidate = level.commit.as_deref().or_else(|| {
        request
            .facts
            .get("candidate_commit_sha")
            .and_then(Value::as_str)
    });
    let closed_at = tx
        .query_opt(
            "UPDATE tasks
                SET closed_at = COALESCE($4::text::timestamptz, now()), closed_reason = $2,
                    closed_in_session_id = $3::text::uuid, closed_commit_sha = $6,
                    commits = COALESCE($5::jsonb, commits),
                    escalated_at = NULL, escalation_reason = NULL, is_escalated = FALSE,
                    claimed_by_session_id = NULL,
                    updated_at = COALESCE($4::text::timestamptz, now())
              WHERE id = $1::text::uuid AND closed_at IS NULL
              RETURNING closed_at::text",
            &[
                &request.task_id,
                &request.reason,
                session,
                &*stamp,
                &commits,
                &candidate,
            ],
        )
        .await?
        .ok_or_else(|| CloseRefusal::Stale(request.task_id.clone()))?
        .try_get::<_, String>(0)
        .map_err(row_error)?;
    stamp.get_or_insert(closed_at);
    Ok(())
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
