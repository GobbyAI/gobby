//! Storage boundary for the hook session manager.

use chrono::{DateTime, Utc};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::Pool;
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::model::SessionRow;
use crate::mutate::StatusSink;
use crate::ports::TerminalBinding;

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
    _pool: &'a Pool,
    _status: &'a StatusSink,
    _terminal: Option<&'a dyn TerminalBinding>,
}

type Row = Result<Option<SessionRow>, DomainError>;

impl<'a> HookRows<'a> {
    pub fn new(
        pool: &'a Pool,
        status: &'a StatusSink,
        terminal: Option<&'a dyn TerminalBinding>,
    ) -> Self {
        Self {
            _pool: pool,
            _status: status,
            _terminal: terminal,
        }
    }

    pub async fn get(&self, _session_id: Uuid) -> Row {
        Err(unavailable())
    }

    pub async fn list(&self, _filter: HookList<'_>) -> Result<Vec<SessionRow>, DomainError> {
        Err(unavailable())
    }

    pub async fn find_by_external_id(&self, _query: HookExternalSession<'_>) -> Row {
        Err(unavailable())
    }

    pub async fn find_by_external_id_any_project(
        &self,
        _external_id: &str,
        _source: &str,
        _session_type: Option<&str>,
    ) -> Row {
        Err(unavailable())
    }

    pub async fn get_session_id(
        &self,
        _query: HookExternalSession<'_>,
    ) -> Result<Option<Uuid>, DomainError> {
        Err(unavailable())
    }

    pub async fn lookup_session_id(
        &self,
        _query: HookExternalSession<'_>,
    ) -> Result<Option<Uuid>, DomainError> {
        Err(unavailable())
    }

    pub async fn recover_session(&self, _query: HookExternalSession<'_>) -> Row {
        Err(unavailable())
    }

    pub async fn register_session(
        &self,
        _input: HookRegistration<'_>,
    ) -> Result<Option<Uuid>, DomainError> {
        Err(unavailable())
    }

    pub async fn find_parent(
        &self,
        _machine_id: Uuid,
        _project_id: Uuid,
        _source: Option<&str>,
        _status: &str,
        _max_age_minutes: i64,
    ) -> Row {
        Err(unavailable())
    }

    pub async fn resolve_session_reference(
        &self,
        _reference: &str,
        _project_id: Option<Uuid>,
    ) -> Result<Uuid, DomainError> {
        Err(unavailable())
    }

    pub async fn update(&self, _session_id: Uuid, _patch: HookSessionPatch<'_>) -> Row {
        Err(unavailable())
    }

    pub async fn update_status(&self, _session_id: Uuid, _status: &str) -> Row {
        Err(unavailable())
    }

    pub async fn update_status_if_non_terminal(&self, _session_id: Uuid, _status: &str) -> Row {
        Err(unavailable())
    }

    /// Update the supplied summary fields. `None` leaves the corresponding field unchanged.
    pub async fn update_summary(
        &self,
        _session_id: Uuid,
        _summary_path: Option<&str>,
        _summary_markdown: Option<&str>,
    ) -> Row {
        Err(unavailable())
    }

    pub async fn update_session_status(
        &self,
        _session_id: Uuid,
        _status: &str,
        _activity_confirmed: bool,
    ) -> Result<bool, DomainError> {
        Err(unavailable())
    }

    pub async fn mark_session_expired(
        &self,
        _session_id: Uuid,
        _cause: ContestedExpiryCause,
    ) -> Result<bool, DomainError> {
        Err(unavailable())
    }

    pub async fn revive_expired_terminal_session(
        &self,
        _session_id: Uuid,
        _current: Option<&SessionRow>,
    ) -> Row {
        Err(unavailable())
    }

    pub async fn backfill_terminal_context(
        &self,
        _session_id: Uuid,
        _context: Option<&Map<String, Value>>,
        _current: Option<&SessionRow>,
    ) -> Row {
        Err(unavailable())
    }

    pub async fn settle_terminal_context(
        &self,
        _session_id: Uuid,
        _context: &Map<String, Value>,
        _marker_key: &str,
        _pending: &str,
    ) -> Row {
        Err(unavailable())
    }

    pub async fn clear_gobby_terminal_id(&self, _session_id: Uuid) -> Row {
        Err(unavailable())
    }

    pub async fn reset_transcript_processed(&self, _session_id: Uuid) -> Row {
        Err(unavailable())
    }

    pub async fn update_usage(
        &self,
        _session_id: Uuid,
        _usage: HookUsage<'_>,
    ) -> Result<bool, DomainError> {
        Err(unavailable())
    }

    pub async fn update_context_usage(
        &self,
        _session_id: Uuid,
        _usage: HookContextUsage<'_>,
    ) -> Result<bool, DomainError> {
        Err(unavailable())
    }

    pub async fn mark_had_edits(&self, _session_id: Uuid) -> Row {
        Err(unavailable())
    }
}

fn unavailable() -> DomainError {
    DomainError::new(
        DomainErrorClass::Unavailable,
        "Hook session rows are unavailable",
    )
}
