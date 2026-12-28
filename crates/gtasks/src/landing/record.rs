//! What a landing stores: its receipt, its messages and the task's worktree mark
//! (`src/gobby/tasks/close_receipts.py`, `src/gobby/tasks/land_commit.py:286-364,493-521`).
//!
//! The ref has already moved when these run, so a storage failure is reported in the answer and
//! never as a failed landing.

use std::collections::BTreeSet;
use std::path::Path;

use gobby_core::json::{CANONICAL, Json, dumps};
use gobby_core::postgres_pool::{DedicatedSession, RowError, Transaction, TransactionError};
use serde_json::{Map, Value, json};
use tokio_postgres::{Error, Row};
use uuid::Uuid;

use super::git::{Git, GitError};
use super::{Landing, Task};

/// The task's receipts, oldest first, for task `$1`.
pub(super) const RECEIPTS: &str = "SELECT id::text, author, body FROM task_comments
     WHERE task_id = $1 AND author_type = 'close_receipt'
     ORDER BY created_at, id";

/// One stored landing receipt.
pub(super) struct Receipt {
    id: String,
    author: String,
    pub(super) commit: String,
    pub(super) facts: Map<String, Value>,
}

impl Receipt {
    /// `_receipt_result`.
    pub(super) fn answer(&self, already_landed: bool) -> Map<String, Value> {
        let mut answer = facts_answer(&self.commit, &self.facts);
        answer.insert("receipt_id".to_owned(), json!(self.id));
        answer.insert("already_landed".to_owned(), json!(already_landed));
        let lander = self.facts.get("landed_by_session_id");
        answer.insert(
            "landed_by_session_id".to_owned(),
            lander.map_or_else(|| json!(self.author), shown),
        );
        answer
    }
}

/// Reads [`RECEIPTS`] rows. An unreadable body, or one of a retired kind, is no receipt.
pub(super) fn receipts(rows: &[Row]) -> Result<Vec<Receipt>, Error> {
    let mut receipts = Vec::new();
    for row in rows {
        let body: String = row.try_get(2)?;
        let Ok(Value::Object(mut body)) = serde_json::from_str(&body) else {
            continue;
        };
        if body.get("kind") != Some(&json!("landing")) {
            continue;
        }
        let (Some(Value::String(commit)), Some(Value::Object(facts))) =
            (body.remove("commit_sha"), body.remove("facts"))
        else {
            continue;
        };
        receipts.push(Receipt {
            id: row.try_get(0)?,
            author: row.try_get(1)?,
            commit,
            facts,
        });
    }
    Ok(receipts)
}

/// Python's `str(value)` for the values a fact holds.
fn shown(value: &Value) -> Value {
    json!(
        value
            .as_str()
            .map_or_else(|| value.to_string(), str::to_owned)
    )
}

/// `_facts_result`.
fn facts_answer(sha: &str, facts: &Map<String, Value>) -> Map<String, Value> {
    let mut answer = Map::new();
    answer.insert("landed".to_owned(), json!(true));
    answer.insert("commit_sha".to_owned(), json!(sha));
    for key in [
        "branch",
        "landed_tip",
        "observed_tip",
        "mode",
        "activation_class",
        "provenance",
    ] {
        let value = facts.get(key).map_or_else(|| json!("unknown"), shown);
        answer.insert(key.to_owned(), value);
    }
    for key in [
        "merge_commit",
        "admission_basis",
        "admission_policy_revision",
        "admission_snapshot_revision",
    ] {
        if let Some(value) = facts.get(key) {
            answer.insert(key.to_owned(), shown(value));
        }
    }
    answer
}

pub(super) struct Recorded {
    pub(super) answer: Map<String, Value>,
    pub(super) lock_usable: bool,
    pub(super) created: bool,
}

/// `_record_and_notify`: confirm receipt creation before running post-landing effects.
pub(super) async fn record(
    landing: &Landing,
    lock: &mut DedicatedSession,
    task: &Task,
    facts: Map<String, Value>,
    already_landed: bool,
) -> Recorded {
    let caller = landing.caller.session;
    let stored = landing
        .pool
        .fenced_transaction_on(lock, async |tx| {
            store(tx, task.id, caller, &landing.sha, &facts).await
        })
        .await;
    let (receipt, created) = match stored {
        Ok(Some(stored)) => stored,
        // A later call replays the receipt, or records it from the reflog.
        unstored => {
            let error = unstored.err();
            tracing::warn!(
                target: "gobby.tasks",
                task_id = %task.id,
                task_missing = error.is_none(),
                "a landing's receipt was not stored"
            );
            let mut answer = facts_answer(&landing.sha, &facts);
            answer.insert("already_landed".to_owned(), json!(already_landed));
            let lander = facts.get("landed_by_session_id").map_or_else(
                || {
                    if already_landed {
                        json!("unknown")
                    } else {
                        json!(caller)
                    }
                },
                shown,
            );
            answer.insert("landed_by_session_id".to_owned(), lander);
            answer.insert("receipt_pending".to_owned(), json!(true));
            let settled = !matches!(
                error,
                Some(
                    TransactionError::IndeterminateCommit(_)
                        | TransactionError::IndeterminateCommitTimeout
                        | TransactionError::RollbackUnconfirmed(_)
                )
            );
            return Recorded {
                answer,
                lock_usable: settled,
                created: false,
            };
        }
    };
    let mut answer = receipt.answer(already_landed || !created);
    if created {
        let unreached = notify(landing, task, &answer).await;
        if !unreached.is_empty() {
            answer.insert("notification_pending".to_owned(), json!(unreached));
        }
    }
    Recorded {
        answer,
        lock_usable: true,
        created,
    }
}

/// `record_close_receipt`: the caller's receipt for this commit and whether this call created
/// it, or `None` when the task is gone. The task's row lock serializes duplicate writes.
async fn store(
    tx: &Transaction<'_>,
    task: Uuid,
    author: Uuid,
    sha: &str,
    facts: &Map<String, Value>,
) -> Result<Option<(Receipt, bool)>, TransactionError> {
    if tx
        .query_opt("SELECT 1 FROM tasks WHERE id = $1 FOR UPDATE", &[&task])
        .await?
        .is_none()
    {
        return Ok(None);
    }
    let author = author.to_string();
    let existing = receipts(&tx.query(RECEIPTS, &[&task]).await?)
        .map_err(RowError::from)?
        .into_iter()
        .find(|receipt| receipt.author == author && receipt.commit == sha);
    if let Some(existing) = existing {
        return Ok(Some((existing, false)));
    }
    let body = json!({"kind": "landing", "commit_sha": sha, "facts": facts});
    let body = dumps(&Json::from(&body), CANONICAL).expect("landing facts are plain JSON");
    let id = Uuid::new_v4();
    tx.execute(
        "INSERT INTO task_comments (id, task_id, author, author_type, body)
         VALUES ($1, $2, $3, 'close_receipt', $4)",
        &[&id, &task, &author, &body],
    )
    .await?;
    let receipt = Receipt {
        id: id.to_string(),
        author,
        commit: sha.to_owned(),
        facts: facts.clone(),
    };
    Ok(Some((receipt, true)))
}

/// Tells the task's other sessions, and names those whose message was not stored.
async fn notify(landing: &Landing, task: &Task, answer: &Map<String, Value>) -> Vec<Uuid> {
    let caller = landing.caller.session;
    let short = |sha: &str| sha.chars().take(10).collect::<String>();
    let field = |key: &str| answer[key].as_str().unwrap_or_default();
    let content = format!(
        "Landed #{} \"{}\" {} on {} at {}; activation {}",
        task.number(),
        task.title,
        short(&landing.sha),
        field("branch"),
        short(field("landed_tip")),
        field("activation_class"),
    );
    let recipients: BTreeSet<Uuid> = [task.claimant, task.creator, task.delegator]
        .into_iter()
        .flatten()
        .filter(|recipient| *recipient != caller)
        .collect();
    let mut unreached = Vec::new();
    for recipient in recipients {
        let stored = landing
            .services
            .messages
            .store(caller, recipient, &content)
            .await;
        if stored.is_err() {
            unreached.push(recipient);
        }
    }
    unreached
}

/// `_mark_task_worktree`: marks the task's tree merged once its HEAD holds the candidate and
/// the landed tip holds its HEAD, and says so in `answer`.
pub(super) async fn mark_worktree(
    landing: &Landing,
    lock: &mut DedicatedSession,
    answer: &mut Map<String, Value>,
) {
    let merged = match worktree(landing, lock).await {
        Ok(Some(tree)) => {
            answer.insert("worktree_id".to_owned(), json!(tree.id));
            let markable = matches!(tree.status.as_deref(), Some("active" | "stale"));
            tree.status.as_deref() == Some("merged")
                || (markable && mark(landing, lock, &tree, answer).await)
        }
        Ok(None) => false,
        Err(_) => {
            unmarked(landing);
            false
        }
    };
    answer.insert("worktree_merged".to_owned(), json!(merged));
}

/// A storage error can name the hub's endpoint, so it is not logged.
fn unmarked(landing: &Landing) {
    tracing::warn!(
        target: "gobby.tasks",
        task_id = %landing.task,
        "a landed task's worktree was not marked"
    );
}

struct Tree {
    id: Uuid,
    status: Option<String>,
    path: String,
}

/// `LocalWorktreeManager.get_by_task`.
async fn worktree(landing: &Landing, lock: &DedicatedSession) -> Result<Option<Tree>, Error> {
    let row = lock
        .client()
        .query_opt(
            "SELECT id, status, worktree_path FROM worktrees
             WHERE task_id = $1 AND machine_id = $2 AND status IS DISTINCT FROM 'deleting'
             ORDER BY CASE status WHEN 'active' THEN 0 WHEN 'stale' THEN 1 WHEN 'merged' THEN 2
                                  WHEN 'abandoned' THEN 3 ELSE 4 END,
                      updated_at DESC, created_at DESC
             LIMIT 1",
            &[&landing.task, &landing.caller.machine],
        )
        .await?;
    row.map(|row| {
        Ok(Tree {
            id: row.try_get(0)?,
            status: row.try_get(1)?,
            path: row.try_get(2)?,
        })
    })
    .transpose()
}

async fn mark(
    landing: &Landing,
    lock: &mut DedicatedSession,
    tree: &Tree,
    answer: &Map<String, Value>,
) -> bool {
    let field = |key: &str| answer[key].as_str().unwrap_or_default();
    let (commit, tip) = (field("commit_sha"), field("landed_tip"));
    let path = Path::new(&tree.path);
    // A tree Git cannot read stays unmarked for the sweeper to judge.
    let Ok(Some(branch)) = contained(&landing.git, &landing.main, path, commit, tip).await else {
        return false;
    };
    let marked: Result<u64, TransactionError> = landing
        .pool
        .fenced_transaction_on(lock, async |tx| {
            // The branch is Git's: the registry's label can be stale.
            tx.execute(
                "UPDATE worktrees
                 SET status = 'merged', merged_at = now(), cleanup_after = now(),
                     updated_at = now(), branch_name = COALESCE($3, branch_name)
                 WHERE id = $1 AND machine_id = $2 AND status IN ('active', 'stale')",
                &[&tree.id, &landing.caller.machine, &branch],
            )
            .await
        })
        .await;
    if marked.is_err() {
        unmarked(landing);
    }
    marked.is_ok_and(|rows| rows > 0)
}

/// The tree's branch, once its HEAD lies between the candidate and the landed tip.
async fn contained(
    git: &Git,
    main: &Path,
    path: &Path,
    commit: &str,
    tip: &str,
) -> Result<Option<Option<String>>, GitError> {
    if !path.is_dir() {
        return Ok(None);
    }
    let Some(head) = git.resolve(path, "HEAD").await else {
        return Ok(None);
    };
    if !git.ancestor(main, commit, &head).await? || !git.ancestor(main, &head, tip).await? {
        return Ok(None);
    }
    git.branch(path).await.map(Some)
}
