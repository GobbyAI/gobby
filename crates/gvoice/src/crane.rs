//! The adapter for an operator-run Crane speech server at `tts_crane_url`.
//!
//! Until the adapter lands it answers typed unavailable: it reads no file and opens no
//! connection.

use std::path::PathBuf;
use std::time::Duration;

use gobby_core::route_family::BoxFut;

use crate::engine::{EngineError, SpeechEngine, SpeechStream};

/// Python's connect timeout for the Crane client (src/gobby/voice/tts_crane.py:67).
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Python's read, write and pool timeout for the Crane client (src/gobby/voice/tts_crane.py:67).
const IO_TIMEOUT: Duration = Duration::from_secs(120);

/// Operator configuration for the Crane server. No request supplies any of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CraneSettings {
    /// The server's base URL.
    pub url: String,
    /// The reference WAV the server clones the voice from.
    pub reference_audio: PathBuf,
    /// The transcript of the reference WAV.
    pub reference_text: String,
    /// The connect timeout.
    pub connect_timeout: Duration,
    /// The read, write and pool timeout.
    pub io_timeout: Duration,
}

impl CraneSettings {
    /// Settings with Python's timeouts.
    pub fn new(
        url: impl Into<String>,
        reference_audio: impl Into<PathBuf>,
        reference_text: impl Into<String>,
    ) -> Self {
        Self {
            url: url.into(),
            reference_audio: reference_audio.into(),
            reference_text: reference_text.into(),
            connect_timeout: CONNECT_TIMEOUT,
            io_timeout: IO_TIMEOUT,
        }
    }
}

/// The Crane engine.
pub struct CraneEngine;

impl CraneEngine {
    /// An engine for `settings`.
    pub fn new(_settings: CraneSettings) -> Self {
        Self
    }
}

impl SpeechEngine for CraneEngine {
    fn ready(&self) -> BoxFut<'_, Result<(), EngineError>> {
        Box::pin(async { Err(EngineError::Unavailable) })
    }

    fn synthesize<'a>(&'a self, _text: &'a str) -> BoxFut<'a, Result<SpeechStream, EngineError>> {
        Box::pin(async { Err(EngineError::Unavailable) })
    }

    fn unload(&self) -> BoxFut<'_, ()> {
        Box::pin(async {})
    }
}
