//! In-process hook session coordination and owner boundaries.

use std::{
    future::Future,
    time::{Duration, SystemTime},
};

use gobby_core::{hook_ledger::EpochScope, route_family::BoxFut};
use gobby_workflows::event::{HookEvent, SessionSource};

use crate::pipeline::DispatchError;

use super::lookup::BindingRow;

#[cfg(test)]
mod tests;

/// The live row projection needed to restart transcript processing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveTranscript {
    pub id: String,
    pub machine_id: Option<String>,
    pub path: Option<String>,
    pub source: Option<String>,
}

/// Persistence and transcript-processor operations used during initialization.
pub trait TranscriptRegistration: Send + Sync {
    fn list_live<'a>(
        &'a self,
        statuses: &'a [&'a str],
        limit: usize,
    ) -> BoxFut<'a, Result<Vec<LiveTranscript>, DispatchError>>;

    fn register_transcript<'a>(
        &'a self,
        session_id: &'a str,
        path: &'a str,
        source: &'a str,
    ) -> BoxFut<'a, Result<(), DispatchError>>;
}

/// State belonging to one hook manager's lifetime.
#[derive(Default)]
pub struct SessionCoordinator {
    _private: (),
}

impl SessionCoordinator {
    pub fn initialize<'a>(
        &'a self,
        _owner: Option<&'a dyn TranscriptRegistration>,
        _hub_machine: &'a str,
    ) -> BoxFut<'a, usize> {
        Box::pin(async { 0 })
    }

    pub fn register_session(&self, _session_id: &str) {}

    pub fn unregister_session(&self, _session_id: &str) {}

    pub fn is_registered(&self, _session_id: &str) -> bool {
        false
    }

    pub fn clear_registrations(&self) {}

    pub fn cache_agent_message(&self, _session_id: &str, _message: String, _at: SystemTime) {}

    pub fn cached_message(
        &self,
        _session_id: &str,
        _now: SystemTime,
        _max_age: Option<Duration>,
    ) -> Option<String> {
        None
    }

    pub fn clear_cached_message(&self, _session_id: &str) {}

    /// Recheck the mapping inside the keyed lookup lock before doing uncached work.
    pub async fn lookup_after_miss<T>(
        &self,
        _external_id: &str,
        _source: SessionSource,
        _recheck: impl Future<Output = Result<Option<T>, DispatchError>> + Send,
        _uncached: impl Future<Output = Result<Option<T>, DispatchError>> + Send,
    ) -> Result<Option<T>, DispatchError> {
        Ok(None)
    }
}

/// The admitted identity of the startup mark left by a prior delivery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StartupKey<'a> {
    pub machine_id: &'a str,
    pub source: SessionSource,
    pub external_id: &'a str,
}

/// Owner projection of a startup mark. Some marks lack a process pin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StartupMark {
    pub cli_pid: Option<u32>,
}

/// The session owner supplies durable registration and startup-mark operations.
pub trait StartupRegistration: Send + Sync {
    fn read_mark<'a>(
        &'a self,
        key: StartupKey<'a>,
    ) -> BoxFut<'a, Result<Option<StartupMark>, DispatchError>>;

    /// Success means the row has already committed durably.
    fn register<'a>(
        &'a self,
        key: StartupKey<'a>,
        event: &'a HookEvent,
        mark: Option<StartupMark>,
    ) -> BoxFut<'a, Result<BindingRow, DispatchError>>;

    fn delete_mark<'a>(&'a self, key: StartupKey<'a>) -> BoxFut<'a, Result<(), DispatchError>>;
}

/// Register on the admitted machine and consume a startup mark after durable success.
pub fn register_startup<'a>(
    _owner: &'a dyn StartupRegistration,
    _event: &'a HookEvent,
    _scope: EpochScope,
    _hub_machine: &'a str,
) -> BoxFut<'a, Result<Option<BindingRow>, DispatchError>> {
    Box::pin(async { Ok(None) })
}
