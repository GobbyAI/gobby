use std::collections::{BTreeMap, HashMap};

use chrono::{DateTime, Utc};
use gobby_core::postgres_pool::{Transaction, TransactionError};
use serde_json::Value;
use tokio_postgres::{Error, GenericClient, Row};
use uuid::Uuid;

use crate::model::task_projections;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct TaskRefsByRole {
    pub claimed: Vec<i32>,
    pub created: Vec<i32>,
    pub closed: Vec<i32>,
}

/// The stored sequence and labels used by the found-work policy.
#[derive(Debug, PartialEq, Eq)]
pub struct UnclaimedFoundWorkCandidate {
    pub seq_num: Option<i64>,
    pub labels: Value,
}

/// The task and session-link fields used for found-work dispositions.
#[derive(Debug, PartialEq, Eq)]
pub struct FoundWorkTaskLink {
    pub created_in_session_id: Option<Uuid>,
    pub closed_in_session_id: Option<Uuid>,
    pub closed_at: Option<DateTime<Utc>>,
    pub labels: Vec<String>,
    pub action: String,
    pub link_created_at: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
    pub title: String,
    pub description: Option<String>,
    pub delegated_to_session_id: Option<Uuid>,
}

/// Read linked tasks in the same newest-first order as the session-task store.
/// Multiple actions on a task retain their separate rows.
pub async fn found_work_task_links(
    client: &impl GenericClient,
    session: Uuid,
) -> Result<Vec<FoundWorkTaskLink>, Error> {
    let rows = client
        .query(
            "SELECT t.created_in_session_id, t.closed_in_session_id, t.closed_at, t.labels,
                    st.action, st.created_at, t.created_at, t.title, t.description,
                    t.delegated_to_session_id
             FROM session_tasks st
             JOIN tasks t ON t.id = st.task_id
             WHERE st.session_id = $1
             ORDER BY st.created_at DESC",
            &[&session],
        )
        .await?;
    rows.into_iter()
        .map(|row| {
            let labels: Option<Value> = row.try_get(3)?;
            Ok(FoundWorkTaskLink {
                created_in_session_id: row.try_get(0)?,
                closed_in_session_id: row.try_get(1)?,
                closed_at: row.try_get(2)?,
                labels: labels
                    .as_ref()
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect(),
                action: row.try_get(4)?,
                link_created_at: row.try_get(5)?,
                created_at: row.try_get(6)?,
                title: row.try_get(7)?,
                description: row.try_get(8)?,
                delegated_to_session_id: row.try_get(9)?,
            })
        })
        .collect()
}

/// Read open, unclaimed tasks created by the given session after its duty began.
/// Authored task trees and live delegate assignments are excluded in the same snapshot.
pub async fn unclaimed_found_work_candidates(
    client: &impl GenericClient,
    creator: Uuid,
    armed_after: DateTime<Utc>,
    live_statuses: &[&str],
) -> Result<Vec<UnclaimedFoundWorkCandidate>, Error> {
    let rows = client
        .query(
            "WITH RECURSIVE candidates AS (
                SELECT id, seq_num, labels, delegated_to_session_id
                FROM tasks
                WHERE created_in_session_id = $1
                  AND created_at > $2
                  AND closed_at IS NULL
                  AND claimed_by_session_id IS NULL
            ), chain AS (
                SELECT c.id AS candidate_id, t.id AS node_id, t.task_type,
                       t.created_in_session_id, t.parent_task_id, 0 AS depth
                FROM candidates c
                JOIN tasks t ON t.id = c.id
                UNION ALL
                SELECT ch.candidate_id, p.id, p.task_type,
                       p.created_in_session_id, p.parent_task_id, ch.depth + 1
                FROM chain ch
                JOIN tasks p ON p.id = ch.parent_task_id
                WHERE ch.depth < 32
            )
            SELECT c.seq_num::bigint, c.labels
            FROM candidates c
            WHERE NOT EXISTS (
                SELECT 1 FROM chain ch
                WHERE ch.candidate_id = c.id
                  AND ch.task_type = 'epic'
                  AND ch.created_in_session_id = $1
                  AND EXISTS (
                      SELECT 1 FROM tasks child
                      WHERE child.parent_task_id = ch.node_id
                        AND (
                            child.created_in_session_id = $1
                            OR EXISTS (
                                SELECT 1 FROM jsonb_array_elements_text(
                                    CASE WHEN jsonb_typeof(child.labels) = 'array'
                                         THEN child.labels ELSE '[]'::jsonb END
                                ) AS label
                                WHERE label LIKE 'expansion-run:%'
                            )
                        )
                  )
            ) AND NOT EXISTS (
                SELECT 1 FROM sessions delegate
                WHERE delegate.id = c.delegated_to_session_id
                  AND delegate.status = ANY($3)
            )
            ORDER BY c.seq_num",
            &[&creator, &armed_after, &live_statuses],
        )
        .await?;
    rows.into_iter()
        .map(|row| {
            Ok(UnclaimedFoundWorkCandidate {
                seq_num: row.try_get(0)?,
                labels: row.try_get::<_, Option<Value>>(1)?.unwrap_or(Value::Null),
            })
        })
        .collect()
}

/// One row per (session, role) for the session IDs in `$1`. Tasks without a sequence
/// number are skipped. Read the rows with [`task_refs_from_rows`].
pub const TASK_REFS_BY_SESSION: &str = "
    SELECT session_id, role, array_agg(seq_num ORDER BY seq_num)
    FROM (
        SELECT claimed_by_session_id AS session_id, 'claimed' AS role, seq_num
        FROM tasks WHERE claimed_by_session_id = ANY($1)
        UNION ALL
        SELECT created_in_session_id, 'created', seq_num
        FROM tasks WHERE created_in_session_id = ANY($1)
        UNION ALL
        SELECT closed_in_session_id, 'closed', seq_num
        FROM tasks WHERE closed_in_session_id = ANY($1)
    ) AS refs
    WHERE seq_num IS NOT NULL
    GROUP BY session_id, role";

/// Group [`TASK_REFS_BY_SESSION`] rows. Every requested session answers, with empty
/// lists when it has no tasks.
pub fn task_refs_from_rows(
    session_ids: &[Uuid],
    rows: &[Row],
) -> Result<BTreeMap<Uuid, TaskRefsByRole>, Error> {
    let mut refs: BTreeMap<Uuid, TaskRefsByRole> = session_ids
        .iter()
        .map(|&id| (id, TaskRefsByRole::default()))
        .collect();
    for row in rows {
        let entry = refs.entry(row.try_get(0)?).or_default();
        let numbers = row.try_get(2)?;
        match row.try_get::<_, &str>(1)? {
            "claimed" => entry.claimed = numbers,
            "created" => entry.created = numbers,
            _ => entry.closed = numbers,
        }
    }
    Ok(refs)
}

/// Task sequence numbers grouped by the session and the role of the reference.
pub async fn fetch_task_refs_by_session(
    client: &impl GenericClient,
    session_ids: &[Uuid],
) -> Result<BTreeMap<Uuid, TaskRefsByRole>, Error> {
    if session_ids.is_empty() {
        return Ok(BTreeMap::new());
    }
    let rows = client.query(TASK_REFS_BY_SESSION, &[&session_ids]).await?;
    task_refs_from_rows(session_ids, &rows)
}

/// The session detail's `tasks_closed`: the session's `closed` links, from any project
/// (`servers/routes/sessions/lifecycle.py:47-56`). `tasks.closed_in_session_id` is not read.
pub async fn closed_task_count(client: &impl GenericClient, session: Uuid) -> Result<i64, Error> {
    client
        .query_one(
            "SELECT COUNT(*) FROM session_tasks WHERE session_id = $1 AND action = 'closed'",
            &[&session],
        )
        .await?
        .try_get(0)
}

/// Which isolated checkout a task's artifacts name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IsolationKind {
    Worktree,
    Clone,
}

/// One claimed task's isolated checkout, as `_resolve_isolated_workspace` reads it
/// (`servers/session_changes.py:196-222`). Python's empty strings count as absent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimedIsolation {
    pub task_id: Uuid,
    pub project_id: Uuid,
    pub kind: IsolationKind,
    pub path: String,
    /// The worktree or clone row the path belongs to, by `kind`.
    pub workspace_id: Option<Uuid>,
    pub base_commit_sha: Option<String>,
}

/// The first 50 tasks the session has claimed, from any project, in `list_tasks`'
/// default hierarchy order, each with the checkout its artifacts name. A task without a
/// worktree or clone path is then left out, so it still spends one of the 50. Nothing
/// here touches the filesystem.
pub async fn claimed_isolations(
    client: &impl GenericClient,
    session: Uuid,
) -> Result<Vec<ClaimedIsolation>, Error> {
    let order = crate::query::hierarchy_page(
        client,
        "",
        "SELECT t.id, t.parent_task_id, t.priority, t.created_at FROM tasks t
         WHERE t.claimed_by_session_id = $1",
        &[&session],
        50,
        0,
    )
    .await?;
    let rows = client
        .query(
            "SELECT t.id, t.project_id, a.worktree_path, a.worktree_id, a.clone_path,
                    a.clone_id, a.base_commit_sha
             FROM tasks t JOIN task_artifacts a ON a.task_id = t.id
             WHERE t.id = ANY($1)",
            &[&order],
        )
        .await?;
    let mut by_task = HashMap::with_capacity(rows.len());
    for row in &rows {
        let (kind, path, workspace_id) = if let Some(path) = present(row.try_get(2)?) {
            (IsolationKind::Worktree, path, row.try_get(3)?)
        } else if let Some(path) = present(row.try_get(4)?) {
            (IsolationKind::Clone, path, row.try_get(5)?)
        } else {
            continue;
        };
        let task_id: Uuid = row.try_get(0)?;
        by_task.insert(
            task_id,
            ClaimedIsolation {
                task_id,
                project_id: row.try_get(1)?,
                kind,
                path,
                workspace_id,
                base_commit_sha: present(row.try_get(6)?),
            },
        );
    }
    Ok(order.iter().filter_map(|id| by_task.remove(id)).collect())
}

/// Python's `or` treats an empty string as absent.
fn present(value: Option<String>) -> Option<String> {
    value.filter(|text| !text.is_empty())
}

/// The tip the newest landing receipt on `branch` in `project` recorded, as
/// `tasks/close_receipts.py::latest_landed_tip` returns it.
pub async fn latest_landed_tip(
    client: &impl GenericClient,
    project: Uuid,
    branch: &str,
) -> Result<Option<String>, Error> {
    // json.dumps(branch): the prefilter only narrows; the decoded facts decide.
    let needle = gobby_core::json::quote(branch, true);
    let rows = client.query(LANDING_RECEIPTS, &[&project, &needle]).await?;
    landed_tip_from_rows(&rows, branch)
}

/// Read the authoritative landing tip within an existing read snapshot.
pub async fn latest_landed_tip_in(
    tx: &Transaction<'_>,
    project: Uuid,
    branch: &str,
) -> Result<Option<String>, TransactionError> {
    let needle = gobby_core::json::quote(branch, true);
    let rows = tx.query(LANDING_RECEIPTS, &[&project, &needle]).await?;
    Ok(landed_tip_from_rows(&rows, branch)?)
}

const LANDING_RECEIPTS: &str = "SELECT c.body FROM task_comments c JOIN tasks t ON t.id = c.task_id
    WHERE t.project_id = $1 AND c.author_type = 'close_receipt' AND strpos(c.body, $2) > 0
    ORDER BY c.created_at DESC, c.id DESC";

fn landed_tip_from_rows(rows: &[Row], branch: &str) -> Result<Option<String>, Error> {
    for row in rows {
        let body: String = row.try_get(0)?;
        if let Some(tip) = landed_tip(&body, branch) {
            return Ok(Some(tip));
        }
    }
    Ok(None)
}

/// A non-object body or facts reads as no tip, as Python's `isinstance(dict)` checks.
fn landed_tip(body: &str, branch: &str) -> Option<String> {
    let body: Value = serde_json::from_str(body).ok()?;
    if body.get("kind")?.as_str()? != "landing" {
        return None;
    }
    let facts = body.get("facts")?;
    if facts.get("branch")?.as_str()? != branch {
        return None;
    }
    let tip = facts.get("landed_tip")?.as_str()?;
    let sha = tip.len() == 40 && tip.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    sha.then(|| tip.to_owned())
}

/// Task IDs linked to the session, newest link first, for claimed-task context.
///
/// Every link counts, whatever its action, so a task linked twice appears twice.
pub async fn claimed_tasks(
    client: &impl GenericClient,
    session_id: Uuid,
) -> Result<Vec<Uuid>, Error> {
    client
        .query(
            "SELECT t.id
             FROM tasks t
             JOIN session_tasks st ON t.id = st.task_id
             WHERE st.session_id = $1
             ORDER BY st.created_at DESC",
            &[&session_id],
        )
        .await?
        .iter()
        .map(|row| row.try_get(0))
        .collect()
}

/// A task linked to a session, as the session summary shows it.
#[derive(Debug, PartialEq, Eq)]
pub struct SessionTaskSummary {
    pub id: Uuid,
    pub seq_num: Option<i32>,
    pub title: String,
    pub description: Option<String>,
    pub state: String,
    /// Every task this one depends on through a `blocks` edge, resolved or not.
    pub blocked_by: Vec<Uuid>,
}

/// The session's linked tasks, newest link first. Like [`claimed_tasks`], one entry per link.
///
/// As in Python, an unresolved dependency does not make the state `blocked`; only a merge hold does.
pub async fn session_task_summaries(
    client: &impl GenericClient,
    session_id: Uuid,
) -> Result<Vec<SessionTaskSummary>, Error> {
    // Python leaves the order of blockers, and of links created together, to the database.
    // The ids fix both, because a summary's stored hash covers this text.
    client
        .query(
            "SELECT t.*, ARRAY(
                 SELECT d.depends_on
                 FROM task_dependencies d
                 WHERE d.task_id = t.id AND d.dep_type = 'blocks'
                 ORDER BY d.id
             ) AS blocked_by_ids
             FROM tasks t
             JOIN session_tasks st ON t.id = st.task_id
             WHERE st.session_id = $1
             ORDER BY st.created_at DESC, st.id DESC",
            &[&session_id],
        )
        .await?
        .iter()
        .map(|row| {
            let (task, _) = task_projections(row)?;
            Ok(SessionTaskSummary {
                id: row.try_get("id")?,
                seq_num: row.try_get("seq_num")?,
                title: row.try_get("title")?,
                description: row.try_get("description")?,
                state: task["state"]["name"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                blocked_by: row.try_get("blocked_by_ids")?,
            })
        })
        .collect()
}

/// One `session_tasks` link with its task's reference, title and recorded commits, as a
/// delivered handoff's archival summary reads them.
#[derive(Debug, Clone, PartialEq)]
pub struct HandoffTaskLink {
    pub link_id: i32,
    pub task_id: Uuid,
    pub action: String,
    pub created_at: DateTime<Utc>,
    pub seq_num: Option<i32>,
    pub title: String,
    pub commits: Option<Value>,
}

/// The session's task links made at or before `authored_at`, oldest first: Python's
/// `handoff_summary._load_task_evidence` query.
pub async fn handoff_task_links(
    client: &impl GenericClient,
    session_id: Uuid,
    authored_at: DateTime<Utc>,
) -> Result<Vec<HandoffTaskLink>, Error> {
    client
        .query(
            "SELECT st.id, st.task_id, st.action, st.created_at, t.seq_num, t.title, t.commits
             FROM session_tasks AS st
             JOIN tasks AS t ON t.id = st.task_id
             WHERE st.session_id = $1 AND st.created_at <= $2
             ORDER BY st.created_at, st.id",
            &[&session_id, &authored_at],
        )
        .await?
        .iter()
        .map(|row| {
            Ok(HandoffTaskLink {
                link_id: row.try_get(0)?,
                task_id: row.try_get(1)?,
                action: row.try_get(2)?,
                created_at: row.try_get(3)?,
                seq_num: row.try_get(4)?,
                title: row.try_get(5)?,
                commits: row.try_get(6)?,
            })
        })
        .collect()
}
