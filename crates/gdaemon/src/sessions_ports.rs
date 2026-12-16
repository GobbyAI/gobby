//! Dormant Sessions owner reads over the serve pool, pending handoff to MEM-1 and PIPE-1/2.

use std::sync::Arc;

use crate::hook_activation_reconcile::{TerminalPickup, TerminalPickupBackfill};
use gobby_core::config::decode_dynamic_segment;
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::{Pool, RowError, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_core::session_variables::{SessionVariableError, load_defaults};
use gobby_sessions::git_views::{CheckoutRead, CheckoutSession, CommitWindow, detail_commit_count};
use gobby_sessions::model::SessionRow;
use gobby_sessions::owner::{CommitCountRead, ContextOverridesRead};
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
    /// One statement takes the row lock and decides: the admitted machine and project, a
    /// status other than `expired` or `deleted`, and at least one empty column the pickup
    /// fills. Only empty columns (NULL or '') change, and `updated_at` moves only with them.
    fn backfill(
        &self,
        machine_id: Uuid,
        project_id: Uuid,
        session_id: Uuid,
        pickup: TerminalPickup,
    ) -> BoxFut<'_, Result<bool, DomainError>> {
        Box::pin(async move {
            let TerminalPickup {
                workflow_name,
                agent_run_id,
                original_prompt,
            } = pickup;
            self.0
                .transaction(None, async |tx| {
                    tx.execute(
                        "UPDATE sessions SET
                            workflow_name = CASE
                                WHEN COALESCE(workflow_name, '') = '' AND $4::text IS NOT NULL
                                THEN $4 ELSE workflow_name END,
                            agent_run_id = COALESCE(agent_run_id, $5),
                            original_prompt = CASE
                                WHEN COALESCE(original_prompt, '') = '' AND $6::text IS NOT NULL
                                THEN $6 ELSE original_prompt END,
                            updated_at = CURRENT_TIMESTAMP
                         WHERE id = $1 AND machine_id = $2 AND project_id = $3
                           AND COALESCE(status, '') NOT IN ('expired', 'deleted')
                           AND ((COALESCE(workflow_name, '') = '' AND $4::text IS NOT NULL)
                                OR agent_run_id IS NULL
                                OR (COALESCE(original_prompt, '') = '' AND $6::text IS NOT NULL))",
                        &[
                            &session_id,
                            &machine_id,
                            &project_id,
                            &workflow_name,
                            &agent_run_id,
                            &original_prompt,
                        ],
                    )
                    .await
                })
                .await
                .map(|changed| changed > 0)
                .map_err(DomainError::internal)
        })
    }
}

/// The stored `context_window_overrides.{model_match}` rows, read per request. A failed
/// read answers the last good one, as Python keeps its previous configuration live when
/// a refresh fails.
pub struct PoolContextOverridesRead {
    pool: Arc<Pool>,
    /// Held across the read and its publication, so an older snapshot can never replace
    /// a newer one.
    last_good: tokio::sync::Mutex<Option<Vec<(String, i32)>>>,
}

impl PoolContextOverridesRead {
    pub fn new(pool: Arc<Pool>) -> Self {
        Self {
            pool,
            last_good: tokio::sync::Mutex::new(None),
        }
    }
}

impl ContextOverridesRead for PoolContextOverridesRead {
    fn context_window_overrides(&self) -> BoxFut<'_, Result<Vec<(String, i32)>, DomainError>> {
        Box::pin(async move {
            let mut last_good = self.last_good.lock().await;
            match stored_overrides(&self.pool).await {
                Ok(overrides) => {
                    *last_good = Some(overrides.clone());
                    Ok(overrides)
                }
                Err(error) => last_good.clone().ok_or(error),
            }
        })
    }
}

const OVERRIDE_PREFIX: &str = "context_window_overrides.";

/// Every stored override in key order, Python's load order. One bad row fails the read,
/// as it fails Python's whole configuration refresh.
async fn stored_overrides(pool: &Pool) -> Result<Vec<(String, i32)>, DomainError> {
    let rows = pool
        .read_snapshot(async |tx| {
            tx.query(
                "SELECT key, value FROM config_store WHERE starts_with(key, $1) ORDER BY key",
                &[&OVERRIDE_PREFIX],
            )
            .await
        })
        .await
        .map_err(|_: TransactionError| {
            DomainError::new(
                DomainErrorClass::Unavailable,
                "context window overrides are unavailable",
            )
        })?;
    rows.iter()
        .map(|row| {
            let key: &str = row.try_get(0).ok()?;
            let value: &str = row.try_get(1).ok()?;
            override_entry(key, value)
        })
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| {
            DomainError::new(
                DomainErrorClass::Validation,
                "a stored context window override is not valid",
            )
        })
}

/// One `context_window_overrides.{model_match}` row: the decoded model and its window.
fn override_entry(key: &str, value: &str) -> Option<(String, i32)> {
    let segment = key.strip_prefix(OVERRIDE_PREFIX)?;
    if segment.contains('.') {
        return None;
    }
    let model = decode_dynamic_segment(segment).ok()?;
    let window = lax_int(&serde_json::from_str(value).ok()?)?;
    Some((model, i32::try_from(window).ok()?))
}

/// Pydantic's lax `int`: an integer, a float with no fraction, a bool, or integer text.
fn lax_int(value: &Value) -> Option<i64> {
    match value {
        Value::Bool(flag) => Some(i64::from(*flag)),
        Value::Number(number) => number.as_i64().or_else(|| {
            let float = number.as_f64()?;
            (float.fract() == 0.0 && float.abs() < 9.2e18).then_some(float as i64)
        }),
        Value::String(text) => lax_int_text(text.trim()),
        _ => None,
    }
}

/// A sign, ASCII digits with single underscores between them, and an optional fraction
/// of zeros only, as pydantic reads integer text.
fn lax_int_text(text: &str) -> Option<i64> {
    let whole = match text.split_once('.') {
        Some((whole, zeros)) if !zeros.is_empty() && zeros.bytes().all(|byte| byte == b'0') => {
            whole
        }
        Some(_) => return None,
        None => text,
    };
    let (negative, digits) = match whole.as_bytes().first()? {
        b'-' => (true, &whole[1..]),
        b'+' => (false, &whole[1..]),
        _ => (false, whole),
    };
    let grouped = !digits.is_empty()
        && digits
            .split('_')
            .all(|group| !group.is_empty() && group.bytes().all(|byte| byte.is_ascii_digit()));
    if !grouped {
        return None;
    }
    let magnitude: i64 = digits.replace('_', "").parse().ok()?;
    Some(if negative { -magnitude } else { magnitude })
}
