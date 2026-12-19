//! The platform thread each Gobby session last used on a channel: Python's `ThreadManager`
//! (`src/gobby/communications/threads.py`).

use std::collections::{BTreeMap, HashMap};

use uuid::Uuid;

/// The entries the daemon keeps (`src/gobby/communications/manager.py`).
pub const MAX_THREADS: usize = 10_000;

type Key = (Uuid, String);

/// Keeps up to a fixed number of threads; the least recently used goes first.
pub struct ThreadMap {
    max_size: usize,
    /// Each key's thread and the stamp of its last use.
    threads: HashMap<Key, (String, u64)>,
    /// Keys by the stamp of their last use, oldest first.
    uses: BTreeMap<u64, Key>,
    next: u64,
}

impl ThreadMap {
    pub fn new(max_size: usize) -> Self {
        Self {
            max_size,
            threads: HashMap::new(),
            uses: BTreeMap::new(),
            next: 0,
        }
    }

    /// Stamps `key` as the most recently used and returns the new stamp.
    fn stamp(&mut self, key: &Key, previous: Option<u64>) -> u64 {
        if let Some(previous) = previous {
            self.uses.remove(&previous);
        }
        let stamp = self.next;
        self.next += 1;
        self.uses.insert(stamp, key.clone());
        stamp
    }

    /// The thread of `session` on `channel`. A hit counts as a use.
    pub fn get(&mut self, channel: Uuid, session: &str) -> Option<&str> {
        let key = (channel, session.to_owned());
        let previous = self.threads.get(&key)?.1;
        let stamp = self.stamp(&key, Some(previous));
        let entry = self.threads.get_mut(&key)?;
        entry.1 = stamp;
        Some(entry.0.as_str())
    }

    pub fn track(&mut self, channel: Uuid, session: &str, thread: &str) {
        let key = (channel, session.to_owned());
        let previous = self.threads.get(&key).map(|entry| entry.1);
        let stamp = self.stamp(&key, previous);
        self.threads.insert(key, (thread.to_owned(), stamp));
        while self.threads.len() > self.max_size {
            let Some((_, oldest)) = self.uses.pop_first() else {
                break;
            };
            self.threads.remove(&oldest);
        }
    }
}
