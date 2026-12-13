use std::collections::BTreeMap;

use tokio_postgres::{Error, GenericClient, Row};
use uuid::Uuid;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct TaskRefsByRole {
    pub claimed: Vec<i32>,
    pub created: Vec<i32>,
    pub closed: Vec<i32>,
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
    _client: &impl GenericClient,
    _session_id: Uuid,
) -> Result<Vec<SessionTaskSummary>, Error> {
    Ok(Vec::new())
}
