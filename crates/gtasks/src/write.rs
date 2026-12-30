//! Native task writes: create, update, delete, the dependency graph, comments, task
//! annotations, claims, lifecycle transitions and the stale claim sweep.
//!
//! Every entry point runs inside the shared fenced transaction
//! (`Pool::transaction`), so a write under a revoked lease refuses before any
//! statement runs. The routes and tools that reach these entry points stay
//! proxied to Python until their shared contracts land (plan sections 2 and 8).

use std::fmt;
use std::future::Future;
use std::path::PathBuf;

use gobby_core::postgres_pool::{FenceCapture, Pool, RowError, Transaction, TransactionError};
use gobby_core::session_variables::SessionVariableError;
use gobby_core::write_fence::StaleAuthority;
use serde_json::Value;
use tokio_postgres::Row;
use tokio_postgres::types::FromSql;

use crate::targets::CheckoutRefusal;

pub mod annotations;
pub mod backup;
pub mod claim_transfer;
pub mod claims;
pub mod comments;
pub mod create;
pub mod crud;
pub mod dependencies;
pub mod dispatch_mutex;
pub(crate) mod expansion;
pub mod labels;
pub mod observed_files;
pub mod ops;
pub mod run_claim_release;
pub mod sweep;
pub(crate) mod task_history;
pub mod transitions;
pub mod update;

#[cfg(test)]
tokio::task_local! {
    pub(super) static GRAPH_RETRY: tokio::sync::mpsc::Sender<tokio::sync::oneshot::Sender<()>>;
}

/// Restart a rolled-back graph read under the authority that admitted the original write.
async fn retry_task_graph<T, E, F>(
    pool: &Pool,
    attempt: impl Fn() -> F + Send,
    changed: impl Fn(&E) -> bool + Send,
) -> Result<T, E>
where
    E: From<TransactionError>,
    F: Future<Output = Result<T, E>> + Send,
{
    let fence = FenceCapture::current_for(pool).unwrap_or_else(|| pool.capture_fence());
    let armed = fence.is_armed_for(pool);
    fence
        .scope(async {
            for _ in 0..2 {
                match attempt().await {
                    Err(error) if changed(&error) => {}
                    result => return result,
                }
                #[cfg(test)]
                if let Ok(observer) = GRAPH_RETRY.try_with(Clone::clone) {
                    let (resume, wait) = tokio::sync::oneshot::channel();
                    if observer.send(resume).await.is_ok() {
                        let _ = wait.await;
                    }
                }
                if armed && !pool.capture_fence().is_armed_for(pool) {
                    return Err(TransactionError::from(StaleAuthority::revoked()).into());
                }
            }
            attempt().await
        })
        .await
}

pub(crate) use crate::model::isoformat;
pub use crate::policy::{ProtectionRefusal, protection_refusal};

/// Why a native task write refused or failed. Nothing is committed on any
/// variant.
#[derive(Debug)]
pub enum WriteError {
    /// An artifact batch would leave the row violating one of Python's artifact
    /// rules (`TaskArtifactConstraintError`); `predicate` names the rule and the
    /// display is Python's message.
    ArtifactConstraint { predicate: String, message: String },
    /// A request Python refuses with `ValueError` (HTTP 400); the text is
    /// Python's message.
    Invalid(String),
    /// The parent a new task would attach to is closed (`ParentTaskClosedError`, a
    /// `ValueError`, HTTP 400). `parent_ref` is `#N`, or the id when it has none.
    ParentClosed {
        parent_task_id: String,
        parent_ref: String,
    },
    /// The named task does not exist.
    NotFound(String),
    /// `add_dependency` with the same task on both ends.
    SelfDependency,
    /// A `blocks` edge would close a cycle.
    Cycle { task_id: String, depends_on: String },
    /// Delete without cascade found children.
    HasChildren(String),
    /// Delete without cascade or unlink found blocking dependents.
    HasDependents(String),
    /// The project protection policy refused the mutation.
    Protection(ProtectionRefusal),
    /// The protection policy could not be read for a project with a checkout.
    PolicyUnavailable(String),
    /// The caller's session role or definition could not be read. Python lets the storage error
    /// propagate, so the tools raise this; its text is fixed, because a storage error can name
    /// the hub's endpoint.
    DefinitionUnavailable,
    /// A claim of a closed task (`TaskClosedError`, HTTP 400).
    TaskClosed(String),
    /// Another session holds the claim (`TaskAlreadyClaimedError`, HTTP 400).
    AlreadyClaimed { task_id: String, claimed_by: String },
    /// The claim matched no row yet no owner conflicts (Python's `RuntimeError`, HTTP 500).
    ClaimUnresolved(String),
    /// The task is already escalated (`TaskAlreadyEscalatedError`, HTTP 400).
    AlreadyEscalated(String),
    /// The claimant has unclaimed edits that this claim does not adopt, or could not read.
    /// Nothing is written.
    UnadoptedEdits { session_id: String },
    /// The claimant's unclaimed edits changed while they were read for adoption. Nothing is
    /// written; the caller may retry.
    PendingEditsChanged,
    /// A backup could not be written (`TaskBackupError`); the text is Python's message.
    Backup(String),
    /// A backup file failed validation or could not be applied (`TaskRestoreError`); the
    /// text is Python's message. Nothing is restored.
    Restore(String),
    /// The restore found no backup file at its path. Python's restore returns zero here;
    /// the public tool refuses instead.
    BackupMissing(PathBuf),
    /// The MCP update's declared targets have no usable checkout; nothing is written.
    Checkout(CheckoutRefusal),
    /// A label replacement the claim, the tool's label rules or storage's removal rule
    /// refused; nothing is written.
    Label(labels::LabelRefusal),
    /// The transaction itself failed, including a stale write fence.
    Transaction(TransactionError),
}

impl fmt::Display for WriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ArtifactConstraint { message, .. } => f.write_str(message),
            Self::Invalid(message) => f.write_str(message),
            // src/gobby/storage/tasks/_models.py:179-182
            Self::ParentClosed { parent_ref, .. } => write!(
                f,
                "Parent task {parent_ref} is closed. Reopen it, or choose an open parent, \
                 before attaching work to it."
            ),
            Self::NotFound(task_id) => write!(f, "Task {task_id} not found"),
            // src/gobby/storage/task_dependencies.py:60
            Self::SelfDependency => f.write_str("Task cannot depend on itself"),
            // src/gobby/storage/task_dependencies.py:71-73
            Self::Cycle {
                task_id,
                depends_on,
            } => write!(
                f,
                "Adding dependency {task_id} blocks {depends_on} would create a cycle"
            ),
            Self::HasChildren(message) | Self::HasDependents(message) => f.write_str(message),
            Self::Protection(refusal) => write!(f, "Task mutation refused: {refusal}."),
            Self::PolicyUnavailable(cause) => {
                write!(f, "Task protection policy unavailable: {cause}")
            }
            Self::DefinitionUnavailable => f.write_str("The caller's definition could not be read"),
            // src/gobby/storage/tasks/_transitions.py:159
            Self::TaskClosed(task_id) => {
                write!(f, "Cannot claim task {task_id}: task is closed")
            }
            // src/gobby/storage/tasks/_models.py:185-191
            Self::AlreadyClaimed {
                task_id,
                claimed_by,
            } => write!(
                f,
                "Task {task_id} is already claimed by session '{claimed_by}'"
            ),
            // src/gobby/storage/tasks/_transitions.py:229
            Self::ClaimUnresolved(task_id) => {
                write!(f, "Task {task_id} claim failed without a conflicting owner")
            }
            // src/gobby/storage/tasks/_models.py:71-77
            Self::AlreadyEscalated(task_id) => write!(
                f,
                "Cannot escalate task {task_id}: task is already escalated."
            ),
            Self::UnadoptedEdits { session_id } => write!(
                f,
                "Session {session_id} has unclaimed edits that this claim cannot adopt"
            ),
            Self::PendingEditsChanged => f.write_str(
                "The session's pending edits changed during the claim. No task or claim changes \
                 were saved.",
            ),
            Self::Backup(message) | Self::Restore(message) => f.write_str(message),
            Self::BackupMissing(path) => {
                write!(f, "No task backup file found at {}", path.display())
            }
            Self::Checkout(refusal) => refusal.fmt(f),
            Self::Label(refusal) => f.write_str(&refusal.message("update_task labels")),
            Self::Transaction(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for WriteError {}

impl From<TransactionError> for WriteError {
    fn from(error: TransactionError) -> Self {
        Self::Transaction(error)
    }
}

impl From<SessionVariableError> for WriteError {
    fn from(error: SessionVariableError) -> Self {
        match error {
            SessionVariableError::Transaction(error) => Self::Transaction(error),
            // SELECT_SCOPED and the defaults read return jsonb text, so Decode is unreachable;
            // Undeclared is a caller's scope error. Neither wrote anything.
            error @ (SessionVariableError::Decode(_) | SessionVariableError::Undeclared(_)) => {
                Self::Invalid(error.to_string())
            }
        }
    }
}

/// Read one column; a decode failure is the pool's row-mapping error.
pub(crate) fn column<'a, T: FromSql<'a>>(row: &'a Row, idx: usize) -> Result<T, WriteError> {
    row.try_get(idx)
        .map_err(|error| WriteError::Transaction(RowError::from(error).into()))
}

/// The committed-state `Task.to_dict()` of `task_id` as the native task read serves it,
/// read inside `tx`.
pub(crate) async fn task_json(tx: &Transaction<'_>, task_id: &str) -> Result<Value, WriteError> {
    let sql = format!(
        "SELECT t.*, ({}) AS projected_state FROM tasks t WHERE t.id = $1::text::uuid",
        crate::query::projected_state()
    );
    let row = tx
        .query_opt(&sql, &[&task_id])
        .await?
        .ok_or_else(|| WriteError::NotFound(task_id.to_owned()))?;
    crate::model::task_projections(&row)
        .map(|(full, _)| full)
        .map_err(|error| WriteError::Transaction(RowError::from(error).into()))
}
