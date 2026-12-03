//! Session list and stats projections.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::Pool;
use serde::Serialize;
use uuid::Uuid;

use crate::model::{HttpSession, McpSessionBrief};
use crate::owner::ListOwners;
use crate::ports::{ProjectScope, TaskRead};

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
    pub sessions: Vec<McpSessionBrief>,
    pub count: usize,
    pub total: i64,
    pub limit: u32,
    pub filters: McpListFilters,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<&'static str>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct SessionCursor {
    pub updated_at: DateTime<Utc>,
    pub id: Uuid,
}

#[derive(Debug, Default)]
pub struct HttpListFilters {
    pub project_id: Option<Uuid>,
    pub status: Option<String>,
    pub source: Option<String>,
    pub machine_id: Option<Uuid>,
    pub exclude_subagents: bool,
    pub include_resumability: bool,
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

pub async fn list_http_sessions(
    _pool: &Pool,
    _filters: &HttpListFilters,
    _limit: u32,
    _scope: ProjectScope,
    _serving_machine: Uuid,
    _owners: &ListOwners<'_>,
) -> Result<HttpListPage, DomainError> {
    Ok(HttpListPage::default())
}

pub async fn list_mcp_sessions(
    _pool: &Pool,
    filters: &McpListFilters,
    limit: u32,
    _tasks: &dyn TaskRead,
) -> Result<McpListPage, DomainError> {
    Ok(McpListPage {
        sessions: Vec::new(),
        count: 0,
        total: 0,
        limit,
        filters: filters.clone(),
        warning: None,
        hint: None,
    })
}

pub async fn session_stats(
    _pool: &Pool,
    project_id: Option<Uuid>,
) -> Result<SessionStats, DomainError> {
    Ok(SessionStats {
        project_id,
        ..SessionStats::default()
    })
}
