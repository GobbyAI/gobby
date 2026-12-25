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

use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::Context as _;

use crate::config::FalkorConfig;
use crate::falkor::GraphClient;

/// Key recording the `save` schedule found by the first holder.
pub const SAVED_KEY: &str = "gobby:snapshot-suspend:saved";
/// Prefix of the per-holder keys; each holder appends a UUID v4.
pub const HOLDER_KEY_PREFIX: &str = "gobby:snapshot-suspend:holder:";
/// `SCAN MATCH` pattern covering every holder key.
pub const HOLDER_KEY_PATTERN: &str = "gobby:snapshot-suspend:holder:*";
const GENERATION_KEY: &str = "gobby:snapshot-suspend:generation";

#[cfg(test)]
thread_local! {
    static BEFORE_RESTORE_EXEC: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(super) fn before_restore_exec(run: impl FnOnce() + 'static) {
    assert!(
        BEFORE_RESTORE_EXEC
            .with(|hook| hook.replace(Some(Box::new(run))))
            .is_none(),
        "only one restore interleaving may be armed"
    );
}

fn suspension_holder_exists(
    conn: &mut redis::Connection,
    deadline: Option<Instant>,
) -> anyhow::Result<bool> {
    let mut cursor: u64 = 0;
    loop {
        limit_socket(conn, deadline)?;
        let (next, keys): (u64, Vec<String>) = redis::cmd("SCAN")
            .arg(cursor)
            .arg("MATCH")
            .arg(HOLDER_KEY_PATTERN)
            .arg("COUNT")
            .arg(1000)
            .query(conn)
            .context("scan for snapshot suspension holders")?;
        if !keys.is_empty() || next == 0 {
            return Ok(!keys.is_empty());
        }
        cursor = next;
    }
}

fn read_save_schedule(conn: &mut redis::Connection) -> anyhow::Result<String> {
    let reply: Vec<String> = redis::cmd("CONFIG")
        .arg("GET")
        .arg("save")
        .query(conn)
        .context("CONFIG GET save")?;
    Ok(reply
        .chunks(2)
        .find(|pair| pair.first().is_some_and(|name| name == "save"))
        .and_then(|pair| pair.get(1).cloned())
        .unwrap_or_default())
}

fn watch_snapshot_state(conn: &mut redis::Connection) -> anyhow::Result<()> {
    redis::cmd("WATCH")
        .arg(GENERATION_KEY)
        .arg(SAVED_KEY)
        .query::<()>(conn)
        .context("watch snapshot suspension state")
}

fn unwatch_snapshot_state(conn: &mut redis::Connection) -> anyhow::Result<()> {
    redis::cmd("UNWATCH")
        .query::<()>(conn)
        .context("unwatch snapshot suspension state")
}

fn require_holder(conn: &mut redis::Connection, holder: &str) -> anyhow::Result<()> {
    let exists: bool = redis::cmd("EXISTS")
        .arg(holder)
        .query(conn)
        .context("check snapshot suspension holder")?;
    if !exists {
        return Err(SnapshotWaitDeferred {
            waited: Duration::ZERO,
        }
        .into());
    }
    Ok(())
}

pub(super) fn mutate_while_held(
    conn: &mut redis::Connection,
    holder: &str,
    deadline: Instant,
    transaction: &redis::Pipeline,
) -> anyhow::Result<redis::Value> {
    limit_socket(conn, Some(deadline))?;
    redis::cmd("WATCH")
        .arg(holder)
        .query::<()>(conn)
        .context("watch snapshot suspension holder")?;
    // Await EXISTS before sending MULTI. A WATCH installed after cleanup deleted
    // the holder would otherwise allow EXEC to run against the absent key.
    limit_socket(conn, Some(deadline))?;
    require_holder(conn, holder)?;
    #[cfg(test)]
    if let Some(run) = BEFORE_HOLDER_EXEC.with(std::cell::RefCell::take) {
        run();
    }
    limit_socket(conn, Some(deadline))?;
    let reply: Option<(redis::Value,)> = transaction
        .query(conn)
        .context("change snapshot schedule under the holder fence")?;
    reply
        .map(|(value,)| value)
        .ok_or(SnapshotWaitDeferred {
            waited: Duration::ZERO,
        })
        .context("snapshot suspension holder changed before EXEC")
}

#[cfg(test)]
thread_local! {
    pub(super) static BEFORE_HOLDER_EXEC: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        std::cell::RefCell::new(None);
}

fn delete_watched_schedule(conn: &mut redis::Connection) -> anyhow::Result<()> {
    redis::pipe()
        .atomic()
        .cmd("DEL")
        .arg(SAVED_KEY)
        .ignore()
        .query::<Option<()>>(conn)
        .context("delete restored snapshot schedule")?;
    Ok(())
}

fn delete_restored_schedule(
    conn: &mut redis::Connection,
    generation: i64,
    saved: &str,
    deadline: Option<Instant>,
) -> anyhow::Result<()> {
    limit_socket(conn, deadline)?;
    watch_snapshot_state(conn)?;
    limit_socket(conn, deadline)?;
    let current: redis::RedisResult<(Option<i64>, Option<String>)> = redis::cmd("MGET")
        .arg(GENERATION_KEY)
        .arg(SAVED_KEY)
        .query(conn);
    match current {
        Ok((Some(current_generation), Some(current_saved)))
            if current_generation == generation && current_saved == saved =>
        {
            limit_socket(conn, deadline)?;
            delete_watched_schedule(conn)
        }
        current => {
            limit_socket(conn, deadline)?;
            let unwatch = unwatch_snapshot_state(conn);
            current.context("read restored snapshot state")?;
            unwatch
        }
    }
}

/// The store commands snapshot suspension issues. [`GraphClient`] implements it over its Redis
/// connection; tests supply a fake.
pub trait SuspensionStore {
    /// Limit the next store operation when the suspension has a work deadline.
    fn limit_socket(&mut self, _deadline: Option<Instant>) -> anyhow::Result<()> {
        Ok(())
    }
    /// `CONFIG GET save`.
    fn config_get_save(&mut self) -> anyhow::Result<String>;
    /// `CONFIG SET save <value>`.
    fn config_set_save(&mut self, value: &str) -> anyhow::Result<()>;
    /// Check the holder and suspend saves without refreshing or recreating it.
    fn suspend_save_before(&mut self, _holder: &str, _deadline: Instant) -> anyhow::Result<()> {
        anyhow::bail!("this store does not support bounded snapshot suspension")
    }
    /// Publish the holder and advance the generation together.
    fn publish_holder(&mut self, key: &str, ms: u64) -> anyhow::Result<()>;
    /// `SET <key> <value> NX`; true when the key was written.
    fn set_nx(&mut self, key: &str, value: &str) -> anyhow::Result<bool>;
    /// Release this connection's holder key.
    fn delete_holder(&mut self, key: &str) -> anyhow::Result<()>;
    /// Restore the saved schedule only if the store still has no holders at commit time.
    fn restore_if_unheld(&mut self) -> anyhow::Result<()>;
    /// Restore through this connection within the cleanup allowance.
    fn restore_if_unheld_before(&mut self, deadline: Option<Instant>) -> anyhow::Result<()> {
        self.limit_socket(deadline)?;
        self.restore_if_unheld()
    }
    /// `rdb_bgsave_in_progress:1` in `INFO persistence`.
    fn bgsave_in_progress(&mut self) -> anyhow::Result<bool>;
}

impl SuspensionStore for GraphClient {
    fn limit_socket(&mut self, deadline: Option<Instant>) -> anyhow::Result<()> {
        limit_socket(self.redis(), deadline)
    }
    fn config_get_save(&mut self) -> anyhow::Result<String> {
        read_save_schedule(self.redis())
    }

    fn suspend_save_before(&mut self, holder: &str, deadline: Instant) -> anyhow::Result<()> {
        let conn = self.redis();
        limit_socket(conn, Some(deadline))?;
        require_holder(conn, holder)?;
        limit_socket(conn, Some(deadline))?;
        let save = read_save_schedule(conn)?;
        if !save.is_empty() {
            let saved = mutate_while_held(
                conn,
                holder,
                deadline,
                redis::pipe()
                    .atomic()
                    .cmd("SET")
                    .arg(SAVED_KEY)
                    .arg(&save)
                    .arg("NX"),
            )?;
            anyhow::ensure!(
                matches!(saved, redis::Value::Okay | redis::Value::Nil),
                "unexpected reply to saving the snapshot schedule: {saved:?}"
            );
            let disabled = mutate_while_held(
                conn,
                holder,
                deadline,
                redis::pipe()
                    .atomic()
                    .cmd("CONFIG")
                    .arg("SET")
                    .arg("save")
                    .arg(""),
            )?;
            anyhow::ensure!(
                disabled == redis::Value::Okay,
                "unexpected reply to disabling snapshots: {disabled:?}"
            );
        }
        Ok(())
    }

    fn config_set_save(&mut self, value: &str) -> anyhow::Result<()> {
        redis::cmd("CONFIG")
            .arg("SET")
            .arg("save")
            .arg(value)
            .query::<()>(self.redis())
            .context("CONFIG SET save")
    }

    fn publish_holder(&mut self, key: &str, ms: u64) -> anyhow::Result<()> {
        redis::pipe()
            .atomic()
            .cmd("SET")
            .arg(key)
            .arg("1")
            .arg("PX")
            .arg(ms)
            .ignore()
            .cmd("INCR")
            .arg(GENERATION_KEY)
            .ignore()
            .query::<()>(self.redis())
            .context("publish snapshot suspension holder")
    }

    fn set_nx(&mut self, key: &str, value: &str) -> anyhow::Result<bool> {
        let reply: Option<String> = redis::cmd("SET")
            .arg(key)
            .arg(value)
            .arg("NX")
            .query(self.redis())
            .with_context(|| format!("SET {key} NX"))?;
        Ok(reply.is_some())
    }

    fn delete_holder(&mut self, key: &str) -> anyhow::Result<()> {
        redis::cmd("DEL")
            .arg(key)
            .query::<i64>(self.redis())
            .with_context(|| format!("DEL {key}"))?;
        Ok(())
    }

    fn restore_if_unheld(&mut self) -> anyhow::Result<()> {
        self.restore_if_unheld_before(None)
    }

    fn restore_if_unheld_before(&mut self, deadline: Option<Instant>) -> anyhow::Result<()> {
        let conn = self.redis();
        limit_socket(conn, deadline)?;
        watch_snapshot_state(conn)?;

        let candidate = (|| -> anyhow::Result<Option<(String, bool)>> {
            limit_socket(conn, deadline)?;
            let saved: Option<String> = redis::cmd("GET")
                .arg(SAVED_KEY)
                .query(conn)
                .context("read saved snapshot schedule")?;
            let Some(saved) = saved else {
                return Ok(None);
            };
            if suspension_holder_exists(conn, deadline)? {
                return Ok(None);
            }
            limit_socket(conn, deadline)?;
            let already_restored = read_save_schedule(conn)? == saved;
            Ok(Some((saved, already_restored)))
        })();
        match candidate {
            Ok(Some((saved, already_restored))) => {
                #[cfg(test)]
                if let Some(run) = BEFORE_RESTORE_EXEC.with(std::cell::RefCell::take) {
                    run();
                }
                limit_socket(conn, deadline)?;
                if already_restored {
                    return delete_watched_schedule(conn);
                }
                // Invalidate competing healers even though this EXEC leaves the saved key
                // intact. A failed command in EXEC does not roll back the other commands.
                let generation: Option<(i64,)> = redis::pipe()
                    .atomic()
                    .cmd("CONFIG")
                    .arg("SET")
                    .arg("save")
                    .arg(&saved)
                    .ignore()
                    .cmd("INCR")
                    .arg(GENERATION_KEY)
                    .query(conn)
                    .context("restore snapshot schedule")?;
                let Some((generation,)) = generation else {
                    return Ok(());
                };
                delete_restored_schedule(conn, generation, &saved, deadline)
            }
            candidate => {
                let unwatch =
                    limit_socket(conn, deadline).and_then(|()| unwatch_snapshot_state(conn));
                candidate?;
                unwatch
            }
        }
    }

    fn bgsave_in_progress(&mut self) -> anyhow::Result<bool> {
        let info: String = redis::cmd("INFO")
            .arg("persistence")
            .query(self.redis())
            .context("INFO persistence")?;
        Ok(info
            .lines()
            .any(|line| line.trim() == "rdb_bgsave_in_progress:1"))
    }
}

/// A `BGSAVE` was still running when the caller's deadline arrived. Nothing was written under
/// the fork: the caller defers the rest of its work to a later run instead of failing it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SnapshotWaitDeferred {
    /// How long the wait ran before the deadline arrived.
    pub waited: Duration,
}

impl std::fmt::Display for SnapshotWaitDeferred {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "a FalkorDB BGSAVE was still in progress at the caller's deadline after {:?}; the write is deferred",
            self.waited
        )
    }
}

impl std::error::Error for SnapshotWaitDeferred {}

fn snapshot_budget(deadline: Instant) -> anyhow::Result<Duration> {
    let now = Instant::now();
    if now >= deadline {
        return Err(SnapshotWaitDeferred {
            waited: Duration::ZERO,
        }
        .into());
    }
    Ok(deadline - now)
}

fn limit_socket(conn: &mut redis::Connection, deadline: Option<Instant>) -> anyhow::Result<()> {
    if let Some(deadline) = deadline {
        let budget = snapshot_budget(deadline)?;
        conn.set_read_timeout(Some(budget))?;
        conn.set_write_timeout(Some(budget))?;
    }
    Ok(())
}

impl SnapshotWaitDeferred {
    /// Whether `error`, or any error it wraps, is a [`SnapshotWaitDeferred`].
    pub fn is_in(error: &anyhow::Error) -> bool {
        error.chain().any(|cause| cause.is::<Self>())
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
    heartbeat: Option<Heartbeat<S>>,
    bounded: Option<BoundedCleanup<S>>,
    deferred: bool,
}

struct BoundedCleanup<S> {
    store: S,
    work: Instant,
    cleanup: Instant,
}

/// The thread that keeps the holder key alive between batches.
struct Heartbeat<S> {
    stop: Sender<()>,
    handle: JoinHandle<Option<S>>,
    /// The last refresh error, cleared by the next successful refresh.
    failure: Arc<Mutex<Option<String>>>,
}

impl<S: SuspensionStore + Send + 'static> Heartbeat<S> {
    fn start(mut store: S, holder: String, timing: SuspensionTiming) -> anyhow::Result<Self> {
        let (stop, stopped) = mpsc::channel::<()>();
        let failure = Arc::new(Mutex::new(None));
        let thread_failure = Arc::clone(&failure);
        let ttl_ms = duration_ms(timing.holder_ttl);
        let handle = thread::Builder::new()
            .name("snapshot-suspension-heartbeat".to_string())
            .spawn(move || {
                let mut reusable = true;
                while let Err(RecvTimeoutError::Timeout) =
                    stopped.recv_timeout(timing.heartbeat_interval)
                {
                    let outcome = store.publish_holder(&holder, ttl_ms);
                    let mut slot = thread_failure
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    match outcome {
                        Ok(()) => *slot = None,
                        Err(error) => {
                            // A failed command may leave a reply on the socket. Even a later
                            // successful refresh cannot prove that it is safe for cleanup.
                            reusable = false;
                            log::warn!(
                                "snapshot suspension heartbeat could not refresh {holder}: {error:#}"
                            );
                            *slot = Some(format!("{error:#}"));
                        }
                    }
                }
                reusable.then_some(store)
            })
            .context("start the snapshot suspension heartbeat thread")?;
        Ok(Self {
            stop,
            handle,
            failure,
        })
    }

    fn failure(&self) -> Option<String> {
        self.failure
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Stop the thread and wait for it, so no refresh can follow the holder's DEL.
    fn stop(self) -> Option<S> {
        let _ = self.stop.send(());
        match self.handle.join() {
            Ok(store) => store,
            Err(_) => {
                log::warn!("snapshot suspension heartbeat thread panicked");
                None
            }
        }
    }
}

fn duration_ms(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis())
        .unwrap_or(u64::MAX)
        .max(1)
}

impl SnapshotSuspension<GraphClient> {
    /// Suspend snapshots on the store `config` names, over two connections of its own: one for
    /// the hold and one for the heartbeat. The first wait for an in-progress `BGSAVE` ends no
    /// later than `deadline`.
    pub fn acquire(config: &FalkorConfig, deadline: Option<Instant>) -> anyhow::Result<Self> {
        Self::acquire_with(
            GraphClient::from_config(config, "")?,
            GraphClient::from_config(config, "")?,
            SuspensionTiming::default(),
            deadline,
        )
    }

    /// Publish one holder whose lifetime exceeds both budgets. The separate cleanup
    /// connection remains idle until release, even when the work connection times out.
    pub fn acquire_bounded(
        config: &FalkorConfig,
        work_deadline: Instant,
        cleanup_deadline: Instant,
    ) -> anyhow::Result<Self> {
        let timing = SuspensionTiming::default();
        require_bounded_window(
            Instant::now(),
            work_deadline,
            cleanup_deadline,
            timing.holder_ttl,
        )?;
        let budget = snapshot_budget(work_deadline)?;
        let store = GraphClient::from_config_with_timeouts(config, "", budget, budget)?;
        let connect_budget = snapshot_budget(work_deadline)?;
        let cleanup_store =
            GraphClient::from_config_with_timeouts(config, "", connect_budget, connect_budget)?;
        Self::acquire_without_refresh(
            store,
            cleanup_store,
            timing,
            work_deadline,
            cleanup_deadline,
        )
    }
}

fn require_bounded_window(
    now: Instant,
    work: Instant,
    cleanup: Instant,
    holder_ttl: Duration,
) -> anyhow::Result<()> {
    anyhow::ensure!(work < cleanup, "snapshot cleanup needs its own budget");
    anyhow::ensure!(
        cleanup.saturating_duration_since(now) < holder_ttl,
        "snapshot holder TTL must outlast the combined work and cleanup budgets"
    );
    Ok(())
}

impl<S: SuspensionStore + Send + 'static> SnapshotSuspension<S> {
    /// Suspend snapshots through `store`, refreshing the holder key through `heartbeat_store` on
    /// a thread of its own. The first wait for an in-progress `BGSAVE` ends no later than
    /// `deadline`.
    pub fn acquire_with(
        store: S,
        heartbeat_store: S,
        timing: SuspensionTiming,
        deadline: Option<Instant>,
    ) -> anyhow::Result<Self> {
        let holder = format!("{HOLDER_KEY_PREFIX}{}", uuid::Uuid::new_v4());
        // Drop releases the holder even if publication or the first ensure fails.
        let mut suspension = Self {
            store,
            holder,
            timing,
            heartbeat: None,
            bounded: None,
            deferred: false,
        };
        suspension
            .store
            .publish_holder(&suspension.holder, duration_ms(timing.holder_ttl))?;
        suspension.heartbeat = Some(Heartbeat::start(
            heartbeat_store,
            suspension.holder.clone(),
            timing,
        )?);
        suspension.ensure(deadline)?;
        Ok(suspension)
    }

    fn acquire_without_refresh(
        store: S,
        cleanup_store: S,
        timing: SuspensionTiming,
        work: Instant,
        cleanup: Instant,
    ) -> anyhow::Result<Self> {
        let holder = format!("{HOLDER_KEY_PREFIX}{}", uuid::Uuid::new_v4());
        let mut suspension = Self {
            store,
            holder,
            timing,
            heartbeat: None,
            bounded: Some(BoundedCleanup {
                store: cleanup_store,
                work,
                cleanup,
            }),
            deferred: false,
        };
        suspension.store.limit_socket(Some(work))?;
        suspension
            .store
            .publish_holder(&suspension.holder, duration_ms(timing.holder_ttl))?;
        suspension.ensure(Some(work))?;
        Ok(suspension)
    }

    /// The holder key this suspension owns.
    pub fn holder_key(&self) -> &str {
        &self.holder
    }

    /// Re-assert the suspension before a batch: turn `save` off again if it came back, and wait
    /// out an in-progress `BGSAVE` until `deadline` (or the timing's maximum wait). A wait that
    /// reaches `deadline` returns [`SnapshotWaitDeferred`]; one that exhausts the maximum wait
    /// with no deadline is a plain error.
    pub fn ensure(&mut self, deadline: Option<Instant>) -> anyhow::Result<()> {
        let result = self.ensure_inner(deadline);
        self.deferred |= result.as_ref().is_err_and(SnapshotWaitDeferred::is_in);
        result
    }

    fn ensure_inner(&mut self, deadline: Option<Instant>) -> anyhow::Result<()> {
        if let Some(failure) = self.heartbeat.as_ref().and_then(Heartbeat::failure) {
            anyhow::bail!("snapshot suspension heartbeat failed: {failure}");
        }
        let ttl_ms = duration_ms(self.timing.holder_ttl);
        let work_socket_deadline = self
            .bounded
            .as_ref()
            .map(|bounded| deadline.map_or(bounded.work, |deadline| bounded.work.min(deadline)));
        let deadline = work_socket_deadline.or(deadline);
        if let Some(work) = work_socket_deadline {
            self.store.suspend_save_before(&self.holder, work)?;
        } else {
            self.store.publish_holder(&self.holder, ttl_ms)?;
            let save = self.store.config_get_save()?;
            if !save.is_empty() {
                // A previously recorded schedule stays the one restored after a restart.
                self.store.set_nx(SAVED_KEY, &save)?;
                self.store.config_set_save("")?;
            }
        }
        let polling_started = Instant::now();
        let give_up_at = deadline.unwrap_or(polling_started + self.timing.bgsave_max_wait);
        loop {
            self.store.limit_socket(work_socket_deadline)?;
            if !self.store.bgsave_in_progress()? {
                return Ok(());
            }
            let now = Instant::now();
            if now >= give_up_at {
                let waited = now.duration_since(polling_started);
                if deadline.is_some() {
                    return Err(SnapshotWaitDeferred { waited }.into());
                }
                anyhow::bail!(
                    "a FalkorDB BGSAVE was still in progress after {:?}; refusing to write during the fork",
                    waited
                );
            }
            thread::sleep(self.timing.bgsave_poll.min(give_up_at - now));
            if work_socket_deadline.is_none() {
                self.store.publish_holder(&self.holder, ttl_ms)?;
            }
        }
    }
}

impl<S: SuspensionStore + Send + 'static> Drop for SnapshotSuspension<S> {
    fn drop(&mut self) {
        let mut heartbeat_store = self.heartbeat.take().and_then(Heartbeat::stop);
        let (store, cleanup_deadline) = if let Some(bounded) = &mut self.bounded {
            (&mut bounded.store, Some(bounded.cleanup))
        } else if self.deferred {
            let Some(store) = heartbeat_store.as_mut() else {
                log::warn!(
                    "snapshot suspension has no clean connection for holder {}",
                    self.holder
                );
                return;
            };
            (store, None)
        } else {
            (&mut self.store, None)
        };
        if let Err(error) = store
            .limit_socket(cleanup_deadline)
            .and_then(|()| store.delete_holder(&self.holder))
        {
            log::warn!(
                "snapshot suspension could not delete holder {}: {error:#}",
                self.holder
            );
            if cleanup_deadline.is_some() || self.deferred {
                return; // The cleanup connection may now have an outstanding reply, too.
            }
        }
        if let Err(error) = store.restore_if_unheld_before(cleanup_deadline) {
            log::warn!("snapshot suspension could not restore the save schedule: {error:#}");
        }
    }
}

/// Restore the recorded `save` schedule when no holder key is left.
pub fn heal(store: &mut impl SuspensionStore) -> anyhow::Result<()> {
    store.restore_if_unheld()
}

#[cfg(test)]
mod tests;
