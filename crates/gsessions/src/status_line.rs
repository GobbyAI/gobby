use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use serde_json::Value;
use uuid::Uuid;

use crate::mutate::StatusSink;

pub enum TranscriptFlush {
    Flushed,
    Unregistered,
    Unavailable,
}

pub type TranscriptFlusher = dyn Fn(Uuid) -> BoxFut<'static, TranscriptFlush> + Send + Sync;

/// Set or clear the line for the verified gateway caller.
pub async fn set_status_line(
    _pool: &Pool,
    _caller_session_id: Option<Uuid>,
    _target_ref: Option<&str>,
    _status_line: Option<&str>,
    _flush_transcript: Option<&TranscriptFlusher>,
    _sink: StatusSink,
) -> Result<Value, DomainError> {
    Err(DomainError::new(
        DomainErrorClass::Unavailable,
        "Session status line is unavailable",
    ))
}
