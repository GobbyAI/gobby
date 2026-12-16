//! Process-local activity observed by the hook writer and idle watchdog.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use chrono::{DateTime, Utc};

static PULSE_ORDER: AtomicU64 = AtomicU64::new(0);

pub(crate) fn next_pulse_order() -> u64 {
    // The sequence only orders observations. Row locks and the map mutex protect their data.
    PULSE_ORDER.fetch_add(1, Ordering::Relaxed)
}

struct PulseEntry {
    last_seen: DateTime<Utc>,
    order: u64,
}

/// A shared handle indexed by canonical platform session ID.
#[derive(Clone, Default)]
pub struct ActivityPulse {
    entries: Arc<Mutex<HashMap<String, PulseEntry>>>,
}

impl ActivityPulse {
    pub fn record(&self, session_id: &str, when: DateTime<Utc>) {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let order = next_pulse_order();
        let entry = entries.entry(session_id.to_owned()).or_insert(PulseEntry {
            last_seen: when,
            order,
        });
        entry.last_seen = entry.last_seen.max(when);
        entry.order = order;
    }

    pub fn last(&self, session_id: &str) -> Option<DateTime<Utc>> {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(session_id)
            .map(|entry| entry.last_seen)
    }

    pub(crate) fn remove_before(&self, session_id: &str, fence: u64) {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        if entries
            .get(session_id)
            .is_some_and(|entry| entry.order < fence)
        {
            entries.remove(session_id);
        }
    }
}
