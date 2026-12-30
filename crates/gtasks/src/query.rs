use std::collections::HashMap;
use std::fmt;

use chrono::{DateTime, Utc};
use serde_json::{Map, Value, json};
use tokio_postgres::{Client, Error, GenericClient, IsolationLevel, Row};
use uuid::Uuid;

use crate::model::task_projections;
use crate::ordering::{Key, hierarchy};

/// Why the lineage of a task could not be read.
#[derive(Debug)]
pub enum TaskLineageError {
    NotFound(Uuid),
    Database(Error),
}

impl fmt::Display for TaskLineageError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound(task_id) => write!(formatter, "task {task_id} not found"),
            Self::Database(error) => write!(formatter, "read task lineage: {error}"),
        }
    }
}

impl std::error::Error for TaskLineageError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::NotFound(_) => None,
            Self::Database(error) => Some(error),
        }
    }
}

/// Read the task ID followed by each distinct parent ID in traversal order.
/// The chain ends at a null parent or a repeated ID. A dangling parent is
/// included once, while a missing starting task returns `TaskLineageError::NotFound`.
pub async fn task_lineage(
    client: &impl GenericClient,
    task_id: Uuid,
) -> Result<Vec<Uuid>, TaskLineageError> {
    let rows = client
        .query(
            "WITH RECURSIVE lineage(id, parent_task_id, visited, depth) AS (
                SELECT id, parent_task_id, ARRAY[id], 0 FROM tasks WHERE id = $1
                UNION ALL
                SELECT lineage.parent_task_id, parent.parent_task_id,
                       array_append(lineage.visited, lineage.parent_task_id), lineage.depth + 1
                FROM lineage
                LEFT JOIN tasks AS parent ON parent.id = lineage.parent_task_id
                WHERE lineage.parent_task_id IS NOT NULL
                  AND NOT (lineage.parent_task_id = ANY(lineage.visited))
            )
            SELECT id FROM lineage ORDER BY depth",
            &[&task_id],
        )
        .await
        .map_err(TaskLineageError::Database)?;
    if rows.is_empty() {
        return Err(TaskLineageError::NotFound(task_id));
    }
    rows.into_iter()
        .map(|row| row.try_get(0).map_err(TaskLineageError::Database))
        .collect()
}

#[derive(Clone, Copy)]
pub enum TaskQueue {
    Ready,
    Blocked,
}

#[derive(Default, Clone, Copy)]
pub enum TaskSort {
    #[default]
    Default,
    Hierarchy,
    UpdatedAt,
    CreatedAt,
    ClosedAt,
    Priority,
}

#[derive(Default)]
pub struct ListFilters<'a> {
    pub project: Option<&'a str>,
    pub parent: Option<&'a str>,
    pub priority: Option<i32>,
    pub owner: Option<&'a str>,
    pub claimed: Option<bool>,
    pub closed: Option<bool>,
    pub escalated: Option<bool>,
    pub task_types: Option<&'a [&'a str]>,
    pub label: Option<&'a str>,
    pub labels: Option<&'a [&'a str]>,
    pub title_contains: Option<&'a str>,
    pub updated_since: Option<DateTime<Utc>>,
    pub state: Option<&'a str>,
    pub candidate: Option<bool>,
    pub sort: TaskSort,
    pub descending: bool,
}

fn conditions() -> String {
    let state = projected_state();
    format!("($1::text IS NULL OR t.project_id = $1::text::uuid)
        AND ($2::text IS NULL OR t.parent_task_id::text = $2)
        AND ($3::integer IS NULL OR t.priority = $3)
        AND ($4::text IS NULL OR t.claimed_by_session_id = $4::text::uuid)
        AND ($5::bool IS NULL OR (t.claimed_by_session_id IS NOT NULL) = $5)
        AND ($6::bool IS NULL OR (t.closed_at IS NOT NULL) = $6)
        AND ($7::bool IS NULL OR COALESCE(t.is_escalated, FALSE) = $7)
        AND ($8::text[] IS NULL OR t.task_type = ANY($8))
        AND ($9::text IS NULL OR t.labels ? $9)
        AND ($10::text[] IS NULL OR t.labels ?| $10)
        AND ($11::text IS NULL OR strpos(t.title, $11) > 0)
        AND ($12::timestamptz IS NULL OR t.updated_at >= $12)
        AND ($13::text IS NULL OR ({state}) = $13)
        AND ($14::bool IS NULL OR $14 = EXISTS (
            SELECT 1 FROM inter_session_messages m JOIN sessions sender ON sender.id = m.from_session
            WHERE sender.project_id = t.project_id AND m.content LIKE '%EVENT=CANDIDATE%'
              AND substring(m.content FROM
                '(?:^|[[:space:]])EVENT=CANDIDATE[[:space:]]+TASK=#([0-9]+)(?:[[:space:]]|$)')
                = t.seq_num::text
        ))")
}

/// An edge `d` from task `t` to an open `blocker` that is not inside `t`'s own subtree.
macro_rules! active_edge {
    () => {
        "d.dep_type = 'blocks' AND blocker.closed_at IS NULL
      AND NOT EXISTS (
        WITH RECURSIVE ancestors(ancestor_id, path, depth) AS (
          SELECT blocker.parent_task_id, ARRAY[blocker.id, blocker.parent_task_id], 1
          WHERE blocker.parent_task_id IS NOT NULL
          UNION ALL
          SELECT p.parent_task_id, a.path || p.parent_task_id, a.depth + 1
          FROM tasks p JOIN ancestors a ON p.id = a.ancestor_id
          WHERE p.parent_task_id IS NOT NULL AND a.depth < 100
            AND NOT p.parent_task_id = ANY(a.path)
        )
        SELECT 1 FROM ancestors WHERE ancestor_id = t.id
      )"
    };
}

pub(crate) const BLOCKER: &str = concat!(
    "EXISTS (
    SELECT 1 FROM task_dependencies d JOIN tasks blocker ON d.depends_on = blocker.id
    WHERE d.task_id = t.id AND ",
    active_edge!(),
    "
)"
);

/// SQL expression for a task row aliased as `t`, including external blockers.
pub fn projected_state() -> String {
    format!(
        "CASE
        WHEN t.state_bucket IN ('ready', 'open', 'in_progress')
            AND (COALESCE(t.blocked_by_merge, FALSE) OR {BLOCKER}) THEN 'blocked'
        WHEN t.state_bucket = 'ready' THEN 'open'
        ELSE t.state_bucket
    END"
    )
}

fn page_order(
    sort: TaskSort,
    closed: Option<bool>,
    descending: bool,
) -> Option<(&'static str, &'static str)> {
    let direction = if descending { "DESC" } else { "ASC" };
    match sort {
        TaskSort::Default if closed == Some(true) => Some(("closed_at", "DESC")),
        TaskSort::Default | TaskSort::Hierarchy => None,
        TaskSort::UpdatedAt => Some(("updated_at", direction)),
        TaskSort::CreatedAt => Some(("created_at", direction)),
        TaskSort::ClosedAt => Some(("closed_at", direction)),
        TaskSort::Priority => Some(("priority", direction)),
    }
}

pub struct TaskPage {
    pub rows: Vec<(Value, Value)>,
    pub total: i64,
}

/// Count the filtered set and hydrate just the requested page in one read snapshot.
pub async fn list_tasks_snapshot(
    client: &mut Client,
    filters: &ListFilters<'_>,
    limit: usize,
    offset: usize,
) -> Result<TaskPage, Error> {
    let transaction = client
        .build_transaction()
        .isolation_level(IsolationLevel::RepeatableRead)
        .read_only(true)
        .start()
        .await?;
    let page = list_page(&transaction, filters, PageLimit::Count(limit), offset).await?;
    transaction.commit().await?;
    Ok(page)
}

pub(crate) enum PageLimit {
    Count(usize),
    OmitTail(usize),
}

pub(crate) async fn list_page(
    client: &impl GenericClient,
    filters: &ListFilters<'_>,
    limit: PageLimit,
    offset: usize,
) -> Result<TaskPage, Error> {
    let conditions = conditions();
    let types = filters.task_types.map(<[&str]>::to_vec);
    let labels = filters.labels.map(<[&str]>::to_vec);
    let params: &[&(dyn tokio_postgres::types::ToSql + Sync)] = &[
        &filters.project,
        &filters.parent,
        &filters.priority,
        &filters.owner,
        &filters.claimed,
        &filters.closed,
        &filters.escalated,
        &types,
        &filters.label,
        &labels,
        &filters.title_contains,
        &filters.updated_since,
        &filters.state,
        &filters.candidate,
    ];
    let total: i64 = client
        .query_one(
            &format!("SELECT count(*) FROM tasks t WHERE {conditions}"),
            params,
        )
        .await?
        .try_get(0)?;
    let limit = match limit {
        PageLimit::Count(count) => count,
        PageLimit::OmitTail(tail) => usize::try_from(total)
            .unwrap_or(usize::MAX)
            .saturating_sub(tail),
    };
    let ids = match page_order(filters.sort, filters.closed, filters.descending) {
        Some((field, direction)) => {
            let sql = format!(
                "SELECT t.id FROM tasks t WHERE {conditions}
                ORDER BY t.{field} {direction}, t.priority ASC, t.created_at DESC, t.id ASC
                LIMIT $15 OFFSET $16"
            );
            let limit = db_page_size(limit);
            let offset = db_page_size(offset);
            let mut params = params.to_vec();
            params.extend([
                &limit as &(dyn tokio_postgres::types::ToSql + Sync),
                &offset,
            ]);
            client
                .query(&sql, &params)
                .await?
                .iter()
                .map(|row| row.try_get(0))
                .collect::<Result<Vec<Uuid>, _>>()?
        }
        None => {
            let matching = format!(
                "SELECT t.id, t.parent_task_id, t.priority, t.created_at
                FROM tasks t WHERE {conditions}"
            );
            hierarchy_page(client, "", &matching, params, limit, offset).await?
        }
    };
    let rows = hydrate(client, &ids).await?;
    Ok(TaskPage { rows, total })
}

fn db_page_size(value: usize) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

pub(crate) async fn hydrate(
    client: &impl GenericClient,
    ids: &[Uuid],
) -> Result<Vec<(Value, Value)>, Error> {
    let sql = format!(
        "SELECT t.*, ({}) AS projected_state
        FROM unnest($1::uuid[]) WITH ORDINALITY AS page(id, ordinal)
        JOIN tasks t ON t.id = page.id ORDER BY page.ordinal",
        projected_state()
    );
    client
        .query(&sql, &[&ids])
        .await?
        .iter()
        .map(task_projections)
        .collect()
}

/// Each task's open blockers as `[ref, title]` pairs in blocker id order
/// (`storage/tasks/_blocking.py:29-67`). A blocker without a number is named by its full id.
pub(crate) async fn active_blockers(
    client: &Client,
    ids: &[String],
) -> Result<HashMap<String, Vec<Value>>, Error> {
    const SQL: &str = concat!(
        "SELECT DISTINCT t.id::text, blocker.id, blocker.seq_num, blocker.title
        FROM tasks t JOIN task_dependencies d ON d.task_id = t.id
        JOIN tasks blocker ON d.depends_on = blocker.id
        WHERE t.id = ANY($1::text[]::uuid[]) AND ",
        active_edge!(),
        " ORDER BY blocker.id"
    );
    let mut blockers: HashMap<String, Vec<Value>> = HashMap::new();
    for row in client.query(SQL, &[&ids]).await? {
        let id: Uuid = row.try_get(1)?;
        let reference = match row.try_get::<_, Option<i32>>(2)? {
            Some(number) if number != 0 => format!("#{number}"),
            _ => id.to_string(),
        };
        let blocker = json!([reference, row.try_get::<_, String>(3)?]);
        blockers.entry(row.try_get(0)?).or_default().push(blocker);
    }
    Ok(blockers)
}

/// The count of a project's tasks in each state (`storage/tasks/_aggregates.py:108-134`).
pub(crate) async fn count_by_state(client: &Client, project: &str) -> Result<Value, Error> {
    let sql = format!(
        "SELECT ({}) AS projected_state, count(*) FROM tasks t
        WHERE t.project_id = $1::text::uuid GROUP BY projected_state",
        projected_state()
    );
    let counts = client
        .query(&sql, &[&project])
        .await?
        .iter()
        .map(|row| Ok((row.try_get(0)?, json!(row.try_get::<_, i64>(1)?))))
        .collect::<Result<Map<String, Value>, Error>>()?;
    Ok(Value::Object(counts))
}

pub async fn list_task_ids(
    client: &Client,
    project: &str,
    parent: Option<&str>,
    limit: usize,
    offset: usize,
) -> Result<Vec<String>, Error> {
    let matching = "SELECT t.id, t.parent_task_id, t.priority, t.created_at FROM tasks t
        WHERE t.project_id = $1::text::uuid AND ($2::text IS NULL OR t.parent_task_id::text = $2)";
    let ids = hierarchy_page(client, "", matching, &[&project, &parent], limit, offset).await?;
    Ok(ids.into_iter().map(|id| id.to_string()).collect())
}

/// The filters of a ready or blocked listing. An empty text is no filter, as Python reads
/// it, and no project is every project.
#[derive(Default, Clone, Copy)]
pub struct QueueFilters<'a> {
    pub project: Option<&'a str>,
    pub parent: Option<&'a str>,
    pub priority: Option<i32>,
    pub task_type: Option<&'a str>,
}

/// One hydrated page of a ready or blocked listing with the count of every match, read in
/// one snapshot (`storage/tasks/_queries.py:429-527`, `_aggregates.py:200-238`). `limit`
/// slices as Python does: 0 is no limit, and a negative one drops that many from the end.
pub async fn queue_page(
    client: &mut Client,
    queue: TaskQueue,
    filters: &QueueFilters<'_>,
    limit: i64,
    offset: usize,
) -> Result<TaskPage, Error> {
    let transaction = client
        .build_transaction()
        .isolation_level(IsolationLevel::RepeatableRead)
        .read_only(true)
        .start()
        .await?;
    let page = queue_on_snapshot(&transaction, queue, filters, limit, offset).await?;
    transaction.commit().await?;
    Ok(page)
}

pub(crate) async fn queue_on_snapshot(
    client: &impl GenericClient,
    queue: TaskQueue,
    filters: &QueueFilters<'_>,
    limit: i64,
    offset: usize,
) -> Result<TaskPage, Error> {
    let ordered = queue_order(client, queue, filters).await?;
    let size = usize::try_from(limit.unsigned_abs()).unwrap_or(usize::MAX);
    let end = match limit {
        0 => ordered.len(),
        1.. => ordered.len().min(offset.saturating_add(size)),
        // A negative limit past `offset` is a negative slice end, counted from the last row.
        _ if size > offset => ordered.len().saturating_sub(size - offset),
        _ => offset - size,
    };
    let page = ordered.get(offset..end).unwrap_or_default();
    let rows = hydrate(client, page).await?;
    Ok(TaskPage {
        rows,
        total: i64::try_from(ordered.len()).unwrap_or(i64::MAX),
    })
}

pub async fn queue_task_ids(
    client: &Client,
    project: &str,
    queue: TaskQueue,
    limit: usize,
    offset: usize,
) -> Result<Vec<String>, Error> {
    let filters = QueueFilters {
        project: Some(project),
        ..QueueFilters::default()
    };
    let ids = queue_order(client, queue, &filters).await?;
    Ok(ids
        .iter()
        .skip(offset)
        .take(limit)
        .map(Uuid::to_string)
        .collect())
}

/// Every match of `filters` in a queue, in hierarchy order.
pub(crate) async fn queue_order(
    client: &impl GenericClient,
    queue: TaskQueue,
    filters: &QueueFilters<'_>,
) -> Result<Vec<Uuid>, Error> {
    let state = projected_state();
    let (prefix, source) = match queue {
        TaskQueue::Ready => (
            format!(
                "WITH RECURSIVE ready_tasks(id, path, depth) AS (
                SELECT t.id, ARRAY[t.id], 0 FROM tasks t
                WHERE t.parent_task_id IS NULL AND ({state}) IN ('open', 'in_progress')
                UNION ALL
                SELECT t.id, rt.path || t.id, rt.depth + 1 FROM tasks t
                JOIN ready_tasks rt ON t.parent_task_id = rt.id
                WHERE ({state}) IN ('open', 'in_progress')
                  AND rt.depth < 100 AND NOT t.id = ANY(rt.path)
                ),"
            ),
            "JOIN ready_tasks rt ON t.id = rt.id WHERE TRUE".to_owned(),
        ),
        TaskQueue::Blocked => (String::new(), format!("WHERE ({state}) = 'blocked'")),
    };
    let matching = format!(
        "SELECT t.id, t.parent_task_id, t.priority, t.created_at FROM tasks t {source}
         AND ($1::text IS NULL OR t.project_id = $1::text::uuid)
         AND ($2::text IS NULL OR t.parent_task_id = $2::text::uuid)
         AND ($3::integer IS NULL OR t.priority = $3)
         AND ($4::text IS NULL OR t.task_type = $4)"
    );
    let [project, parent, task_type] = [filters.project, filters.parent, filters.task_type]
        .map(|value| value.filter(|text| !text.is_empty()));
    hierarchy_page(
        client,
        &prefix,
        &matching,
        &[&project, &parent, &filters.priority, &task_type],
        usize::MAX,
        0,
    )
    .await
}

pub(crate) async fn hierarchy_page(
    client: &impl GenericClient,
    prefix: &str,
    matching: &str,
    params: &[&(dyn tokio_postgres::types::ToSql + Sync)],
    limit: usize,
    offset: usize,
) -> Result<Vec<Uuid>, Error> {
    let prefix = if prefix.is_empty() { "WITH" } else { prefix };
    let sql = format!(
        "{prefix} matching AS MATERIALIZED ({matching}),
        edges AS (
          SELECT d.task_id, array_agg(d.depends_on) AS blockers
          FROM task_dependencies d JOIN matching m ON m.id = d.task_id
          WHERE d.dep_type = 'blocks' GROUP BY d.task_id
        )
        SELECT m.id, m.parent_task_id, m.priority, m.created_at, e.blockers
        FROM matching m LEFT JOIN edges e ON m.id = e.task_id
        ORDER BY m.priority ASC, m.created_at ASC, m.id ASC"
    );
    let keys = client
        .query(&sql, params)
        .await?
        .iter()
        .map(ordering_key)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(hierarchy(&keys)
        .into_iter()
        .skip(offset)
        .take(limit)
        .collect())
}

fn ordering_key(row: &Row) -> Result<Key, Error> {
    Ok(Key {
        id: row.try_get(0)?,
        parent: row.try_get(1)?,
        priority: row.try_get::<_, Option<i32>>(2)?.unwrap_or(999),
        created_at: row.try_get(3)?,
        blockers: row.try_get::<_, Option<Vec<Uuid>>>(4)?.unwrap_or_default(),
    })
}
