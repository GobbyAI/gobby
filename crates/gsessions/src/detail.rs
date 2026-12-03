//! Session detail projection.

use std::collections::BTreeMap;

use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::Pool;
use uuid::Uuid;

use crate::model::{HttpSession, McpSession, TaskRefs};
use crate::owner::DetailOwners;
use crate::ports::ProjectScope;
use crate::store::session_row;

#[derive(Default)]
pub struct ContextOverrides<'a> {
    pub server: Option<&'a BTreeMap<String, i32>>,
    pub services: Option<&'a BTreeMap<String, i32>>,
}

pub async fn session_detail(
    pool: &Pool,
    session_id: Uuid,
    _scope: ProjectScope,
    _overrides: ContextOverrides<'_>,
    _owners: &DetailOwners<'_>,
) -> Result<Option<HttpSession>, DomainError> {
    let row = pool
        .transaction(None, async |tx| session_row(tx, session_id).await)
        .await
        .map_err(DomainError::internal)?;
    Ok(row.map(|row| HttpSession {
        session: McpSession::from_row(&row, TaskRefs::default()),
        status_line: None,
        project_name: None,
        worktree_id: None,
        acp: None,
        is_resumable: None,
        resume_blocked_reason: None,
        activity: None,
    }))
}
