//! What the transcript processor asks of its owner and reports to it.

use std::path::PathBuf;
use std::time::Duration;

use chrono::{DateTime, Utc};
use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::transcript_mirror::TranscriptMirror;
use crate::transcript_processing::ModelWindows;

/// Session row fields required before opening a transcript.
pub struct ProcessorSession {
    pub machine_id: Uuid,
    pub source: String,
    pub transcript_path: Option<PathBuf>,
}

/// What a processing pass reports to its owner.
#[derive(Debug, PartialEq, Eq)]
pub enum ProcessorEvent {
    Revive(Uuid),
    Touch(Uuid),
    EndInterruptedTurn {
        session_id: Uuid,
        source: String,
        cursor: u64,
    },
    /// A `token_event` or `session_usage_updated` frame whose rows are committed.
    Usage(Value),
    /// A committed write changed the session's reasoning effort or model.
    SessionUpdated(Uuid),
    /// A committed write changed the session's last assistant text or cleared its status
    /// line.
    ActivityLineChanged(Uuid),
    /// One rendered message for the attached session's speech feed, after its mirror.
    /// `complete` is false for the open group. A failed feed never stops the
    /// `SessionMessage` that follows it.
    Speech {
        session_id: Uuid,
        message: Value,
        complete: bool,
    },
    /// The `session_message` broadcast of one rendered message, after its `Speech`.
    SessionMessage {
        session_id: Uuid,
        message: Value,
        complete: bool,
    },
}

/// Where a pass stores the stats and usage it reads.
pub struct LiveLedger<'a> {
    pub pool: &'a Pool,
    pub windows: &'a dyn ModelWindows,
}

/// One fresh transcript record that may carry a provider's quota reading.
#[derive(Debug, PartialEq, Eq)]
pub struct QuotaSignal {
    pub record: Map<String, Value>,
    pub observed_at: DateTime<Utc>,
    /// The record's byte offset in the transcript.
    pub cursor: u64,
}

/// The owner's lookups, effects and clocks for the dormant processor.
pub trait ProcessorHost: Send + Sync {
    /// Without a ledger a pass stores no stats or usage.
    fn ledger(&self) -> Option<LiveLedger<'_>>;
    fn wall_clock(&self) -> DateTime<Utc>;
    /// Whether the record holds a reading of this provider's quota.
    fn reads_quota(&self, provider: &str, signal: &QuotaSignal) -> bool;
    /// The session's current turn generation.
    fn turn_generation(&self, id: Uuid) -> BoxFut<'_, Result<i64, DomainError>>;
    /// Takes the quota readings of one pass, in transcript order. The owner keeps the
    /// newest one per component. `source_key` is `session:generation`.
    fn observe_quota<'a>(
        &'a self,
        provider: &'a str,
        source_key: String,
        signals: Vec<QuotaSignal>,
    ) -> BoxFut<'a, Result<(), DomainError>>;
    fn local_machine(&self) -> Uuid;
    /// The folders a transcript may be read from.
    fn transcript_roots(&self) -> Vec<PathBuf>;
    fn session(&self, id: Uuid) -> BoxFut<'_, Result<Option<ProcessorSession>, DomainError>>;
    fn observe(&self, event: ProcessorEvent) -> BoxFut<'_, Result<(), DomainError>>;
    /// The transcript mirror's owner. None is Python's processor without a communications
    /// manager: no mirror, retry, floor or delivery lookup, while speech and broadcast run.
    fn transcript_mirror(&self) -> Option<&dyn TranscriptMirror> {
        None
    }
    fn now(&self) -> Duration;
    fn sleep(&self, delay: Duration) -> BoxFut<'_, ()>;
}
