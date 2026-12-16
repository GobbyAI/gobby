//! Dormant Sessions owner reads over the serve pool, pending handoff to MEM-1 and PIPE-1/2.

use std::sync::Arc;

use crate::hook_activation_reconcile::{TerminalPickup, TerminalPickupBackfill};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::{Pool, RowError, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_core::session_variables::{SessionVariableError, load_defaults};
use gobby_sessions::git_views::{CheckoutRead, CheckoutSession, CommitWindow, detail_commit_count};
use gobby_sessions::model::SessionRow;
use gobby_sessions::owner::CommitCountRead;
use gobby_sessions::ports::{
    MemoryRead, PipelinesRead, ProjectScope, SessionVariablesRead, SkillsRead, VariableDefaultsRead,
};
use gobby_sessions::variables::stored_variables;
use serde_json::{Map, Value};
use uuid::Uuid;

fn project(scope: ProjectScope) -> Option<Uuid> {
    match scope {
        ProjectScope::Unconfined => None,
        ProjectScope::Confined(project) => Some(project),
    }
}

pub struct PoolMemoryRead(pub Arc<Pool>);

impl MemoryRead for PoolMemoryRead {
    fn memories_created(
        &self,
        session_id: Uuid,
        scope: ProjectScope,
    ) -> BoxFut<'_, Result<i64, DomainError>> {
        Box::pin(async move {
            gobby_memory::session_reads::memories_created(&self.0, session_id, project(scope)).await
        })
    }
}

pub struct PoolSkillsRead(pub Arc<Pool>);

impl SkillsRead for PoolSkillsRead {
    fn skills_used(
        &self,
        session_id: Uuid,
        scope: ProjectScope,
    ) -> BoxFut<'_, Result<i64, DomainError>> {
        Box::pin(async move {
            gobby_core::session_skills::skills_used(&self.0, session_id, project(scope)).await
        })
    }
}

pub struct PoolPipelinesRead(pub Arc<Pool>);

impl PipelinesRead for PoolPipelinesRead {
    fn active_execution_sessions<'a>(
        &'a self,
        session_ids: &'a [Uuid],
    ) -> BoxFut<'a, Result<Vec<Uuid>, DomainError>> {
        Box::pin(async move {
            if session_ids.is_empty() {
                return Ok(Vec::new());
            }
            self.0
                .transaction(None, async |tx| {
                    tx.query(
                        "SELECT DISTINCT session_id FROM pipeline_executions
                         WHERE status IN ('pending', 'running', 'waiting_approval')
                         AND session_id IS NOT NULL AND session_id = ANY($1)",
                        &[&session_ids],
                    )
                    .await?
                    .iter()
                    .map(|row| Ok(row.try_get(0)?))
                    .collect::<Result<_, RowError>>()
                    .map_err(TransactionError::from)
                })
                .await
                .map_err(DomainError::internal)
        })
    }
}

/// The definition defaults a session's variables start from.
pub struct PoolVariableDefaultsRead(pub Arc<Pool>);

impl VariableDefaultsRead for PoolVariableDefaultsRead {
    fn defaults<'a>(
        &'a self,
        session: &'a SessionRow,
    ) -> BoxFut<'a, Result<Map<String, Value>, DomainError>> {
        Box::pin(async move {
            self.0
                .transaction(None, async |tx| load_defaults(tx, session.id).await)
                .await
                .map_err(variables_error)
        })
    }
}

/// A variable read that could not answer. Python reads no variables on any error, and
/// the detail read fails only on `Internal`, so neither class here is `Internal`.
fn variables_error(error: SessionVariableError) -> DomainError {
    match error {
        SessionVariableError::Decode(_) => DomainError::new(
            DomainErrorClass::Validation,
            "a stored session variable payload is not JSON",
        ),
        _ => DomainError::new(
            DomainErrorClass::Unavailable,
            "session variables are unavailable",
        ),
    }
}

/// The variables stored for a session.
pub struct PoolSessionVariablesRead(pub Arc<Pool>);

impl SessionVariablesRead for PoolSessionVariablesRead {
    fn stored_variables(
        &self,
        session_id: Uuid,
    ) -> BoxFut<'_, Result<Map<String, Value>, DomainError>> {
        Box::pin(async move {
            self.0
                .transaction(None, async |tx| stored_variables(tx, session_id).await)
                .await
                .map_err(variables_error)
        })
    }
}

/// Commits in a session's primary checkout during its lifetime, counted on the machine
/// that serves the read.
pub struct CheckoutCommitCountRead {
    pub serving_machine: Uuid,
    pub checkouts: Arc<dyn CheckoutRead>,
}

impl CommitCountRead for CheckoutCommitCountRead {
    fn commit_count<'a>(
        &'a self,
        session: &'a SessionRow,
        scope: ProjectScope,
    ) -> BoxFut<'a, Result<i64, DomainError>> {
        Box::pin(async move {
            let checkout = CheckoutSession {
                id: session.id,
                project_id: session.project_id,
                machine_id: session.machine_id,
            };
            let window = CommitWindow::new(session.created_at, session.updated_at);
            let owner = &*self.checkouts;
            Ok(
                detail_commit_count(Some(checkout), self.serving_machine, scope, &window, owner)
                    .await,
            )
        })
    }
}

/// Fills a session's empty terminal-pickup columns from its recovered agent run.
pub struct PoolTerminalPickup(pub Arc<Pool>);

impl TerminalPickupBackfill for PoolTerminalPickup {
    fn backfill(
        &self,
        _machine_id: Uuid,
        _project_id: Uuid,
        _session_id: Uuid,
        _pickup: TerminalPickup,
    ) -> BoxFut<'_, Result<bool, DomainError>> {
        Box::pin(async { Ok(false) })
    }
}
