//! Store and eviction planning for the bounded on-disk evidence checkpoint cache.
//!
//! Ports the limits and eviction order of src/gobby/tasks/transcript_evidence_cache.py:17-19
//! and :59-87 (`write_snapshot`) as a pure plan; the caller performs the file operations.

/// At most this many checkpoint files stay after a store (`_DISK_SNAPSHOT_LIMIT`).
pub const DISK_SNAPSHOT_LIMIT: usize = 64;
/// A checkpoint larger than this is never stored (`_MAX_SNAPSHOT_BYTES`).
pub const MAX_SNAPSHOT_BYTES: u64 = 64 * 1024 * 1024;
/// The checkpoints together stay at or under this many bytes (`_MAX_CACHE_BYTES`).
pub const MAX_CACHE_BYTES: u64 = 256 * 1024 * 1024;

/// One existing checkpoint file: its identity, modification time and size.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CacheEntry {
    pub id: String,
    pub mtime_ns: i64,
    pub bytes: u64,
}

/// Whether the new checkpoint is stored, and the existing entries to remove, oldest first.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StorePlan {
    pub stored: bool,
    pub evicted: Vec<String>,
}

/// Plan storing a checkpoint of `payload_bytes` beside `entries`.
///
/// `entries` lists every other checkpoint in the cache and excludes the one this store
/// replaces. A payload over [`MAX_SNAPSHOT_BYTES`] is not stored and evicts nothing. Otherwise
/// the new checkpoint joins as the newest entry and Python's pass runs over all of them
/// ordered by `(mtime_ns, bytes, id)`: walking from the oldest, it stops once at most
/// [`DISK_SNAPSHOT_LIMIT`] entries remain within [`MAX_CACHE_BYTES`], and evicts each entry it
/// passes. The new checkpoint is never evicted: alone it fits both limits.
pub fn plan_store(payload_bytes: u64, entries: &[CacheEntry]) -> StorePlan {
    if payload_bytes > MAX_SNAPSHOT_BYTES {
        return StorePlan::default();
    }
    let mut ordered: Vec<&CacheEntry> = entries.iter().collect();
    ordered.sort_by(|left, right| {
        (left.mtime_ns, left.bytes, &left.id).cmp(&(right.mtime_ns, right.bytes, &right.id))
    });
    let count = ordered.len() + 1;
    let mut total = u128::from(payload_bytes)
        + ordered
            .iter()
            .map(|entry| u128::from(entry.bytes))
            .sum::<u128>();
    let mut evicted = Vec::new();
    for (index, entry) in ordered.iter().enumerate() {
        if count - index <= DISK_SNAPSHOT_LIMIT && total <= u128::from(MAX_CACHE_BYTES) {
            break;
        }
        evicted.push(entry.id.clone());
        total -= u128::from(entry.bytes);
    }
    StorePlan {
        stored: true,
        evicted,
    }
}
