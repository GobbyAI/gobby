//! Session list and stats projections.

use std::collections::{BTreeMap, HashSet};

use chrono::{DateTime, Utc};
use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::{Pool, RowError, Transaction, TransactionError};
use serde::{Serialize, Serializer};
use serde_json::{Map, Value};
use tokio_postgres::types::ToSql;
use uuid::Uuid;

use crate::lineage::nearest_live_parents;
use crate::model::{HttpSession, McpSession, McpSessionBrief, SessionRow, TaskRefs, isoformat};
use crate::owner::{ListOwners, internal};
use crate::ports::{ProjectScope, TaskRead};
use crate::store::SELECT_SESSIONS;

/// The warning Python attaches to an active, one-row list: a likely attempt to find
/// the caller's own session.
const SELF_LOOKUP_WARNING: &str = "list_sessions(status='active', limit=1) will NOT reliably get YOUR session_id! Multiple sessions can be active simultaneously. Use get_current_session(external_id='<your-external-id>', source='claude') instead.";
const SELF_LOOKUP_HINT: &str =
    "Your external_id is in your transcript path: /path/to/<external_id>.jsonl";

/// Python's `_SUPPORTED_SESSION_SOURCES`, the sources statistics name.
const STAT_SOURCES: [&str; 6] = ["claude", "grok", "codex", "droid", "agy", "unknown"];

#[derive(Debug, Default, Clone, Serialize)]
pub struct McpListFilters {
    pub project_id: Option<Uuid>,
    pub status: Option<String>,
    pub source: Option<String>,
    pub machine_id: Option<Uuid>,
    pub agent_type: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct McpListPage {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<&'static str>,
    pub sessions: Vec<McpSessionBrief>,
    pub count: usize,
    pub total: i64,
    pub limit: u32,
    pub filters: McpListFilters,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SessionCursor {
    #[serde(serialize_with = "serialize_isoformat")]
    pub updated_at: DateTime<Utc>,
    pub id: Uuid,
}

impl SessionCursor {
    fn of(row: &SessionRow) -> Self {
        Self {
            updated_at: row.updated_at,
            id: row.id,
        }
    }
}

fn serialize_isoformat<S: Serializer>(
    time: &DateTime<Utc>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&isoformat(time))
}

#[derive(Debug, Default)]
pub struct HttpListFilters {
    pub project_id: Option<Uuid>,
    pub status: Option<String>,
    pub source: Option<String>,
    pub machine_id: Option<Uuid>,
    pub exclude_subagents: bool,
    pub include_resumability: bool,
    /// Set from admission, never from the list query.
    pub include_stored_parent: bool,
    pub current_session_id: Option<Uuid>,
    pub cursor: Option<SessionCursor>,
    pub sources: Vec<String>,
    pub statuses: Vec<String>,
    pub modes: Vec<String>,
    pub models: Vec<String>,
    pub session_seq_min: Option<i32>,
    pub session_seq_max: Option<i32>,
    pub task_ref_min: Option<i32>,
    pub task_ref_max: Option<i32>,
    pub task_ref_roles: Vec<String>,
    pub created_after: Option<DateTime<Utc>>,
    pub created_before: Option<DateTime<Utc>>,
}

#[derive(Debug, Default, Serialize)]
pub struct HttpListPage {
    pub sessions: Vec<HttpSession>,
    pub count: usize,
    pub next_cursor: Option<SessionCursor>,
}

#[derive(Debug, Default, Serialize)]
pub struct SessionStats {
    pub total: i64,
    pub by_status: BTreeMap<String, i64>,
    pub by_source: BTreeMap<String, i64>,
    pub project_id: Option<Uuid>,
}

/// SQL predicates over `sessions s` with the values they bind.
#[derive(Default)]
struct Predicates<'a> {
    clauses: Vec<String>,
    params: Vec<&'a (dyn ToSql + Sync)>,
}

impl<'a> Predicates<'a> {
    fn bind(&mut self, value: &'a (dyn ToSql + Sync)) -> String {
        self.params.push(value);
        format!("${}", self.params.len())
    }

    /// `<column and operator> $n`.
    fn compare(&mut self, left: &str, value: &'a (dyn ToSql + Sync)) {
        let param = self.bind(value);
        self.clauses.push(format!("{left} {param}"));
    }

    fn one_of(&mut self, column: &str, values: &'a Vec<String>) {
        if !values.is_empty() {
            let param = self.bind(values);
            self.clauses.push(format!("{column} = ANY({param})"));
        }
    }

    /// The filters every list shares. Deleted sessions appear only when `status`
    /// asks for exactly them, and an empty string is no filter.
    fn shared(
        project: &'a Option<Uuid>,
        status: &'a Option<String>,
        source: &'a Option<String>,
        machine: &'a Option<Uuid>,
    ) -> Self {
        let mut wanted = Self::default();
        if status.as_deref() == Some("deleted") {
            wanted.clauses.push("s.status = 'deleted'".into());
        } else {
            wanted.clauses.push("s.status != 'deleted'".into());
            if let Some(status) = status.as_ref().filter(|status| !status.is_empty()) {
                wanted.compare("s.status =", status);
            }
        }
        if let Some(project) = project {
            wanted.compare("s.project_id =", project);
        }
        if let Some(source) = source.as_ref().filter(|source| !source.is_empty()) {
            wanted.compare("s.source =", source);
        }
        if let Some(machine) = machine {
            wanted.compare("s.machine_id =", machine);
        }
        wanted
    }

    fn mcp(filters: &'a McpListFilters) -> Self {
        let mut wanted = Self::shared(
            &filters.project_id,
            &filters.status,
            &filters.source,
            &filters.machine_id,
        );
        if let Some(kind) = filters.agent_type.as_ref().filter(|kind| !kind.is_empty()) {
            let param = wanted.bind(kind);
            wanted.clauses.push(format!(
                "s.id IN (SELECT session_id FROM session_variables
                          WHERE variables ->> '_agent_type' = {param})"
            ));
        }
        wanted
    }

    /// `confined` holds the sessions, and the tasks their refs match, to one project.
    fn http(filters: &'a HttpListFilters, confined: Option<&'a Uuid>) -> Self {
        let mut wanted = Self::shared(
            &filters.project_id,
            &filters.status,
            &filters.source,
            &filters.machine_id,
        );
        if let Some(project) = confined {
            wanted.compare("s.project_id =", project);
        }
        if filters.status.as_deref() != Some("deleted") {
            wanted.one_of("s.status", &filters.statuses);
        }
        wanted.one_of("s.source", &filters.sources);
        wanted.one_of("s.model", &filters.models);
        let mode = |name| filters.modes.iter().any(|mode| mode == name);
        match (mode("interactive"), mode("auto")) {
            (true, false) => wanted.clauses.push("s.agent_depth = 0".into()),
            (false, true) => wanted.clauses.push("s.agent_depth >= 1".into()),
            _ => {}
        }
        if let Some(min) = &filters.session_seq_min {
            wanted.compare("s.seq_num >=", min);
        }
        if let Some(max) = &filters.session_seq_max {
            wanted.compare("s.seq_num <=", max);
        }
        wanted.task_refs(filters, confined);
        if let Some(after) = &filters.created_after {
            wanted.compare("s.created_at >=", after);
        }
        if let Some(before) = &filters.created_before {
            wanted.compare("s.created_at <", before);
        }
        if filters.exclude_subagents {
            wanted
                .clauses
                .push("s.parent_session_id IS NULL AND s.agent_depth = 0".into());
        }
        wanted
    }

    /// Sessions linked to a task numbered within the bounds, through the named roles,
    /// or as its claimant when none is named. Unknown roles are skipped, and unknown
    /// roles alone are no filter.
    fn task_refs(&mut self, filters: &'a HttpListFilters, confined: Option<&'a Uuid>) {
        let columns: Vec<_> = if filters.task_ref_roles.is_empty() {
            vec!["claimed_by_session_id"]
        } else {
            let column = |role: &String| match role.as_str() {
                "claimed" => Some("claimed_by_session_id"),
                "created" => Some("created_in_session_id"),
                "closed" => Some("closed_in_session_id"),
                _ => None,
            };
            filters.task_ref_roles.iter().filter_map(column).collect()
        };
        let unbounded = filters.task_ref_min.is_none() && filters.task_ref_max.is_none();
        if unbounded || columns.is_empty() {
            return;
        }
        let mut bounds = Vec::new();
        if let Some(min) = &filters.task_ref_min {
            bounds.push(format!("t.seq_num >= {}", self.bind(min)));
        }
        if let Some(max) = &filters.task_ref_max {
            bounds.push(format!("t.seq_num <= {}", self.bind(max)));
        }
        if let Some(project) = confined {
            bounds.push(format!("t.project_id = {}", self.bind(project)));
        }
        let bounds = bounds.join(" AND ");
        let links: Vec<_> = columns
            .iter()
            .map(|column| {
                format!("EXISTS (SELECT 1 FROM tasks t WHERE t.{column} = s.id AND {bounds})")
            })
            .collect();
        self.clauses.push(format!("({})", links.join(" OR ")));
    }

    /// One page after `cursor`, most recently updated first.
    async fn page(
        mut self,
        tx: &Transaction<'_>,
        cursor: Option<&'a SessionCursor>,
        limit: &'a i64,
    ) -> Result<Vec<SessionRow>, TransactionError> {
        if let Some(cursor) = cursor {
            let updated_at = self.bind(&cursor.updated_at);
            let id = self.bind(&cursor.id);
            self.clauses
                .push(format!("(s.updated_at, s.id) < ({updated_at}, {id})"));
        }
        let limit = self.bind(limit);
        let statement = format!(
            "{SELECT_SESSIONS} WHERE {} ORDER BY s.updated_at DESC, s.id DESC LIMIT {limit}",
            self.clauses.join(" AND ")
        );
        tx.query_as(&statement, &self.params).await
    }

    async fn count(self, tx: &Transaction<'_>) -> Result<i64, TransactionError> {
        let statement = format!(
            "SELECT COUNT(*) FROM sessions s WHERE {}",
            self.clauses.join(" AND ")
        );
        let row = tx.query_one(&statement, &self.params).await?;
        Ok(row.try_get(0).map_err(RowError::from)?)
    }
}

/// The HTTP list. With resumability, pages are scanned until one eligible session
/// beyond `limit` proves there is a next page, or until the rows run out. The cursor
/// names the last session returned.
pub async fn list_http_sessions(
    pool: &Pool,
    filters: &HttpListFilters,
    limit: u32,
    scope: ProjectScope,
    serving_machine: Uuid,
    owners: &ListOwners<'_>,
) -> Result<HttpListPage, DomainError> {
    let confined = match scope {
        ProjectScope::Unconfined => None,
        ProjectScope::Confined(project) => Some(project),
    };
    let wanted = limit as usize;
    let batch = i64::from(limit) * if filters.include_resumability { 3 } else { 1 };
    let mut cursor = filters.cursor.clone();
    let mut kept = Vec::new();
    let more = loop {
        let rows = pool
            .transaction(None, async |tx| {
                Predicates::http(filters, confined.as_ref())
                    .page(tx, cursor.as_ref(), &batch)
                    .await
            })
            .await
            .map_err(|error: TransactionError| internal("session list read", error))?;
        let full = rows.len() as i64 == batch;
        let last = rows.last().map(SessionCursor::of);
        kept.extend(candidates(filters, rows, owners).await?);
        if !filters.include_resumability {
            break full;
        }
        if kept.len() > wanted {
            break true;
        }
        if !full || last.is_none() {
            break false;
        }
        cursor = last;
    };
    kept.truncate(wanted);
    let next_cursor = kept
        .last()
        .filter(|_| more)
        .map(|(row, _)| SessionCursor::of(row));
    let sessions = enrich(pool, filters, kept, scope, serving_machine, owners).await?;
    Ok(HttpListPage {
        count: sessions.len(),
        sessions,
        next_cursor,
    })
}

/// A listed row with its ACP block.
type Candidate = (SessionRow, Option<Map<String, Value>>);

/// The rows to answer. With resumability this drops the caller's own session and
/// every session an agent run, a pipeline or a web chat holds. An owner that cannot
/// answer fails the list.
async fn candidates(
    filters: &HttpListFilters,
    rows: Vec<SessionRow>,
    owners: &ListOwners<'_>,
) -> Result<Vec<Candidate>, DomainError> {
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let mut busy = HashSet::new();
    if filters.include_resumability {
        let ids: Vec<_> = rows.iter().map(|row| row.id).collect();
        busy.extend(filters.current_session_id);
        let runs = owners.agents.active_run_sessions(&ids).await;
        busy.extend(runs.map_err(|error| internal("active agent run read", error))?);
        let pipelines = owners.pipelines.active_execution_sessions(&ids).await;
        busy.extend(pipelines.map_err(|error| internal("active pipeline read", error))?);
    }
    let mut chats = owners
        .web_chat
        .resume_candidates(&rows)
        .await
        .map_err(|error| internal("web chat read", error))?;
    Ok(rows
        .into_iter()
        .filter_map(|row| {
            let chat = chats.remove(&row.id);
            let held = chat.as_ref().is_some_and(|chat| {
                chat.active || (row.session_type == "web_chat" && !chat.resumable)
            });
            if filters.include_resumability && (held || busy.contains(&row.id)) {
                return None;
            }
            Some((row, chat.and_then(|chat| chat.acp)))
        })
        .collect())
}

/// Project the page with its nearest live parents, task refs and worktrees.
async fn enrich(
    pool: &Pool,
    filters: &HttpListFilters,
    rows: Vec<Candidate>,
    scope: ProjectScope,
    serving_machine: Uuid,
    owners: &ListOwners<'_>,
) -> Result<Vec<HttpSession>, DomainError> {
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let stored: Vec<_> = rows
        .iter()
        .filter_map(|(row, _)| row.parent_session_id)
        .collect();
    let include_stored_parent = filters.include_stored_parent && scope == ProjectScope::Unconfined;
    let parents = pool
        .transaction(None, async |tx| {
            nearest_live_parents(tx, stored, scope).await
        })
        .await
        .map_err(|error: TransactionError| internal("session lineage read", error))?;
    let ids: Vec<_> = rows.iter().map(|(row, _)| row.id).collect();
    let mut refs = owners
        .tasks
        .task_refs_by_session(&ids, scope)
        .await
        .map_err(|error| internal("session task refs read", error))?;
    // Only this machine's sessions can hold a worktree it can name.
    let local: Vec<_> = rows
        .iter()
        .filter(|(row, _)| row.machine_id == serving_machine)
        .map(|(row, _)| row.id)
        .collect();
    let worktrees = if local.is_empty() {
        BTreeMap::new()
    } else {
        owners
            .agents
            .session_worktrees(&local, scope)
            .await
            .map_err(|error| internal("session worktree read", error))?
    };
    Ok(rows
        .into_iter()
        .map(|(row, acp)| {
            let worktree = worktrees.get(&row.id).filter(|worktree| {
                row.machine_id == serving_machine
                    && worktree.machine_id == serving_machine
                    && worktree.project_id == row.project_id
            });
            let task_refs = refs.remove(&row.id).unwrap_or_else(TaskRefs::none);
            let mut session = McpSession::from_row(&row, task_refs);
            session.parent_session_id = row
                .parent_session_id
                .and_then(|parent| parents.get(&parent).copied().flatten());
            HttpSession {
                session,
                stored_parent_session_id: include_stored_parent.then_some(row.parent_session_id),
                status_line: None,
                project_name: Some(row.project_name),
                worktree_id: Some(worktree.map(|worktree| worktree.id)),
                acp,
                is_resumable: filters.include_resumability.then_some(true),
                resume_blocked_reason: filters.include_resumability.then_some(None),
                activity: None,
            }
        })
        .collect())
}

/// The MCP list: a brief page with the count of every matching session.
pub async fn list_mcp_sessions(
    pool: &Pool,
    filters: &McpListFilters,
    limit: u32,
    tasks: &dyn TaskRead,
) -> Result<McpListPage, DomainError> {
    let page_size = i64::from(limit);
    let (rows, total) = pool
        .transaction(None, async |tx| {
            let rows = Predicates::mcp(filters).page(tx, None, &page_size).await?;
            Ok((rows, Predicates::mcp(filters).count(tx).await?))
        })
        .await
        .map_err(|error: TransactionError| internal("session list read", error))?;
    let ids: Vec<_> = rows.iter().map(|row| row.id).collect();
    let mut refs = tasks
        .task_refs_by_session(&ids, ProjectScope::Unconfined)
        .await
        .map_err(|error| internal("session task refs read", error))?;
    let sessions: Vec<_> = rows
        .iter()
        .map(|row| {
            let task_refs = refs.remove(&row.id).unwrap_or_else(TaskRefs::none);
            McpSessionBrief::from_row(row, task_refs)
        })
        .collect();
    let self_lookup = limit == 1 && filters.status.as_deref() == Some("active");
    Ok(McpListPage {
        warning: self_lookup.then_some(SELF_LOOKUP_WARNING),
        hint: self_lookup.then_some(SELF_LOOKUP_HINT),
        count: sessions.len(),
        sessions,
        total,
        limit,
        filters: filters.clone(),
    })
}

/// Counts of the sessions that are not deleted, by status and by supported source.
pub async fn session_stats(
    pool: &Pool,
    project_id: Option<Uuid>,
) -> Result<SessionStats, DomainError> {
    let rows = pool
        .transaction(None, async |tx| {
            tx.query(
                "SELECT status, source, COUNT(*) FROM sessions
                 WHERE status != 'deleted' AND ($1::uuid IS NULL OR project_id = $1)
                 GROUP BY status, source",
                &[&project_id],
            )
            .await?
            .iter()
            .map(|row| Ok((row.try_get(0)?, row.try_get(1)?, row.try_get(2)?)))
            .collect::<Result<Vec<(String, String, i64)>, RowError>>()
            .map_err(TransactionError::from)
        })
        .await
        .map_err(|error| internal("session statistics read", error))?;
    let mut stats = SessionStats {
        project_id,
        ..SessionStats::default()
    };
    for (status, source, count) in rows {
        stats.total += count;
        *stats.by_status.entry(status).or_default() += count;
        if STAT_SOURCES.contains(&source.as_str()) {
            *stats.by_source.entry(source).or_default() += count;
        }
    }
    Ok(stats)
}
