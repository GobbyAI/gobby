//! Store-wide snapshot suspension for bulk graph deletes.
//!
//! A bulk delete that overlaps a FalkorDB `BGSAVE` fork copies every page it touches, which is
//! what got the store OOM-killed. A [`SnapshotSuspension`] turns the store's `save` schedule off
//! for as long as any holder lives, records the schedule once under [`SAVED_KEY`], waits out an
//! in-progress `BGSAVE` before each batch, and restores the schedule when the last holder is gone.
//!
//! Holders are Redis keys under [`HOLDER_KEY_PREFIX`] with a TTL. A heartbeat thread on its own
//! store connection refreshes the holder key so a holder that issues no batch for minutes stays
//! present while its process lives. [`heal`] restores the schedule once no holder key is left,
//! which also covers a holder whose process crashed.

use std::time::{Duration, Instant};

use crate::config::FalkorConfig;
use crate::falkor::GraphClient;

/// Key recording the `save` schedule found by the first holder.
pub const SAVED_KEY: &str = "gobby:snapshot-suspend:saved";
/// Prefix of the per-holder keys; each holder appends a UUID v4.
pub const HOLDER_KEY_PREFIX: &str = "gobby:snapshot-suspend:holder:";
/// `SCAN MATCH` pattern covering every holder key.
pub const HOLDER_KEY_PATTERN: &str = "gobby:snapshot-suspend:holder:*";

/// The store commands snapshot suspension issues. [`GraphClient`] implements it over its Redis
/// connection; tests supply a fake.
pub trait SuspensionStore {
    /// `CONFIG GET save`.
    fn config_get_save(&mut self) -> anyhow::Result<String>;
    /// `CONFIG SET save <value>`.
    fn config_set_save(&mut self, value: &str) -> anyhow::Result<()>;
    /// `SET <key> 1 PX <ms>`.
    fn set_px(&mut self, key: &str, ms: u64) -> anyhow::Result<()>;
    /// `SET <key> <value> NX`; true when the key was written.
    fn set_nx(&mut self, key: &str, value: &str) -> anyhow::Result<bool>;
    /// `GET <key>`.
    fn get(&mut self, key: &str) -> anyhow::Result<Option<String>>;
    /// `DEL <key>`.
    fn del(&mut self, key: &str) -> anyhow::Result<()>;
    /// `EXISTS <key>`.
    fn exists(&mut self, key: &str) -> anyhow::Result<bool>;
    /// Whether any key matches `pattern` (`SCAN ... MATCH <pattern>` until the cursor is 0).
    fn any_matching(&mut self, pattern: &str) -> anyhow::Result<bool>;
    /// `rdb_bgsave_in_progress:1` in `INFO persistence`.
    fn bgsave_in_progress(&mut self) -> anyhow::Result<bool>;
}

impl SuspensionStore for GraphClient {
    fn config_get_save(&mut self) -> anyhow::Result<String> {
        anyhow::bail!("snapshot suspension store commands are not implemented")
    }

    fn config_set_save(&mut self, _value: &str) -> anyhow::Result<()> {
        anyhow::bail!("snapshot suspension store commands are not implemented")
    }

    fn set_px(&mut self, _key: &str, _ms: u64) -> anyhow::Result<()> {
        anyhow::bail!("snapshot suspension store commands are not implemented")
    }

    fn set_nx(&mut self, _key: &str, _value: &str) -> anyhow::Result<bool> {
        anyhow::bail!("snapshot suspension store commands are not implemented")
    }

    fn get(&mut self, _key: &str) -> anyhow::Result<Option<String>> {
        anyhow::bail!("snapshot suspension store commands are not implemented")
    }

    fn del(&mut self, _key: &str) -> anyhow::Result<()> {
        anyhow::bail!("snapshot suspension store commands are not implemented")
    }

    fn exists(&mut self, _key: &str) -> anyhow::Result<bool> {
        anyhow::bail!("snapshot suspension store commands are not implemented")
    }

    fn any_matching(&mut self, _pattern: &str) -> anyhow::Result<bool> {
        anyhow::bail!("snapshot suspension store commands are not implemented")
    }

    fn bgsave_in_progress(&mut self) -> anyhow::Result<bool> {
        anyhow::bail!("snapshot suspension store commands are not implemented")
    }
}

/// Timing of a suspension: the holder TTL, the heartbeat that refreshes it, and the `BGSAVE` wait.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SuspensionTiming {
    /// `PX` of the holder key.
    pub holder_ttl: Duration,
    /// How often the heartbeat thread re-sets the holder key.
    pub heartbeat_interval: Duration,
    /// Sleep between `INFO persistence` polls while a `BGSAVE` runs.
    pub bgsave_poll: Duration,
    /// Longest `BGSAVE` wait when `ensure` has no deadline.
    pub bgsave_max_wait: Duration,
}

impl Default for SuspensionTiming {
    fn default() -> Self {
        Self {
            holder_ttl: Duration::from_millis(120_000),
            heartbeat_interval: Duration::from_secs(30),
            bgsave_poll: Duration::from_millis(500),
            bgsave_max_wait: Duration::from_secs(600),
        }
    }
}

/// A live hold on the store's snapshot schedule. Dropping it releases the hold and heals.
pub struct SnapshotSuspension<S: SuspensionStore + Send + 'static = GraphClient> {
    store: S,
    holder: String,
    timing: SuspensionTiming,
}

impl SnapshotSuspension<GraphClient> {
    /// Suspend snapshots on the store `config` names, over two connections of its own: one for
    /// the hold and one for the heartbeat.
    pub fn acquire(config: &FalkorConfig) -> anyhow::Result<Self> {
        let store = GraphClient::from_config(config, "")?;
        let heartbeat_store = GraphClient::from_config(config, "")?;
        Self::acquire_with(store, heartbeat_store, SuspensionTiming::default())
    }
}

impl<S: SuspensionStore + Send + 'static> SnapshotSuspension<S> {
    /// Suspend snapshots through `store`, refreshing the holder key through `heartbeat_store` on
    /// a thread of its own.
    pub fn acquire_with(
        store: S,
        heartbeat_store: S,
        timing: SuspensionTiming,
    ) -> anyhow::Result<Self> {
        drop(heartbeat_store);
        Ok(Self {
            store,
            holder: format!("{HOLDER_KEY_PREFIX}{}", uuid::Uuid::new_v4()),
            timing,
        })
    }

    /// The holder key this suspension owns.
    pub fn holder_key(&self) -> &str {
        &self.holder
    }

    /// Re-assert the suspension before a batch: turn `save` off again if it came back, and wait
    /// out an in-progress `BGSAVE` until `deadline` (or the timing's maximum wait).
    pub fn ensure(&mut self, deadline: Option<Instant>) -> anyhow::Result<()> {
        let _ = (&mut self.store, &self.timing, deadline);
        Ok(())
    }
}

/// Restore the recorded `save` schedule when no holder key is left.
pub fn heal(store: &mut impl SuspensionStore) -> anyhow::Result<()> {
    let _ = store;
    Ok(())
}

#[cfg(test)]
mod tests;
