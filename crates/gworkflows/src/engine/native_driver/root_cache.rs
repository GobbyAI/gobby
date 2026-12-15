//! The worktree roots the driver has read (git_utils.py:366-370, :391-393, :415-418). A
//! directory's root does not change while it exists, so a later event answers it without git.
//! Python keys the cache by the stripped path alone and never bounds it. Here the key is the
//! delivering machine and the stripped path, and the least recently used entry leaves once the
//! bound from gobby-config is reached. Only roots are kept, never a failed
//! read, because a directory can become a repository later.

use std::collections::HashMap;

use gobby_core::hook_ledger::EpochScope;
use uuid::Uuid;

/// `None` is the hub's own machine; `Some` is the node that delivered the event.
type Key = (Option<Uuid>, String);

#[derive(Default)]
pub(super) struct RootCache {
    /// Each root with the tick of its last use.
    entries: HashMap<Key, (String, u64)>,
    tick: u64,
}

fn key(origin: EpochScope, path: &str) -> Key {
    let machine = match origin {
        EpochScope::Local => None,
        EpochScope::Remote(machine) => Some(machine),
    };
    (machine, path.to_owned())
}

impl RootCache {
    /// The cached root of `path` on `origin`'s machine, marked as just used.
    pub(super) fn get(&mut self, origin: EpochScope, path: &str) -> Option<String> {
        self.tick += 1;
        let (root, used) = self.entries.get_mut(&key(origin, path))?;
        *used = self.tick;
        Some(root.clone())
    }

    /// Keep `root` for `path` on `origin`'s machine, first dropping the least recently used
    /// entries until a new one fits within `max_entries` (at least one).
    pub(super) fn insert(
        &mut self,
        origin: EpochScope,
        path: &str,
        root: String,
        max_entries: usize,
    ) {
        self.tick += 1;
        let key = key(origin, path);
        if !self.entries.contains_key(&key) {
            while self.entries.len() >= max_entries.max(1) {
                let Some(oldest) = self
                    .entries
                    .iter()
                    .min_by_key(|(_, (_, used))| *used)
                    .map(|(key, _)| key.clone())
                else {
                    break;
                };
                self.entries.remove(&oldest);
            }
        }
        self.entries.insert(key, (root, self.tick));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NODE: EpochScope = EpochScope::Remote(Uuid::from_u128(1));

    #[test]
    fn a_kept_root_is_answered_for_its_machine_only() {
        let mut cache = RootCache::default();
        cache.insert(EpochScope::Local, "/work/sub", "/work".into(), 4);
        assert_eq!(
            cache.get(EpochScope::Local, "/work/sub"),
            Some("/work".into())
        );
        assert_eq!(cache.get(NODE, "/work/sub"), None);
        assert_eq!(cache.get(EpochScope::Local, "/work"), None);
    }

    #[test]
    fn the_least_recently_used_root_leaves_at_the_bound() {
        let mut cache = RootCache::default();
        cache.insert(EpochScope::Local, "/a", "/a".into(), 2);
        cache.insert(EpochScope::Local, "/b", "/b".into(), 2);
        assert_eq!(cache.get(EpochScope::Local, "/a"), Some("/a".into()));
        cache.insert(EpochScope::Local, "/c", "/c".into(), 2);
        assert_eq!(cache.get(EpochScope::Local, "/b"), None);
        assert_eq!(cache.get(EpochScope::Local, "/a"), Some("/a".into()));
        assert_eq!(cache.get(EpochScope::Local, "/c"), Some("/c".into()));
    }

    #[test]
    fn a_lowered_bound_drops_down_to_it() {
        let mut cache = RootCache::default();
        for path in ["/a", "/b", "/c"] {
            cache.insert(EpochScope::Local, path, path.into(), 8);
        }
        cache.insert(EpochScope::Local, "/d", "/d".into(), 2);
        assert_eq!(cache.entries.len(), 2);
        assert_eq!(cache.get(EpochScope::Local, "/c"), Some("/c".into()));
        assert_eq!(cache.get(EpochScope::Local, "/d"), Some("/d".into()));
    }

    #[test]
    fn a_zero_bound_still_keeps_the_newest_root() {
        let mut cache = RootCache::default();
        cache.insert(EpochScope::Local, "/a", "/a".into(), 0);
        cache.insert(EpochScope::Local, "/b", "/b".into(), 0);
        assert_eq!(cache.entries.len(), 1);
        assert_eq!(cache.get(EpochScope::Local, "/b"), Some("/b".into()));
    }

    #[test]
    fn rereading_a_kept_path_replaces_its_root_without_eviction() {
        let mut cache = RootCache::default();
        cache.insert(EpochScope::Local, "/a", "/a".into(), 2);
        cache.insert(EpochScope::Local, "/b", "/b".into(), 2);
        cache.insert(EpochScope::Local, "/a", "/moved".into(), 2);
        assert_eq!(cache.get(EpochScope::Local, "/a"), Some("/moved".into()));
        assert_eq!(cache.get(EpochScope::Local, "/b"), Some("/b".into()));
    }
}
