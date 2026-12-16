//! Owner capabilities for session read projections.

use std::fmt::Display;
use std::sync::Arc;

use axum::http::StatusCode;
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::route_family::BoxFut;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::model::SessionRow;
use crate::ports::{
    AgentsRead, MemoryRead, PipelinesRead, ProjectScope, SessionVariablesRead, SkillsRead,
    TaskRead, VariableDefaultsRead, WebChatRead,
};

pub struct ListOwners<'a> {
    pub agents: &'a dyn AgentsRead,
    pub tasks: &'a dyn TaskRead,
    pub pipelines: &'a dyn PipelinesRead,
    pub web_chat: &'a dyn WebChatRead,
}

pub trait CommitCountRead: Send + Sync {
    fn commit_count<'a>(
        &'a self,
        session: &'a SessionRow,
        scope: ProjectScope,
    ) -> BoxFut<'a, Result<i64, DomainError>>;
}

/// The configured context windows by model substring, read for each detail request so a
/// configuration change shows without a restart.
pub trait ContextOverridesRead: Send + Sync {
    /// The overrides in configured order: the first match wins, so a map that sorts its
    /// keys cannot hold them.
    fn context_window_overrides(&self) -> BoxFut<'_, Result<Vec<(String, i32)>, DomainError>>;
}

pub struct DetailOwners<'a> {
    pub tasks: &'a dyn TaskRead,
    pub memory: &'a dyn MemoryRead,
    pub skills: &'a dyn SkillsRead,
    pub variable_defaults: &'a dyn VariableDefaultsRead,
    pub variables: &'a dyn SessionVariablesRead,
    pub commits: &'a dyn CommitCountRead,
    pub overrides: &'a dyn ContextOverridesRead,
}

/// The shared internal failure, with Python's 500 detail as its message. The cause is
/// logged here and never answered.
pub(crate) fn internal(action: &'static str, error: impl Display) -> DomainError {
    tracing::error!(%error, "{action} failed");
    DomainError::new(DomainErrorClass::Internal, "Internal server error")
}

/// The machine that owns a remote session, reached from the hub (Decision 2, Debt B9).
/// Where Python refuses a session another machine owns, the native service sends the
/// request to that machine and answers with the owner's reply; it reads and writes
/// nothing of its own. An offline or unknown owner is `OwnerUnavailable`, answered
/// explicitly and never served from this machine's files. Dormant: the daemon binds no
/// channel until the node commands carry these requests, so every remote owner meets the
/// explicit owner-unavailable answer.
pub trait OwnerChannel: Send + Sync {
    /// `get_session_commits` on the owner: its tool result object.
    fn session_commits(&self, request: OwnerCommits)
    -> BoxFut<'_, Result<Value, OwnerUnavailable>>;

    /// `GET /api/sessions/{session_id}/messages` on the owner.
    fn session_messages(
        &self,
        request: OwnerMessages,
    ) -> BoxFut<'_, Result<OwnerReply, OwnerUnavailable>>;

    /// `POST /api/sessions/{session_id}/generate-summary` on the owner.
    fn generate_summary(
        &self,
        request: OwnerSummary,
    ) -> BoxFut<'_, Result<OwnerReply, OwnerUnavailable>>;
}

/// The family's owner channel, read from the family context's extensions.
#[derive(Clone)]
pub struct OwnerChannelPort(pub Arc<dyn OwnerChannel>);

/// A commits read for the owner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnerCommits {
    pub machine_id: Uuid,
    pub session_id: Uuid,
    pub max_commits: i64,
}

/// A rendered-messages read for the owner, with the caller's query string as sent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnerMessages {
    pub machine_id: Uuid,
    pub session_id: Uuid,
    /// The raw query, without its `?`; empty when there is none.
    pub query: String,
}

/// A summary generation for the owner, with the caller's body exactly as sent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnerSummary {
    pub machine_id: Uuid,
    pub session_id: Uuid,
    /// Empty for a request without a body.
    pub body: Vec<u8>,
    pub content_type: Option<String>,
}

/// The owner's HTTP answer, relayed as it came.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnerReply {
    pub status: u16,
    pub body: Value,
}

/// The owner cannot be reached: offline, unknown, or on a contract that lacks the request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OwnerUnavailable;

/// The explicit answer for an owner the hub cannot reach: an HTTP route's 503 `detail`, and
/// a tool's `error`.
pub fn owner_unavailable_message(session_id: Uuid, machine_id: Uuid) -> String {
    format!("Session {session_id} is owned by machine {machine_id}, which is unavailable")
}

/// A session another known machine owns: this machine knows its own identity and the row
/// names a different, real owner. Its request goes to the owner channel; every other
/// mismatch stays the local refusal.
pub(crate) fn remote_owned(row: &SessionRow, local: Option<Uuid>) -> bool {
    local.is_some_and(|local| !local.is_nil() && local != row.machine_id)
        && !row.machine_id.is_nil()
}

/// What an HTTP route answers for a remote owner: the owner's final status and body, else
/// a 503 naming the owner. No channel, an unreachable owner and a status that is no final
/// response (informational, or outside 200..=599) are all no answer from it.
pub(crate) fn http_answer(
    reply: Option<Result<OwnerReply, OwnerUnavailable>>,
    row: &SessionRow,
) -> (StatusCode, Value) {
    match reply.and_then(Result::ok) {
        Some(OwnerReply { status, body }) if (200..=599).contains(&status) => {
            match StatusCode::from_u16(status) {
                Ok(status) => (status, body),
                Err(_) => unavailable_detail(row),
            }
        }
        _ => unavailable_detail(row),
    }
}

fn unavailable_detail(row: &SessionRow) -> (StatusCode, Value) {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        json!({"detail": owner_unavailable_message(row.id, row.machine_id)}),
    )
}
