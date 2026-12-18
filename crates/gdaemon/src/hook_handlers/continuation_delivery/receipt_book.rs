//! Attempt-local prompt watches and confirmation state.

use std::{collections::HashMap, sync::Mutex as SyncMutex};

use chrono::{DateTime, Utc};
use gobby_core::route_family::BoxFut;
use gobby_terminals::repository::Terminal;
use uuid::Uuid;

use super::super::compact_continuation::{ContinuationError, Effect, Target};

/// Watches the exact continuation prompt for one admitted target and pane.
/// Dropping the receipt retires its registration.
pub trait PromptReceipt: Send + Sync {
    /// Arm at the first Enter admitted for dispatch; later calls keep that boundary.
    fn arm(&self);

    /// Generation of the admitted matching hook, if one has arrived since arming.
    fn confirmed_generation(&self) -> Option<i64>;
}

/// Read side of the admitted BEFORE_AGENT receipt publisher.
pub trait PromptReceipts: Send + Sync {
    fn watch<'a>(
        &'a self,
        target: &'a Target,
        terminal: &'a Terminal,
        prompt: &'a str,
    ) -> BoxFut<'a, Effect<Box<dyn PromptReceipt + 'a>>>;
}

/// Temporary watches, scoped to the session and to the exact terminal binding.
#[derive(Default)]
pub struct PromptReceiptBook {
    watches: SyncMutex<HashMap<Uuid, WatchedPrompt>>,
}

struct WatchedPrompt {
    token: Uuid,
    pane: PaneBinding,
    state: ReceiptState,
}

struct PaneBinding {
    id: Uuid,
    host_epoch: String,
    locator_key: String,
    attempt_generation: i32,
}

impl PaneBinding {
    fn capture(terminal: &Terminal) -> Option<Self> {
        Some(Self {
            id: terminal.id,
            host_epoch: terminal.host_epoch.clone()?,
            locator_key: terminal.locator_key.clone()?,
            attempt_generation: terminal.attempt_generation,
        })
    }

    fn matches(&self, terminal: &Terminal) -> bool {
        self.id == terminal.id
            && terminal.host_epoch.as_deref() == Some(&self.host_epoch)
            && terminal.locator_key.as_deref() == Some(&self.locator_key)
            && self.attempt_generation == terminal.attempt_generation
    }
}

enum ReceiptState {
    Waiting {
        prompt: String,
        armed_at: Option<DateTime<Utc>>,
    },
    Confirmed(i64),
}

impl PromptReceiptBook {
    pub(super) fn watching(&self, session: Uuid) -> bool {
        self.watches
            .lock()
            .is_ok_and(|watches| watches.contains_key(&session))
    }

    pub(super) fn publish(
        &self,
        session: Uuid,
        terminal: &Terminal,
        prompt: &str,
        occurred_at: DateTime<Utc>,
        generation: i64,
    ) -> bool {
        let Ok(mut watches) = self.watches.lock() else {
            return false;
        };
        let Some(watch) = watches.get_mut(&session) else {
            return false;
        };
        let ReceiptState::Waiting {
            prompt: expected,
            armed_at: Some(armed_at),
        } = &watch.state
        else {
            return false;
        };
        if terminal.session_id != Some(session)
            || !watch.pane.matches(terminal)
            || expected != prompt
            || occurred_at <= *armed_at
            || generation <= 0
        {
            return false;
        }
        watch.state = ReceiptState::Confirmed(generation);
        true
    }
}

struct ReceiptWatch<'a> {
    book: &'a PromptReceiptBook,
    session: Uuid,
    token: Uuid,
}

impl ReceiptWatch<'_> {
    fn with_state<T>(&self, visit: impl FnOnce(&mut ReceiptState) -> T) -> Option<T> {
        let mut watches = self.book.watches.lock().ok()?;
        let watch = watches
            .get_mut(&self.session)
            .filter(|watch| watch.token == self.token)?;
        Some(visit(&mut watch.state))
    }
}

impl PromptReceipt for ReceiptWatch<'_> {
    fn arm(&self) {
        self.with_state(|state| {
            if let ReceiptState::Waiting { armed_at, .. } = state {
                armed_at.get_or_insert_with(Utc::now);
            }
        });
    }

    fn confirmed_generation(&self) -> Option<i64> {
        self.with_state(|state| match state {
            ReceiptState::Waiting { .. } => None,
            ReceiptState::Confirmed(generation) => Some(*generation),
        })?
    }
}

impl Drop for ReceiptWatch<'_> {
    fn drop(&mut self) {
        if let Ok(mut watches) = self.book.watches.lock()
            && watches
                .get(&self.session)
                .is_some_and(|watch| watch.token == self.token)
        {
            watches.remove(&self.session);
        }
    }
}

impl PromptReceipts for PromptReceiptBook {
    fn watch<'a>(
        &'a self,
        target: &'a Target,
        terminal: &'a Terminal,
        prompt: &'a str,
    ) -> BoxFut<'a, Effect<Box<dyn PromptReceipt + 'a>>> {
        Box::pin(async move {
            let pane = PaneBinding::capture(terminal)
                .ok_or(ContinuationError::Unavailable("continuation receipt pane"))?;
            let token = Uuid::new_v4();
            let session = target.session_id;
            self.watches
                .lock()
                .map_err(|_| ContinuationError::Unavailable("continuation receipt watches"))?
                .insert(
                    session,
                    WatchedPrompt {
                        token,
                        pane,
                        state: ReceiptState::Waiting {
                            prompt: prompt.to_owned(),
                            armed_at: None,
                        },
                    },
                );
            Ok(Box::new(ReceiptWatch {
                book: self,
                session,
                token,
            }) as Box<dyn PromptReceipt>)
        })
    }
}
