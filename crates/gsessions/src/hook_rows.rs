//! Storage boundary for the hook session manager.

mod activity;
mod compact_recovery;
mod launch_binding;
mod preparation_reads;
mod registration;
pub mod resume;
pub mod run_hook;
pub mod start_refresh;
mod terminal_backfill;
mod transcript;

pub use compact_recovery::CompactRecovery;
pub use launch_binding::{
    HookCacheRefresh, HookLaunchBinding, HookLaunchRotation, HookLaunchRowKind,
};
pub use preparation_reads::CompactSelection;
pub use start_refresh::{HookStartRefresh, StartRefreshKind};

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use gobby_core::project::PERSONAL_PROJECT_ID;
use gobby_core::session_variables::{SessionVariableMutation, mutate_in};
use serde_json::{Map, Value, json};
use tokio_postgres::types::ToSql;
use uuid::Uuid;

use crate::events::StatusEffects;
use crate::http::truthy;
use crate::model::{SessionRow, TERMINAL_OWNER_STATUSES, terminal_context};
use crate::mutate::{
    CONTESTED_TERMINAL_EXPIRY, StatusMutationError, StatusSink, dispatch_after_commit,
    status_transition, update_status, validate_transition,
};
use crate::ports::TerminalBinding;
use crate::refs::{SessionReference, resolve_session_ref};
use crate::register::{revive_terminal, revive_terminal_row};
use crate::store::{RowLock, SELECT_SESSIONS, SessionSelector, session_row, session_rows};
use crate::usage_ledger::{write_context_usage, write_session_usage};
use terminal_backfill::{terminal_backfill, terminal_fields};

const CACHE_TTL: Duration = Duration::from_secs(60 * 60);
const CACHE_LIMIT: usize = 4096;
const BACKFILL_TERMINAL_CONTEXT: &str =
    "UPDATE sessions SET terminal_context = COALESCE(terminal_context, '{}'::jsonb) || $2,
        updated_at = $3 WHERE id = $1";

#[derive(Clone, Eq, Hash, PartialEq)]
struct MappingKey {
    external_id: String,
    source: String,
    project_id: Uuid,
    session_type: String,
}

impl MappingKey {
    fn new(external_id: &str, source: &str, project_id: Uuid, session_type: &str) -> Self {
        Self {
            external_id: external_id.to_owned(),
            source: source.to_owned(),
            project_id,
            session_type: session_type.to_owned(),
        }
    }
}

#[derive(Default)]
pub struct HookList<'a> {
    pub project_id: Option<Uuid>,
    pub status: Option<&'a str>,
    pub statuses: Option<&'a [&'a str]>,
    pub source: Option<&'a str>,
    pub limit: Option<i64>,
    pub exclude_subagents: bool,
    pub machine_id: Option<Uuid>,
}

#[derive(Clone, Copy)]
pub struct HookExternalSession<'a> {
    pub external_id: &'a str,
    pub source: &'a str,
    pub project_id: Option<Uuid>,
    pub session_type: Option<&'a str>,
}

/// Durable session ownership required by an admitted hook mutation.
#[derive(Clone, Copy)]
pub struct HookMutationScope {
    pub machine_id: Uuid,
    pub project_id: Uuid,
}

impl HookMutationScope {
    pub(crate) fn matches(self, row: &SessionRow) -> bool {
        row.machine_id == self.machine_id && row.project_id == self.project_id
    }
}

#[derive(Clone, Copy)]
pub enum RegistrationParent {
    Infer,
    Explicit(Option<Uuid>),
}

pub struct HookRegistration<'a> {
    pub external_id: &'a str,
    pub source: &'a str,
    pub project_id: Option<Uuid>,
    pub machine_id: Option<Uuid>,
    pub parent: RegistrationParent,
    pub transcript_path: Option<&'a str>,
    pub git_branch: Option<&'a str>,
    pub project_path: Option<&'a str>,
    pub terminal_context: Option<&'a Map<String, Value>>,
    pub workflow_name: Option<&'a str>,
    pub agent_depth: i32,
    pub sandbox_enabled: Option<bool>,
}

#[derive(Default)]
pub struct HookSessionPatch<'a> {
    pub external_id: Option<&'a str>,
    pub transcript_path: Option<Option<&'a str>>,
    pub status: Option<&'a str>,
    pub model: Option<&'a str>,
    pub reasoning_effort: Option<Option<&'a str>>,
}

#[derive(Clone, Copy)]
pub enum ContestedExpiryCause {
    ContextReuse,
    ParentRegistration,
    TerminalDrain,
}

#[derive(Default)]
pub struct HookUsage<'a> {
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_creation_tokens: i64,
    pub cache_read_tokens: i64,
    pub context_window: Option<i32>,
    pub model: Option<&'a str>,
}

pub struct HookContextUsage<'a> {
    pub source: &'a str,
    pub confidence: &'a str,
    pub timestamp: DateTime<Utc>,
    pub model: Option<&'a str>,
    pub context_window: Option<i32>,
    pub context_used_tokens: Option<i32>,
    pub context_usage_ratio: Option<f64>,
    pub raw_prompt_footprint: Option<i32>,
    pub uncached_prompt_tokens: Option<i32>,
    pub cache_read_tokens: Option<i32>,
    pub cache_creation_tokens: Option<i32>,
    pub output_tokens: Option<i32>,
}

pub struct HookRows<'a> {
    pool: &'a Pool,
    status: &'a StatusSink,
    terminal: Option<&'a dyn TerminalBinding>,
    local_machine: Uuid,
    mappings: Mutex<HashMap<MappingKey, (Uuid, Instant)>>,
    run: run_hook::RunGuard,
}

type Row = Result<Option<SessionRow>, DomainError>;

enum RowEffect {
    Silent,
    Notify,
    NotifyOnWrite,
}

impl<'a> HookRows<'a> {
    /// `local_machine` is this daemon's own machine; every registration is held to it.
    pub fn new(
        pool: &'a Pool,
        status: &'a StatusSink,
        terminal: Option<&'a dyn TerminalBinding>,
        local_machine: Uuid,
    ) -> Self {
        Self {
            pool,
            status,
            terminal,
            local_machine,
            mappings: Mutex::default(),
            run: run_hook::RunGuard::default(),
        }
    }

    pub async fn get(&self, session_id: Uuid) -> Row {
        self.pool
            .transaction(None, async |tx| session_row(tx, session_id).await)
            .await
            .map_err(DomainError::internal)
    }

    pub async fn list(&self, filter: HookList<'_>) -> Result<Vec<SessionRow>, DomainError> {
        let status = filter.status.filter(|status| !status.is_empty());
        let statuses = filter.statuses.filter(|items| !items.is_empty());
        let source = filter.source.filter(|source| !source.is_empty());
        self.query_rows(
            "WHERE ($1::uuid IS NULL OR s.project_id = $1)
               AND ($2::text IS NULL OR s.status = $2)
               AND (($2 = 'deleted') OR (s.status <> 'deleted'
                    AND ($3::text[] IS NULL OR s.status = ANY($3))))
               AND ($4::text IS NULL OR s.source = $4)
               AND ($5::uuid IS NULL OR s.machine_id = $5)
               AND (NOT $6 OR (s.parent_session_id IS NULL AND s.agent_depth = 0))
             ORDER BY s.updated_at DESC, s.id DESC LIMIT $7",
            &[
                &filter.project_id,
                &status,
                &statuses,
                &source,
                &filter.machine_id,
                &filter.exclude_subagents,
                &filter.limit.unwrap_or(100),
            ],
        )
        .await
    }

    pub async fn find_by_external_id(&self, query: HookExternalSession<'_>) -> Row {
        let project = match query.project_id {
            Some(project) => project,
            None => Uuid::parse_str(PERSONAL_PROJECT_ID).map_err(DomainError::internal)?,
        };
        let mut rows = self
            .query_rows(
                "WHERE s.external_id = $1 AND s.source = $2 AND s.project_id = $3
               AND ($4::text IS NULL OR s.session_type = $4)
             ORDER BY s.created_at, s.id LIMIT 2",
                &[
                    &query.external_id,
                    &query.source,
                    &project,
                    &query.session_type,
                ],
            )
            .await?;
        if rows.len() > 1 {
            let repr = crate::variables::string_repr;
            return Err(DomainError::new(
                DomainErrorClass::Conflict,
                format!(
                    "Multiple sessions share canonical identity {}/{}/{}/{}",
                    repr(query.external_id),
                    repr(query.source),
                    repr(&project.to_string()),
                    query.session_type.map_or_else(|| "None".to_owned(), repr),
                ),
            ));
        }
        Ok(rows.pop())
    }

    /// The session matching the external identity across projects: the latest on `machine`, else the
    /// latest on any other. Callers still check the machine of the row they get.
    pub async fn find_by_external_id_any_project(
        &self,
        external_id: &str,
        source: &str,
        session_type: Option<&str>,
        machine: Uuid,
    ) -> Row {
        let mut rows = self.query_rows(
            "WHERE s.external_id = $1 AND s.source = $2 AND ($3::text IS NULL OR s.session_type = $3)
             ORDER BY (s.machine_id = $4) DESC, s.updated_at DESC LIMIT 1",
            &[&external_id, &source, &session_type, &machine],
        ).await?;
        Ok(rows.pop())
    }

    /// Most recently updated live session matching the external identity across projects.
    pub async fn find_active_by_external_id(
        &self,
        external_id: &str,
        source: &str,
        session_type: &str,
    ) -> Row {
        let mut rows = self
            .query_rows(
                "WHERE s.external_id = $1 AND s.source = $2 AND s.session_type = $3
                   AND s.status = ANY($4) ORDER BY s.updated_at DESC LIMIT 1",
                &[
                    &external_id,
                    &source,
                    &session_type,
                    &&TERMINAL_OWNER_STATUSES[..],
                ],
            )
            .await?;
        Ok(rows.pop())
    }

    pub async fn get_session_id(
        &self,
        query: HookExternalSession<'_>,
    ) -> Result<Option<Uuid>, DomainError> {
        Ok(self.cached_session_row(query).await?.map(|row| row.id))
    }

    pub async fn lookup_session_id(
        &self,
        query: HookExternalSession<'_>,
    ) -> Result<Option<Uuid>, DomainError> {
        let query = HookExternalSession {
            session_type: Some(query.session_type.unwrap_or("terminal")),
            ..query
        };
        let result = async {
            if let Some(id) = self.get_session_id(query).await? {
                return Ok(Some(id));
            }
            let row = self.find_by_external_id(query).await?.filter(cacheable);
            if let Some(row) = &row {
                self.cache_row(row, query.source);
            }
            Ok::<_, DomainError>(row.map(|row| row.id))
        }
        .await;
        match result {
            Ok(id) => Ok(id),
            Err(_) => {
                tracing::debug!("Failed to look up hook session ID");
                Ok(None)
            }
        }
    }

    pub async fn recover_session(&self, query: HookExternalSession<'_>) -> Row {
        match self.try_recover_session(query).await {
            Ok(row) => Ok(row),
            Err(_) => {
                tracing::debug!("Failed to recover hook session ID across sources");
                Ok(None)
            }
        }
    }

    /// Recover across sources and propagate storage failures to the caller.
    /// Callers must not log the raw `DomainError`.
    pub async fn try_recover_session(&self, query: HookExternalSession<'_>) -> Row {
        let mut candidates = self
            .query_rows(
                "WHERE s.external_id = $1 AND ($2::uuid IS NULL OR s.project_id = $2)
               AND ($3::text IS NULL OR s.session_type = $3)",
                &[&query.external_id, &query.project_id, &query.session_type],
            )
            .await?;
        if let Some(first) = candidates.first()
            && query.project_id.is_none()
            && candidates
                .iter()
                .any(|row| row.project_id != first.project_id)
        {
            tracing::warn!(
                source = query.source,
                "Ambiguous cross-project hook session recovery"
            );
            return Ok(None);
        }
        candidates.sort_by_key(|row| (recovery_score(row), row.created_at, row.id));
        let mut ranked = candidates.into_iter();
        let Some(row) = ranked.next() else {
            return Ok(None);
        };
        if ranked
            .next()
            .is_some_and(|next| recovery_score(&next) == recovery_score(&row))
        {
            tracing::warn!(
                source = query.source,
                "Ambiguous cross-source hook session recovery"
            );
            return Ok(None);
        }
        self.cache_row(&row, query.source);
        Ok(Some(row))
    }

    pub async fn find_parent(
        &self,
        machine_id: Uuid,
        project_id: Uuid,
        source: Option<&str>,
        status: &str,
        max_age_minutes: i64,
    ) -> Row {
        let source = source.filter(|source| !source.is_empty());
        let mut rows = self
            .query_rows(
                "WHERE s.machine_id = $1 AND s.project_id = $2 AND s.status = $3
               AND s.updated_at >= CURRENT_TIMESTAMP - ($4::bigint * INTERVAL '1 minute')
               AND ($5::text IS NULL OR s.source = $5)
             ORDER BY s.updated_at DESC LIMIT 1",
                &[&machine_id, &project_id, &status, &max_age_minutes, &source],
            )
            .await?;
        Ok(rows.pop())
    }

    pub async fn resolve_session_reference(
        &self,
        reference: &str,
        project_id: Option<Uuid>,
    ) -> Result<Uuid, DomainError> {
        let resolved = self
            .pool
            .transaction(None, async |tx| {
                resolve_session_ref(tx, reference, project_id).await
            })
            .await
            .map_err(DomainError::internal)?;
        let class = match &resolved {
            SessionReference::Ambiguous(_) => DomainErrorClass::Conflict,
            SessionReference::NotFound if !reference.is_empty() => DomainErrorClass::Missing,
            SessionReference::UnknownProject(_) => DomainErrorClass::Missing,
            _ => DomainErrorClass::Validation,
        };
        resolved
            .or_python_error(reference, project_id)
            .map_err(|message| DomainError::new(class, message))
    }

    pub async fn update(&self, session_id: Uuid, patch: HookSessionPatch<'_>) -> Row {
        if patch.external_id.is_none()
            && patch.transcript_path.is_none()
            && patch.status.is_none()
            && patch.model.is_none()
            && patch.reasoning_effort.is_none()
        {
            return self.get(session_id).await;
        }
        self.pool
            .transaction(None, async |tx| -> Result<_, StatusMutationError> {
                // A status can bring an ended session back, which takes this lock first.
                if patch.status.is_some() {
                    tx.acquire_lock(&SessionVariableMutation { session_id })
                        .await?;
                }
                let current = locked_row(tx, session_id).await?;
                if let Some(status) = patch.status {
                    validate_transition(
                        current.as_ref().and_then(|row| row.status.as_deref()),
                        status,
                    )?;
                }
                let Some(current) = current else {
                    return Ok(None);
                };
                let now = Utc::now();
                tx.execute(
                    "UPDATE sessions SET external_id = COALESCE($2, external_id),
                    transcript_path = CASE WHEN $3 THEN $4 ELSE transcript_path END,
                    status = COALESCE($5, status), model = COALESCE($6, model),
                    reasoning_effort = CASE WHEN $7 THEN $8 ELSE reasoning_effort END,
                    updated_at = $9 WHERE id = $1",
                    &[
                        &session_id,
                        &patch.external_id,
                        &patch.transcript_path.is_some(),
                        &patch.transcript_path.flatten(),
                        &patch.status,
                        &patch.model,
                        &patch.reasoning_effort.is_some(),
                        &patch.reasoning_effort.flatten(),
                        &now,
                    ],
                )
                .await?;
                Ok(self
                    .updated_status_row(tx, &current, patch.status, now)
                    .await?)
            })
            .await
            .map_err(|error| error.0)
    }

    pub async fn update_status(&self, session_id: Uuid, status: &str) -> Row {
        update_status(self.pool, session_id, status, self.status).await
    }

    pub async fn update_status_if_non_terminal(&self, session_id: Uuid, status: &str) -> Row {
        validate_transition(None, status)?;
        self.status_from_hook(session_id, status, false, None).await
    }

    /// Update the supplied summary fields. `None` leaves the corresponding field unchanged.
    pub async fn update_summary(
        &self,
        session_id: Uuid,
        summary_path: Option<&str>,
        summary_markdown: Option<&str>,
    ) -> Row {
        if let Some(markdown) = summary_markdown {
            self.change_row(
                session_id,
                "UPDATE sessions SET summary_path = COALESCE($2, summary_path),
                    summary_markdown = $3, summary_source_context_hash = NULL,
                    summary_generation_mode = 'agent_authored', summary_generated_at = $4,
                    transcript_processing_failure_count = 0,
                    transcript_processing_last_error_code = NULL,
                    transcript_processing_last_error = NULL,
                    transcript_processing_last_failed_at = NULL, updated_at = $4 WHERE id = $1",
                &[&session_id, &summary_path, &markdown, &Utc::now()],
                RowEffect::NotifyOnWrite,
            )
            .await
        } else if let Some(path) = summary_path {
            self.change_row(
                session_id,
                "UPDATE sessions SET summary_path = $2, updated_at = $3 WHERE id = $1",
                &[&session_id, &path, &Utc::now()],
                RowEffect::Notify,
            )
            .await
        } else {
            self.get(session_id).await
        }
    }

    pub async fn update_session_status(
        &self,
        session_id: Uuid,
        status: &str,
        activity_confirmed: bool,
    ) -> Result<bool, DomainError> {
        let result = async {
            let current = self.get(session_id).await?;
            if status == "awaiting_handoff"
                && let Some(current) = current.filter(|row| {
                    row.session_type == "terminal" && row.status.as_deref() == Some("expired")
                })
            {
                self.revive_expired_terminal_session(session_id, Some(&current))
                    .await?;
            }
            if activity_confirmed {
                if !TERMINAL_OWNER_STATUSES.contains(&status) {
                    let mut allowed = TERMINAL_OWNER_STATUSES;
                    allowed.sort_unstable();
                    return Err(DomainError::new(
                        DomainErrorClass::Validation,
                        format!(
                            "Confirmed activity status must be one of: {}",
                            allowed.join(", ")
                        ),
                    ));
                }
                self.status_from_hook(session_id, status, true, None).await
            } else {
                self.update_status(session_id, status).await
            }
        }
        .await;
        Ok(status_succeeded(session_id, status, result))
    }

    pub async fn mark_session_expired(
        &self,
        session_id: Uuid,
        cause: ContestedExpiryCause,
    ) -> Result<bool, DomainError> {
        let result = async {
            let row = self.update_status(session_id, "expired").await?;
            if row.as_ref().is_some_and(|row| row.session_type == "terminal") {
                let cause = match cause {
                    ContestedExpiryCause::ContextReuse => "context_reuse",
                    ContestedExpiryCause::ParentRegistration => "parent_registration",
                    ContestedExpiryCause::TerminalDrain => "terminal_drain",
                };
                let marker = json!({"cause": cause, "created_at": Utc::now().format("%Y-%m-%dT%H:%M:%S%.6f+00:00").to_string()});
                self.pool.transaction(None, async |tx| {
                    mutate_in(tx, session_id, &[CONTESTED_TERMINAL_EXPIRY], false, |variables| {
                        variables.insert(CONTESTED_TERMINAL_EXPIRY.to_owned(), marker);
                        ((), true)
                    }).await
                }).await.map_err(DomainError::internal)?;
            }
            Ok(row)
        }.await;
        Ok(status_succeeded(session_id, "expired", result))
    }

    /// Expires the parent a start registered under (flow.py:418-425), only when it is a row of
    /// the admitted machine and project; `Ok(false)` for any other.
    pub async fn expire_registered_parent(
        &self,
        parent: Uuid,
        scope: HookMutationScope,
    ) -> Result<bool, DomainError> {
        if !self
            .get(parent)
            .await?
            .is_some_and(|row| scope.matches(&row))
        {
            return Ok(false);
        }
        self.mark_session_expired(parent, ContestedExpiryCause::ParentRegistration)
            .await
    }

    /// Revive a terminal row only if its ownership still matches the admitted scope.
    pub async fn revive_expired_terminal_session_in_scope(
        &self,
        session_id: Uuid,
        scope: HookMutationScope,
    ) -> Row {
        Ok(self
            .revive_expired_terminal_session_reporting(session_id, Some(scope), false)
            .await?
            .map(|(row, _)| row))
    }

    /// Revive a terminal row and report whether this call brought it back. A hook of the row's
    /// own session revives within the activity horizon while no other live row records its CLI;
    /// the CLI the row records (`for_owner`) reclaims it past both.
    pub async fn revive_expired_terminal_session_reporting(
        &self,
        session_id: Uuid,
        scope: Option<HookMutationScope>,
        for_owner: bool,
    ) -> Result<Option<(SessionRow, bool)>, DomainError> {
        revive_terminal_row(
            self.pool,
            session_id,
            scope,
            !for_owner,
            self.terminal,
            self.status,
        )
        .await
        .map_err(DomainError::internal)
    }

    /// Merge hook context after locking the row and verifying its admitted scope.
    pub async fn backfill_terminal_context_in_scope(
        &self,
        session_id: Uuid,
        scope: HookMutationScope,
        context: Option<&Map<String, Value>>,
    ) -> Row {
        self.pool
            .transaction(None, async |tx| {
                let Some(current) = locked_row(tx, session_id)
                    .await?
                    .filter(|row| scope.matches(row))
                else {
                    return Ok(None);
                };
                let Some(patch) = terminal_backfill(context, &current) else {
                    return Ok(Some(current));
                };
                self.change_row_in(
                    tx,
                    session_id,
                    BACKFILL_TERMINAL_CONTEXT,
                    &[&session_id, &patch, &Utc::now()],
                    RowEffect::Notify,
                )
                .await
            })
            .await
            .map_err(DomainError::internal)
    }

    pub async fn revive_expired_terminal_session(
        &self,
        session_id: Uuid,
        current: Option<&SessionRow>,
    ) -> Row {
        let current = match current.filter(|row| row.id == session_id) {
            Some(current) => current.clone(),
            None => match self.get(session_id).await? {
                Some(current) => current,
                None => return Ok(None),
            },
        };
        revive_terminal(self.pool, current, true, self.terminal, self.status)
            .await
            .map(Some)
            .map_err(DomainError::internal)
    }

    pub async fn backfill_terminal_context(
        &self,
        session_id: Uuid,
        context: Option<&Map<String, Value>>,
        current: Option<&SessionRow>,
    ) -> Row {
        let current = match current.filter(|row| row.id == session_id) {
            Some(current) => current.clone(),
            None => match self.get(session_id).await? {
                Some(current) => current,
                None => return Ok(None),
            },
        };
        let Some(patch) = terminal_backfill(context, &current) else {
            return Ok(Some(current));
        };
        self.change_row(
            session_id,
            BACKFILL_TERMINAL_CONTEXT,
            &[&session_id, &patch, &Utc::now()],
            RowEffect::Notify,
        )
        .await
        .map(|row| row.or(Some(current)))
    }

    pub async fn settle_terminal_context(
        &self,
        session_id: Uuid,
        context: &Map<String, Value>,
        marker_key: &str,
        pending: &str,
    ) -> Row {
        self.change_row(
            session_id,
            "UPDATE sessions SET terminal_context = COALESCE(terminal_context, '{}'::jsonb) || $2,
                updated_at = $3 WHERE id = $1 AND terminal_context ->> $4::text = $5
                AND terminal_context ->> 'parent_pid' IS NULL",
            &[
                &session_id,
                &Value::Object(terminal_fields(context)),
                &Utc::now(),
                &marker_key,
                &pending,
            ],
            RowEffect::NotifyOnWrite,
        )
        .await
    }

    pub async fn clear_gobby_terminal_id(&self, session_id: Uuid) -> Row {
        self.change_row(session_id,
            "UPDATE sessions SET terminal_context = terminal_context - 'gobby_terminal_id', updated_at = $2
             WHERE id = $1 AND jsonb_exists(terminal_context, 'gobby_terminal_id')",
            &[&session_id, &Utc::now()], RowEffect::Notify,
        ).await
    }

    pub async fn reset_transcript_processed(&self, session_id: Uuid) -> Row {
        self.change_row(session_id,
            "UPDATE sessions SET transcript_processed = FALSE, transcript_processing_failure_count = 0,
                transcript_processing_last_error_code = NULL, transcript_processing_last_error = NULL,
                transcript_processing_last_failed_at = NULL, updated_at = $2 WHERE id = $1",
            &[&session_id, &Utc::now()], RowEffect::Silent,
        ).await
    }

    pub async fn update_usage(
        &self,
        session_id: Uuid,
        usage: HookUsage<'_>,
    ) -> Result<bool, DomainError> {
        let write = async |tx: &Transaction<'_>| write_session_usage(tx, session_id, &usage).await;
        Ok(written(
            session_id,
            self.pool.transaction(None, write).await,
        ))
    }

    pub async fn update_context_usage(
        &self,
        session_id: Uuid,
        usage: HookContextUsage<'_>,
    ) -> Result<bool, DomainError> {
        let write = async |tx: &Transaction<'_>| write_context_usage(tx, session_id, &usage).await;
        Ok(written(
            session_id,
            self.pool.transaction(None, write).await,
        ))
    }

    pub async fn mark_had_edits(&self, session_id: Uuid) -> Row {
        self.change_row(
            session_id,
            "UPDATE sessions SET had_edits = TRUE, updated_at = $2 WHERE id = $1",
            &[&session_id, &Utc::now()],
            RowEffect::Silent,
        )
        .await
    }

    async fn change_row(
        &self,
        session_id: Uuid,
        sql: &str,
        parameters: &[&(dyn ToSql + Sync)],
        effect: RowEffect,
    ) -> Row {
        self.pool
            .transaction(None, async |tx| {
                self.change_row_in(tx, session_id, sql, parameters, effect)
                    .await
            })
            .await
            .map_err(DomainError::internal)
    }

    async fn change_row_in(
        &self,
        tx: &Transaction<'_>,
        session_id: Uuid,
        sql: &str,
        parameters: &[&(dyn ToSql + Sync)],
        effect: RowEffect,
    ) -> Result<Option<SessionRow>, TransactionError> {
        let changed = tx.execute(sql, parameters).await?;
        if changed == 0 && matches!(effect, RowEffect::NotifyOnWrite) {
            return Ok(None);
        }
        let row = session_row(tx, session_id).await?;
        if let Some(row) = &row
            && !matches!(effect, RowEffect::Silent)
        {
            dispatch_after_commit(
                tx,
                self.status.clone(),
                StatusEffects {
                    session_id,
                    project_id: row.project_id,
                    event: "session_updated",
                    transition: None,
                },
            );
        }
        Ok(row)
    }

    async fn query_rows(
        &self,
        clause: &str,
        parameters: &[&(dyn ToSql + Sync)],
    ) -> Result<Vec<SessionRow>, DomainError> {
        let query = format!("{SELECT_SESSIONS} {clause}");
        let rows = self
            .pool
            .transaction(None, async |tx| tx.query_as(&query, parameters).await)
            .await;
        let mut rows: Vec<SessionRow> = rows.map_err(DomainError::internal)?;
        rows.retain(|row| self.run.shows(row));
        Ok(rows)
    }

    async fn updated_status_row(
        &self,
        tx: &Transaction<'_>,
        previous: &SessionRow,
        status: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<Option<SessionRow>, TransactionError> {
        let row = session_row(tx, previous.id).await?;
        if let Some(row) = &row {
            dispatch_after_commit(
                tx,
                self.status.clone(),
                StatusEffects {
                    session_id: row.id,
                    project_id: row.project_id,
                    event: if status == Some("expired") {
                        "session_expired"
                    } else {
                        "session_updated"
                    },
                    transition: status
                        .filter(|_| previous.status != row.status)
                        .map(|status| status_transition(row, status, now)),
                },
            );
        }
        Ok(row)
    }

    fn cached_id(&self, query: HookExternalSession<'_>, session_type: &str) -> Option<Uuid> {
        let now = Instant::now();
        let mut mappings = self
            .mappings
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        mappings.retain(|_, (_, seen)| now.duration_since(*seen) < CACHE_TTL);
        if let Some(project) = query.project_id {
            let key = MappingKey::new(query.external_id, query.source, project, session_type);
            let (id, seen) = mappings.get_mut(&key)?;
            *seen = now;
            return Some(*id);
        }
        let matches = |key: &MappingKey| {
            key.external_id == query.external_id
                && key.source == query.source
                && key.session_type == session_type
        };
        let mut ids = mappings
            .iter()
            .filter(|(key, _)| matches(key))
            .map(|(_, (id, _))| *id);
        let id = ids.next()?;
        if ids.any(|other| other != id) {
            return None;
        }
        for (_, (_, seen)) in mappings.iter_mut().filter(|(key, _)| matches(key)) {
            *seen = now;
        }
        Some(id)
    }

    fn cache_row(&self, row: &SessionRow, source: &str) {
        let key = MappingKey::new(&row.external_id, source, row.project_id, &row.session_type);
        self.cache_mapping(key, row.id, false);
    }

    fn cache_mapping(&self, key: MappingKey, id: Uuid, replace_aliases: bool) {
        let now = Instant::now();
        let mut mappings = self
            .mappings
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        mappings.retain(|existing, (cached, seen)| {
            now.duration_since(*seen) < CACHE_TTL
                && (!replace_aliases || *cached != id || *existing == key)
        });
        if mappings.len() >= CACHE_LIMIT
            && !mappings.contains_key(&key)
            && let Some(oldest) = mappings
                .iter()
                .min_by_key(|(_, (_, seen))| *seen)
                .map(|(key, _)| key.clone())
        {
            mappings.remove(&oldest);
        }
        mappings.insert(key, (id, now));
    }
}

/// Whether a usage write changed its row. A failed one is logged and does not stop the hook.
fn written(session_id: Uuid, write: Result<u64, TransactionError>) -> bool {
    write
        .inspect_err(|error| tracing::error!(%session_id, %error, "Failed to update session usage"))
        .is_ok_and(|changed| changed > 0)
}

fn cacheable(row: &SessionRow) -> bool {
    !matches!(row.status.as_deref(), Some("expired" | "deleted"))
}

async fn locked_row(
    tx: &Transaction<'_>,
    session_id: Uuid,
) -> Result<Option<SessionRow>, TransactionError> {
    Ok(session_rows(
        tx,
        SessionSelector::SessionIds(&[session_id]),
        RowLock::ForUpdate,
    )
    .await?
    .pop())
}

fn status_succeeded(session_id: Uuid, status: &str, result: Row) -> bool {
    match result {
        Ok(Some(_)) => true,
        Ok(None) => {
            tracing::warn!(%session_id, status, "Session not found for status update");
            false
        }
        Err(error) => {
            tracing::error!(%session_id, status, %error, "Failed to update session status");
            false
        }
    }
}

fn recovery_score(row: &SessionRow) -> (bool, bool, bool) {
    let context = terminal_context(row.terminal_context.as_ref());
    (
        row.transcript_path.as_deref().is_none_or(str::is_empty),
        !truthy(
            context
                .as_ref()
                .and_then(|value| value.get("gobby_terminal_id")),
        ),
        !truthy(row.terminal_context.as_ref()),
    )
}
