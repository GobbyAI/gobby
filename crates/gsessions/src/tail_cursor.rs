//! Dormant read-only transcript cursor and turn observation interfaces.

use std::path::Path;

use chrono::{DateTime, Utc};
use serde_json::Value;

use crate::transcript_mirror::Effect;
use crate::turn_interrupt::{TurnInterruptObserver, Unbound};

/// Why a cursor could not open or continue reading a transcript.
#[derive(Debug, thiserror::Error)]
pub enum CursorError {
    #[error("Transcript cursor not available")]
    Unavailable,
    #[error("session has no transcript path")]
    NoPath,
    #[error("transcript is unavailable: {0}")]
    Open(#[source] std::io::Error),
    #[error("transcript became unavailable: {0}")]
    Read(#[source] std::io::Error),
    #[error("transcript was replaced")]
    Replaced,
    #[error("transcript was truncated")]
    Truncated,
}

/// A fresh-record cursor pinned to one transcript identity.
pub struct TailCursor {
    _private: (),
}

impl TailCursor {
    pub fn at_eof(_path: Option<&Path>) -> Result<Self, CursorError> {
        Err(CursorError::Unavailable)
    }

    pub fn offset(&self) -> u64 {
        0
    }

    pub fn fresh_records(&mut self) -> Result<Vec<Value>, CursorError> {
        Err(CursorError::Unavailable)
    }

    pub fn tail_records(
        &self,
        _max_bytes: Option<usize>,
        _required_key: Option<&str>,
    ) -> Result<Vec<Value>, CursorError> {
        Err(CursorError::Unavailable)
    }

    pub fn latest_queued_prompt(&self) -> Result<Option<(String, DateTime<Utc>)>, CursorError> {
        Err(CursorError::Unavailable)
    }

    pub fn latest_local_command_at(&self) -> Result<Option<DateTime<Utc>>, CursorError> {
        Err(CursorError::Unavailable)
    }

    pub fn saw_fresh_compacted(&mut self, _source: &str) -> Result<bool, CursorError> {
        Err(CursorError::Unavailable)
    }
}

/// The provider state an observer tracks.
#[derive(Clone, Copy)]
pub enum TurnObservation {
    Interrupt,
    Settled,
}

/// A provider-aware, read-only turn probe.
pub struct TurnObserver {
    _private: (),
}

impl TurnObserver {
    pub fn open(
        _source: &str,
        _path: Option<&Path>,
        _observation: TurnObservation,
    ) -> Result<Option<Self>, CursorError> {
        Err(CursorError::Unavailable)
    }

    pub fn observe(&mut self) -> Option<bool> {
        None
    }

    /// The byte position of the Grok settled-turn probe, when present.
    pub fn offset(&self) -> Option<u64> {
        None
    }

    pub fn delivery_turn_recorded(&mut self) -> Option<bool> {
        None
    }
}

/// Reduces interruption evidence already present in a processor batch.
pub fn lifecycle_interrupt_from_lines(_source: Option<&str>, _lines: &[String]) -> bool {
    false
}

/// The direct transcript implementation of the existing interrupt port.
pub struct TranscriptTurnInterrupt;

impl TurnInterruptObserver for TranscriptTurnInterrupt {
    fn turn_interrupt_initiated<'a>(
        &'a self,
        source: Option<&'a str>,
        transcript_path: Option<&'a Path>,
    ) -> Effect<'a, bool> {
        Unbound.turn_interrupt_initiated(source, transcript_path)
    }
}
