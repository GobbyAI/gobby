//! Dormant client for the supervised local speech engine.

use std::num::NonZeroUsize;
use std::time::Duration;

use gobby_core::child::{ChildSpec, OwnerLoss};
use gobby_voice_wire::FailureClass;
use thiserror::Error;

/// Caller-owned budgets and delivery capacity for the child.
#[derive(Clone, Copy)]
pub struct EngineLimits {
    /// Time allowed for launch and readiness.
    pub startup: Duration,
    /// Time allowed to send one request and deliver its reply.
    pub reply: Duration,
    /// Time allowed for a clean shutdown.
    pub shutdown: Duration,
    /// S13 force-stop and reap budget.
    pub reap: Duration,
    /// Maximum queued PCM chunks.
    pub queue_capacity: NonZeroUsize,
}

/// An admitted request ready to send over the pipe.
pub struct SpeakRequest {
    /// Correlation identifier.
    pub id: u64,
    /// Text to synthesize.
    pub text: String,
    /// Admitted reference WAV path.
    pub reference_wav: String,
    /// Admitted reference transcript.
    pub reference_text: String,
}

/// Local child or protocol failure with a fixed diagnostic.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum LocalEngineError {
    /// The child or its pipes are unavailable.
    #[error("local speech engine unavailable")]
    Unavailable,
    /// Launch or readiness exceeded its budget.
    #[error("local speech engine startup timed out")]
    StartupTimeout,
    /// The reply exceeded its budget.
    #[error("local speech engine reply timed out")]
    ReplyTimeout,
    /// The child violated the wire contract.
    #[error("invalid local speech engine protocol")]
    Protocol,
    /// The child reported a failure for the active reply.
    #[error("local speech engine synthesis failed")]
    Failed(FailureClass),
}

/// A supervised local child.
pub struct LocalEngine;

/// The active reply. Dropping it cancels the exchange.
pub struct LocalReply<'engine>(&'engine mut LocalEngine);

impl LocalEngine {
    /// Start a trusted child using S13 and await readiness.
    pub async fn start(
        _spec: ChildSpec<'_>,
        _owner_loss: OwnerLoss,
        _limits: EngineLimits,
    ) -> Result<Self, LocalEngineError> {
        Err(LocalEngineError::Unavailable)
    }

    /// The sample rate advertised at readiness.
    pub fn sample_rate(&self) -> u32 {
        0
    }

    /// Send one admitted request.
    pub async fn speak(
        &mut self,
        _request: SpeakRequest,
    ) -> Result<LocalReply<'_>, LocalEngineError> {
        Ok(LocalReply(self))
    }

    /// Shut down and join the child supervisor.
    pub async fn shutdown(self) -> Result<(), LocalEngineError> {
        Ok(())
    }
}

impl LocalReply<'_> {
    /// Read a PCM chunk, the reply failure, or the end of the stream.
    pub async fn next_chunk(&mut self) -> Option<Result<Vec<u8>, LocalEngineError>> {
        let _ = &mut self.0;
        None
    }
}

#[cfg(all(test, unix))]
#[path = "local_engine/tests.rs"]
mod tests;
