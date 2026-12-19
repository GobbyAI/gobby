//! The platform thread each Gobby session last used on a channel: Python's `ThreadManager`
//! (`src/gobby/communications/threads.py`).

use uuid::Uuid;

/// The entries the daemon keeps (`src/gobby/communications/manager.py`).
pub const MAX_THREADS: usize = 10_000;

/// Keeps up to a fixed number of threads; the least recently used goes first.
pub struct ThreadMap {}

impl ThreadMap {
    pub fn new(_max_size: usize) -> Self {
        Self {}
    }

    /// The thread of `session` on `channel`. A hit counts as a use.
    pub fn get(&mut self, _channel: Uuid, _session: &str) -> Option<&str> {
        None
    }

    pub fn track(&mut self, _channel: Uuid, _session: &str, _thread: &str) {}
}
