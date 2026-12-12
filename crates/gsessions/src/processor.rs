//! Dormant transcript processor interface for the lifecycle and hook owners.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::route_family::BoxFut;
use serde::Serialize;
use uuid::Uuid;

/// A completed flush attempt, including ordinary processor refusals.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct SessionFlushResult {
    pub flushed: bool,
    pub error: Option<String>,
}

/// Session row fields required before opening a transcript.
pub struct ProcessorSession {
    pub machine_id: Uuid,
    pub source: String,
    pub transcript_path: Option<PathBuf>,
}

/// A session's registration and durable tail progress.
#[derive(Debug, PartialEq, Eq)]
pub struct ProcessorState {
    pub transcript_path: PathBuf,
    pub source: String,
    pub mirror_start_offset: u64,
    pub byte_offset: Option<u64>,
    pub message_index: Option<u64>,
    pub current_group: Option<String>,
    pub restored_render: bool,
    pub pending_turn_completion: bool,
}

/// Lifecycle observations emitted by a processing pass.
#[derive(Debug, PartialEq, Eq)]
pub enum ProcessorEvent {
    Revive(Uuid),
    Touch(Uuid),
    EndInterruptedTurn {
        session_id: Uuid,
        source: String,
        cursor: u64,
    },
}

/// Owner lookup, lifecycle effects and monotonic time for the dormant processor.
pub trait ProcessorHost: Send + Sync {
    fn local_machine(&self) -> Uuid;
    fn session(&self, id: Uuid) -> BoxFut<'_, Result<Option<ProcessorSession>, DomainError>>;
    fn observe(&self, event: ProcessorEvent) -> BoxFut<'_, Result<(), DomainError>>;
    fn now(&self) -> Duration;
    fn sleep(&self, delay: Duration) -> BoxFut<'_, ()>;
}

/// A dormant processor instance.
pub struct Processor {
    _host: Arc<dyn ProcessorHost>,
    _cache_dir: PathBuf,
}

impl Processor {
    pub fn new(host: Arc<dyn ProcessorHost>, cache_dir: PathBuf) -> Self {
        Self {
            _host: host,
            _cache_dir: cache_dir,
        }
    }

    pub async fn start(&self) {}

    pub async fn stop(&self) {}

    pub fn is_running(&self) -> bool {
        false
    }

    pub fn state(&self, _session_id: Uuid) -> Option<ProcessorState> {
        None
    }

    pub async fn register(
        &self,
        _session_id: Uuid,
        _transcript_path: &Path,
        _source: &str,
    ) -> Result<(), DomainError> {
        unavailable()
    }

    pub fn unregister(&self, _session_id: Uuid) {}

    pub async fn process(&self, _session_id: Uuid, _at_eof: bool) -> Result<bool, DomainError> {
        unavailable()
    }

    pub async fn flush(&self, _session_id: Uuid) -> Result<SessionFlushResult, DomainError> {
        unavailable()
    }

    pub async fn complete_turn(
        &self,
        _session_id: Uuid,
        _expected_final_text: Option<&str>,
    ) -> Result<SessionFlushResult, DomainError> {
        unavailable()
    }

    pub async fn reconcile_codex_transcript(
        &self,
        _session_id: Uuid,
    ) -> Result<SessionFlushResult, DomainError> {
        unavailable()
    }
}

fn unavailable<T>() -> Result<T, DomainError> {
    Err(DomainError::new(
        DomainErrorClass::Unavailable,
        "Transcript processor not available",
    ))
}
