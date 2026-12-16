//! Process-local activity observed by the hook writer and idle watchdog.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use chrono::{DateTime, Utc};

#[cfg(test)]
pub(crate) fn next_pulse_order() -> u64 {
    0
}

/// A shared handle indexed by canonical platform session ID.
#[derive(Clone, Default)]
pub struct ActivityPulse {
    entries: Arc<Mutex<HashMap<String, DateTime<Utc>>>>,
}

impl ActivityPulse {
    pub fn record(&self, session_id: &str, when: DateTime<Utc>) {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let last = entries.entry(session_id.to_owned()).or_insert(when);
        *last = (*last).max(when);
    }

    pub fn last(&self, session_id: &str) -> Option<DateTime<Utc>> {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(session_id)
            .copied()
    }

    pub fn remove(&self, session_id: &str) {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(session_id);
    }
}
