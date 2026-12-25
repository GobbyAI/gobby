//! In-process hook session coordination and owner boundaries.

use std::{
    collections::{HashMap, HashSet},
    future::Future,
    sync::{Arc, Mutex, MutexGuard, PoisonError, Weak},
    time::{Duration, SystemTime},
};

use gobby_core::{hook_ledger::EpochScope, route_family::BoxFut};
use gobby_workflows::event::{HookEvent, SessionSource};
use tokio::sync::Mutex as AsyncMutex;
use uuid::Uuid;

use crate::{pipeline::DispatchError, seams::HandlerError};

use super::lookup::{BindingRow, registration_disposition};

#[cfg(test)]
mod tests;

const LIVE_STATUSES: &[&str] = &[
    "active",
    "paused",
    "waiting",
    "idle",
    "interrupted",
    "awaiting_input",
    "awaiting_approval",
    "awaiting_handoff",
];
const REREGISTER_LIMIT: usize = 1000;
const MAX_TRANSCRIPT_RECHECKS: u8 = 8;
const MISSING_TRANSCRIPT: &str = "missing_transcript";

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
    registered_sessions: Mutex<HashSet<String>>,
    messages: Mutex<HashMap<String, (String, SystemTime)>>,
    lookup_locks: Mutex<LookupLocks>,
    transcript_rechecks: Mutex<HashMap<Uuid, u8>>,
}

type LookupLocks = HashMap<(String, SessionSource), Weak<AsyncMutex<()>>>;

fn lock_state<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl SessionCoordinator {
    pub fn initialize<'a>(
        &'a self,
        owner: Option<&'a dyn TranscriptRegistration>,
        hub_machine: &'a str,
    ) -> BoxFut<'a, usize> {
        Box::pin(async move {
            let Some(owner) = owner else {
                return 0;
            };
            let Ok(rows) = owner.list_live(LIVE_STATUSES, REREGISTER_LIMIT).await else {
                tracing::warn!("Failed to re-register live sessions");
                return 0;
            };

            let mut registered = 0;
            for row in rows {
                if hub_machine.is_empty() || row.machine_id.as_deref() != Some(hub_machine) {
                    continue;
                }
                let Some(path) = row
                    .path
                    .as_deref()
                    .filter(|path| !path.is_empty() && *path != MISSING_TRANSCRIPT)
                else {
                    continue;
                };
                let source = row
                    .source
                    .as_deref()
                    .filter(|source| !source.is_empty())
                    .unwrap_or(SessionSource::Claude.as_str());
                if owner
                    .register_transcript(&row.id, path, source)
                    .await
                    .is_err()
                {
                    tracing::warn!("Failed to re-register session");
                    continue;
                }
                registered += 1;
            }
            if registered > 0 {
                tracing::info!(
                    count = registered,
                    "Re-registered live sessions with message processor"
                );
            }
            registered
        })
    }

    pub fn register_session(&self, session_id: &str) {
        lock_state(&self.registered_sessions).insert(session_id.into());
    }

    pub fn unregister_session(&self, session_id: &str) {
        lock_state(&self.registered_sessions).remove(session_id);
    }

    pub fn is_registered(&self, session_id: &str) -> bool {
        lock_state(&self.registered_sessions).contains(session_id)
    }

    pub fn clear_registrations(&self) {
        lock_state(&self.registered_sessions).clear();
    }

    pub fn cache_agent_message(&self, session_id: &str, message: String, at: SystemTime) {
        lock_state(&self.messages).insert(session_id.into(), (message, at));
    }

    pub fn cached_message(
        &self,
        session_id: &str,
        now: SystemTime,
        max_age: Option<Duration>,
    ) -> Option<String> {
        let messages = lock_state(&self.messages);
        let (message, at) = messages.get(session_id)?;
        if max_age.is_some_and(|max_age| now.duration_since(*at).is_ok_and(|age| age > max_age)) {
            return None;
        }
        Some(message.clone())
    }

    pub fn clear_cached_message(&self, session_id: &str) {
        lock_state(&self.messages).remove(session_id);
    }

    /// Reserve one discovery attempt for an admitted session with no usable transcript.
    pub fn reserve_transcript_recheck(&self, session: Uuid) -> bool {
        let mut rechecks = lock_state(&self.transcript_rechecks);
        let attempts = rechecks.entry(session).or_default();
        if *attempts >= MAX_TRANSCRIPT_RECHECKS {
            return false;
        }
        *attempts += 1;
        true
    }

    /// Drop the budget when the transcript is associated or its session lifecycle changes.
    pub fn clear_transcript_rechecks(&self, session: Uuid) {
        lock_state(&self.transcript_rechecks).remove(&session);
    }

    /// Recheck the mapping inside the keyed lookup lock before doing uncached work.
    pub async fn lookup_after_miss<T>(
        &self,
        external_id: &str,
        source: SessionSource,
        recheck: impl Future<Output = Result<Option<T>, DispatchError>> + Send,
        uncached: impl Future<Output = Result<Option<T>, DispatchError>> + Send,
    ) -> Result<Option<T>, DispatchError> {
        let key = (external_id.to_owned(), source);
        let lock = {
            let mut locks = lock_state(&self.lookup_locks);
            if let Some(live) = locks.get(&key).and_then(Weak::upgrade) {
                live
            } else {
                locks.retain(|_, lock| lock.strong_count() > 0);
                let live = Arc::new(AsyncMutex::new(()));
                locks.insert(key, Arc::downgrade(&live));
                live
            }
        };
        let _guard = lock.lock().await;
        if let Some(cached) = recheck.await? {
            return Ok(Some(cached));
        }
        uncached.await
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

    /// The birth of the seat the daemon proved for this hook's `parent_pid`, if it proved one.
    /// The process is recorded only while it still has this birth.
    fn proven_parent_birth(&self) -> Option<f64> {
        None
    }
}

/// Register on the admitted machine and consume a startup mark after durable success.
pub fn register_startup<'a>(
    owner: &'a dyn StartupRegistration,
    event: &'a HookEvent,
    scope: EpochScope,
    hub_machine: &'a str,
) -> BoxFut<'a, Result<Option<BindingRow>, DispatchError>> {
    Box::pin(async move {
        if event.session_id.is_empty() || hub_machine.is_empty() {
            return Ok(None);
        }
        registration_disposition(&event.session_id, scope, hub_machine, None).map_err(|error| {
            DispatchError::Handler(HandlerError::Ingress {
                reason: error.to_string(),
            })
        })?;
        let key = StartupKey {
            machine_id: hub_machine,
            source: event.source,
            external_id: &event.session_id,
        };
        let mark = owner.read_mark(key).await?;
        let mut registration = event.clone();
        let birth = owner.proven_parent_birth();
        super::terminal_context::enrich_seated_context(&mut registration, scope, birth).await;
        let row = owner.register(key, &registration, mark).await?;
        if row.id.is_empty() || row.machine_id.as_deref() != Some(hub_machine) {
            return Ok(None);
        }
        if mark.is_some() && owner.delete_mark(key).await.is_err() {
            tracing::warn!("Could not consume the startup mark");
        }
        Ok(Some(row))
    })
}
