use super::*;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;

const SCHEDULE: &str = "3600 1 300 100";

/// Shared state of the fake store. Key expiry runs on a manual clock (`now_ms`) so a TTL test
/// never races real time.
#[derive(Default)]
struct FakeState {
    now_ms: u64,
    save: String,
    keys: HashMap<String, (String, Option<u64>)>,
    bgsave_polls_left: usize,
    bgsave_forever: bool,
    /// Every `INFO persistence` poll answered.
    bgsave_polls: usize,
    holder_refreshes: usize,
    failed_commands: usize,
    before_restore: Option<Box<dyn FnOnce() + Send>>,
    restorations: usize,
    reject_restore_config: bool,
}

impl FakeState {
    fn live(&self, key: &str) -> Option<&String> {
        self.keys
            .get(key)
            .filter(|(_, expiry)| expiry.is_none_or(|at| at > self.now_ms))
            .map(|(value, _)| value)
    }

    fn live_holders(&self) -> Vec<String> {
        let mut holders: Vec<String> = self
            .keys
            .keys()
            .filter(|key| key.starts_with(HOLDER_KEY_PREFIX) && self.live(key).is_some())
            .cloned()
            .collect();
        holders.sort();
        holders
    }
}

/// One connection to the fake store. Handles share state; each has its own failure switch.
struct FakeStore {
    state: Arc<Mutex<FakeState>>,
    fail: Arc<AtomicBool>,
}

impl FakeStore {
    fn with_save(save: &str) -> Self {
        let state = FakeState {
            save: save.to_string(),
            ..FakeState::default()
        };
        Self {
            state: Arc::new(Mutex::new(state)),
            fail: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Another connection to the same store.
    fn handle(&self) -> Self {
        Self {
            state: Arc::clone(&self.state),
            fail: Arc::new(AtomicBool::new(false)),
        }
    }

    fn lock(&self) -> MutexGuard<'_, FakeState> {
        self.state.lock().expect("fake store state lock")
    }

    fn check(&self) -> anyhow::Result<MutexGuard<'_, FakeState>> {
        let mut state = self.lock();
        if self.fail.load(Ordering::SeqCst) {
            state.failed_commands += 1;
            anyhow::bail!("fake store connection reset");
        }
        Ok(state)
    }

    fn advance(&self, ms: u64) {
        self.lock().now_ms += ms;
    }

    fn save(&self) -> String {
        self.lock().save.clone()
    }

    fn saved(&self) -> Option<String> {
        self.lock().live(SAVED_KEY).cloned()
    }

    fn holders(&self) -> Vec<String> {
        self.lock().live_holders()
    }
}

impl SuspensionStore for FakeStore {
    fn config_get_save(&mut self) -> anyhow::Result<String> {
        Ok(self.check()?.save.clone())
    }

    fn config_set_save(&mut self, value: &str) -> anyhow::Result<()> {
        self.check()?.save = value.to_string();
        Ok(())
    }

    fn suspend_save_before(&mut self, holder: &str, _deadline: Instant) -> anyhow::Result<()> {
        anyhow::ensure!(self.check()?.live(holder).is_some(), "missing fake holder");
        let save = self.config_get_save()?;
        if !save.is_empty() {
            self.set_nx(SAVED_KEY, &save)?;
            self.config_set_save("")?;
        }
        Ok(())
    }

    fn publish_holder(&mut self, key: &str, ms: u64) -> anyhow::Result<()> {
        let mut state = self.check()?;
        let expiry = state.now_ms + ms;
        state
            .keys
            .insert(key.to_string(), ("1".to_string(), Some(expiry)));
        state.holder_refreshes += 1;
        Ok(())
    }

    fn set_nx(&mut self, key: &str, value: &str) -> anyhow::Result<bool> {
        let mut state = self.check()?;
        if state.live(key).is_some() {
            return Ok(false);
        }
        state
            .keys
            .insert(key.to_string(), (value.to_string(), None));
        Ok(true)
    }

    fn delete_holder(&mut self, key: &str) -> anyhow::Result<()> {
        self.check()?.keys.remove(key);
        Ok(())
    }

    fn restore_if_unheld(&mut self) -> anyhow::Result<()> {
        let (saved, generation, before_restore) = {
            let mut state = self.check()?;
            let Some(saved) = state.live(SAVED_KEY).cloned() else {
                return Ok(());
            };
            if !state.live_holders().is_empty() {
                return Ok(());
            }
            (saved, state.holder_refreshes, state.before_restore.take())
        };
        if let Some(before_restore) = before_restore {
            before_restore();
        }
        let mut state = self.check()?;
        if state.holder_refreshes == generation && state.live(SAVED_KEY) == Some(&saved) {
            if state.reject_restore_config {
                anyhow::bail!("CONFIG SET save rejected at EXEC");
            }
            state.save = saved;
            state.keys.remove(SAVED_KEY);
            state.restorations += 1;
        }
        Ok(())
    }

    fn bgsave_in_progress(&mut self) -> anyhow::Result<bool> {
        let mut state = self.check()?;
        state.bgsave_polls += 1;
        if state.bgsave_forever {
            return Ok(true);
        }
        if state.bgsave_polls_left > 0 {
            state.bgsave_polls_left -= 1;
            return Ok(true);
        }
        Ok(false)
    }
}

/// A one-second fake-clock TTL with a heartbeat of a few real milliseconds.
fn timing() -> SuspensionTiming {
    SuspensionTiming {
        holder_ttl: Duration::from_millis(1_000),
        heartbeat_interval: Duration::from_millis(5),
        bgsave_poll: Duration::from_millis(1),
        bgsave_max_wait: Duration::from_secs(5),
    }
}

#[test]
fn bounded_suspension_refuses_a_window_that_reaches_the_holder_ttl() {
    let now = Instant::now();
    let ttl = Duration::from_secs(2);
    let result = require_bounded_window(now, now + Duration::from_secs(1), now + ttl, ttl);
    assert!(result.is_err(), "the holder must outlive work and cleanup");
}

#[test]
fn bounded_suspension_publishes_once_and_releases_using_the_idle_connection() -> anyhow::Result<()>
{
    let store = FakeStore::with_save(SCHEDULE);
    let work = store.handle();
    let timing = SuspensionTiming {
        heartbeat_interval: Duration::ZERO,
        ..timing()
    };
    let now = Instant::now();
    let mut suspension = SnapshotSuspension::acquire_without_refresh(
        work,
        store.handle(),
        timing,
        now + Duration::from_millis(500),
        now + Duration::from_millis(900),
    )?;
    assert!(
        suspension.heartbeat.is_none(),
        "bounded work has no heartbeat"
    );
    assert_eq!(store.save(), "", "bounded work suspends saving");
    suspension.ensure(None)?;
    assert_eq!(
        store.lock().holder_refreshes,
        1,
        "only the initial publication"
    );
    drop(suspension);
    assert!(store.holders().is_empty(), "cleanup deletes the holder");
    assert_eq!(store.save(), SCHEDULE, "cleanup restores the schedule");
    Ok(())
}

fn acquire(store: &FakeStore, timing: SuspensionTiming) -> SnapshotSuspension<FakeStore> {
    SnapshotSuspension::acquire_with(store.handle(), store.handle(), timing, None)
        .expect("acquire against the fake store")
}

/// Wait (bounded, real time) until `done` holds for the shared state.
fn wait_until(store: &FakeStore, done: impl Fn(&FakeState) -> bool) -> bool {
    let started = Instant::now();
    while started.elapsed() < Duration::from_millis(500) {
        if done(&store.lock()) {
            return true;
        }
        thread::sleep(Duration::from_millis(1));
    }
    false
}

#[test]
fn rejected_config_restore_preserves_the_schedule_for_retry() -> anyhow::Result<()> {
    let mut store = FakeStore::with_save("");
    assert!(store.set_nx(SAVED_KEY, SCHEDULE)?);
    store.lock().reject_restore_config = true;

    let error = heal(&mut store).expect_err("the restore command was rejected");
    assert_eq!(error.to_string(), "CONFIG SET save rejected at EXEC");
    assert_eq!(store.save(), "");
    assert_eq!(
        store.saved().as_deref(),
        Some(SCHEDULE),
        "a rejected CONFIG SET must leave the saved schedule available for retry"
    );

    store.lock().reject_restore_config = false;
    heal(&mut store)?;
    assert_eq!(store.save(), SCHEDULE);
    assert_eq!(store.saved(), None);
    Ok(())
}

#[test]
fn first_holder_records_schedule() {
    let store = FakeStore::with_save(SCHEDULE);
    let suspension = acquire(&store, timing());

    assert_eq!(
        store.save(),
        "",
        "acquire turns the store's save schedule off"
    );
    assert_eq!(
        store.saved().as_deref(),
        Some(SCHEDULE),
        "the first holder records the schedule it found under the saved key"
    );
    assert_eq!(
        store.holders(),
        vec![suspension.holder_key().to_string()],
        "the holder key is the only live holder"
    );
    assert!(
        suspension.holder_key().starts_with(HOLDER_KEY_PREFIX),
        "holder keys live under the holder prefix"
    );
}

#[test]
fn overlapping_holders_keep_saves_off() {
    let store = FakeStore::with_save(SCHEDULE);
    let first = acquire(&store, timing());
    let second = acquire(&store, timing());

    assert_eq!(store.save(), "", "two holders keep saves off");
    assert_eq!(
        store.saved().as_deref(),
        Some(SCHEDULE),
        "the second holder's empty schedule never replaces the recorded one"
    );
    assert_eq!(store.holders().len(), 2, "each holder owns its own key");

    drop(first);
    assert_eq!(
        store.save(),
        "",
        "releasing one holder leaves saves off while another lives"
    );
    assert_eq!(store.holders(), vec![second.holder_key().to_string()]);

    drop(second);
    assert_eq!(
        store.save(),
        SCHEDULE,
        "the last release restores the schedule"
    );
}

#[test]
fn last_release_restores() {
    let store = FakeStore::with_save(SCHEDULE);
    let suspension = acquire(&store, timing());
    assert_eq!(store.save(), "", "acquire turns saves off before release");

    drop(suspension);

    assert_eq!(
        store.save(),
        SCHEDULE,
        "the last release restores the schedule"
    );
    assert_eq!(store.saved(), None, "restore deletes the saved key");
    assert!(store.holders().is_empty(), "release deletes the holder key");
}

#[test]
fn expired_holder_healed() {
    let store = FakeStore::with_save("");
    {
        let mut state = store.lock();
        state
            .keys
            .insert(SAVED_KEY.to_string(), (SCHEDULE.to_string(), None));
        state.keys.insert(
            format!("{HOLDER_KEY_PREFIX}live"),
            ("1".to_string(), Some(1_000)),
        );
    }

    heal(&mut store.handle()).expect("heal with a live holder");
    assert_eq!(
        store.save(),
        "",
        "heal leaves saves off while a holder lives"
    );

    // The crashed holder's TTL runs out.
    store.advance(1_000);
    heal(&mut store.handle()).expect("heal after the holder expired");

    assert_eq!(
        store.save(),
        SCHEDULE,
        "heal restores the schedule once every holder key has expired"
    );
    assert_eq!(store.saved(), None, "heal deletes the saved key");

    let next = acquire(&store, timing());
    assert_eq!(store.save(), "", "the later acquire suspends saves again");
    assert_eq!(
        store.saved().as_deref(),
        Some(SCHEDULE),
        "the later acquire records the recovered schedule"
    );
    drop(next);
}

#[test]
fn heal_aborts_when_a_holder_is_published_after_the_scan() {
    let mut store = FakeStore::with_save("");
    assert!(
        store
            .set_nx(SAVED_KEY, SCHEDULE)
            .expect("seed saved schedule")
    );
    let holder_store = store.handle();
    let holder = Arc::new(Mutex::new(None));
    let live_holder = Arc::clone(&holder);
    store.lock().before_restore = Some(Box::new(move || {
        let mut hold = acquire(&holder_store, timing());
        hold.ensure(None).expect("refresh concurrent hold");
        *live_holder.lock().expect("retain concurrent hold") = Some(hold);
    }));

    heal(&mut store).expect("heal during holder publication");

    assert_eq!(store.holders().len(), 1, "the concurrent holder is live");
    assert_eq!(store.save(), "", "heal must leave saves suspended");
    assert_eq!(store.saved().as_deref(), Some(SCHEDULE));
}

#[test]
fn concurrent_healers_restore_the_schedule_once() {
    let mut store = FakeStore::with_save("");
    assert!(
        store
            .set_nx(SAVED_KEY, SCHEDULE)
            .expect("seed saved schedule")
    );
    let mut other_healer = store.handle();
    store.lock().before_restore = Some(Box::new(move || {
        heal(&mut other_healer).expect("second healer restores the schedule");
    }));

    heal(&mut store).expect("first healer exits cleanly after the second wins");

    assert_eq!(store.save(), SCHEDULE);
    assert_eq!(store.saved(), None);
    assert_eq!(store.lock().restorations, 1, "only one healer may restore");
}

#[test]
fn ensure_resuspends_after_restart() {
    let store = FakeStore::with_save(SCHEDULE);
    let mut suspension = acquire(&store, timing());

    // A store restart brings compose's --save schedule back.
    store.lock().save = SCHEDULE.to_string();
    suspension.ensure(None).expect("ensure after a restart");

    assert_eq!(
        store.save(),
        "",
        "ensure turns the restored schedule off again"
    );
    assert_eq!(
        store.saved().as_deref(),
        Some(SCHEDULE),
        "the recorded schedule is kept across the restart"
    );
}

#[test]
fn ensure_waits_for_bgsave() {
    let store = FakeStore::with_save(SCHEDULE);
    let mut suspension = acquire(&store, timing());
    store.lock().bgsave_polls_left = 3;

    suspension
        .ensure(None)
        .expect("ensure waits out the BGSAVE");

    assert_eq!(
        store.lock().bgsave_polls_left,
        0,
        "ensure returns only after INFO persistence reports no BGSAVE in progress"
    );
}

#[test]
fn ensure_wait_respects_deadline() {
    let store = FakeStore::with_save(SCHEDULE);
    let long_wait = SuspensionTiming {
        bgsave_max_wait: Duration::from_secs(60),
        ..timing()
    };
    let mut suspension = acquire(&store, long_wait);
    store.lock().bgsave_forever = true;

    let started = Instant::now();
    let result = suspension.ensure(Some(Instant::now() + Duration::from_millis(20)));
    assert!(
        result.is_err(),
        "ensure gives up with an error at the deadline while a BGSAVE never ends"
    );
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "the deadline, not the 60 s maximum wait, bounds ensure"
    );

    store.lock().bgsave_forever = false;
    let short_wait = SuspensionTiming {
        bgsave_max_wait: Duration::from_millis(20),
        ..timing()
    };
    let mut bounded = acquire(&store, short_wait);
    store.lock().bgsave_forever = true;
    assert!(
        bounded.ensure(None).is_err(),
        "without a deadline ensure gives up after the maximum wait"
    );
}

#[test]
fn acquire_honours_its_deadline() {
    let store = FakeStore::with_save(SCHEDULE);
    store.lock().bgsave_forever = true;
    let long_wait = SuspensionTiming {
        bgsave_max_wait: Duration::from_secs(2),
        ..timing()
    };

    let result = SnapshotSuspension::acquire_with(
        store.handle(),
        store.handle(),
        long_wait,
        Some(Instant::now()),
    );

    assert_eq!(
        store.lock().bgsave_polls,
        1,
        "a deadline that has already passed ends the first BGSAVE wait after one poll, not after \
         the maximum wait"
    );
    let deferred = result
        .as_ref()
        .err()
        .and_then(|error| error.downcast_ref::<SnapshotWaitDeferred>());
    assert!(
        deferred.is_some(),
        "an acquire whose first wait reaches the deadline reports a deferral"
    );
    assert!(
        store.holders().is_empty(),
        "a deferred acquire releases its holder key"
    );
}

#[test]
fn bgsave_wait_reaching_the_deadline_is_a_deferral() {
    let store = FakeStore::with_save(SCHEDULE);
    let mut suspension = acquire(&store, timing());
    store.lock().bgsave_forever = true;

    let at_deadline = suspension.ensure(Some(Instant::now()));
    let deferred = at_deadline
        .as_ref()
        .err()
        .and_then(|error| error.downcast_ref::<SnapshotWaitDeferred>());
    assert!(
        deferred.is_some(),
        "a BGSAVE wait that reaches the caller's deadline is a deferral, got {at_deadline:?}"
    );

    let short_wait = SuspensionTiming {
        bgsave_max_wait: Duration::from_millis(20),
        ..timing()
    };
    store.lock().bgsave_forever = false;
    let mut bounded = acquire(&store, short_wait);
    store.lock().bgsave_forever = true;
    let without_deadline = bounded.ensure(None);
    assert!(
        without_deadline
            .as_ref()
            .is_err_and(|error| error.downcast_ref::<SnapshotWaitDeferred>().is_none()),
        "a wait that exhausts the maximum with no deadline stays a failure, got {without_deadline:?}"
    );
}

#[test]
fn deferred_release_uses_healthy_connection_to_restore_save_schedule() -> anyhow::Result<()> {
    let store = FakeStore::with_save(SCHEDULE);
    let work = store.handle();
    let work_failed = Arc::clone(&work.fail);
    let mut suspension = SnapshotSuspension::acquire_with(work, store.handle(), timing(), None)?;
    assert_eq!(store.save(), "", "the hold disabled the save schedule");
    assert_eq!(store.holders(), [suspension.holder_key().to_owned()]);

    store.lock().bgsave_forever = true;
    let deferred = suspension
        .ensure(Some(Instant::now()))
        .expect_err("a live BGSAVE at the cutoff must defer");
    assert!(SnapshotWaitDeferred::is_in(&deferred));
    work_failed.store(true, Ordering::SeqCst);
    drop(suspension);

    let failed_commands = store.lock().failed_commands;
    assert_eq!(
        (store.holders(), store.save(), failed_commands),
        (Vec::new(), SCHEDULE.to_owned(), 0),
        "deferred cleanup must remove the holder and restore the save schedule without using the poisoned work connection",
    );
    Ok(())
}

#[test]
fn heartbeat_keeps_holder_alive_without_batches() {
    let store = FakeStore::with_save(SCHEDULE);
    let suspension = acquire(&store, timing());
    let holder = suspension.holder_key().to_string();

    // Two and a half TTLs pass on the fake clock with no ensure; each step must observe one
    // heartbeat refresh after the clock moved, so the holder outlives its TTL only through the
    // heartbeat.
    for step in 1..=5 {
        store.advance(500);
        let seen = store.lock().holder_refreshes;
        assert!(
            wait_until(&store, |state| state.holder_refreshes > seen),
            "the heartbeat refreshes the holder key after TTL step {step} without a batch"
        );
    }

    assert_eq!(
        store.holders(),
        vec![holder.clone()],
        "the heartbeat keeps the holder key alive past its TTL without a batch"
    );
    heal(&mut store.handle()).expect("another session's heal");
    assert_eq!(
        store.save(),
        "",
        "another session's heal does not restore the schedule while the holder lives"
    );

    drop(suspension);
    assert_eq!(
        store.save(),
        SCHEDULE,
        "dropping the holder restores the schedule"
    );
    let seen = store.lock().holder_refreshes;
    assert!(
        !wait_until(&store, |state| state.holder_refreshes > seen),
        "the heartbeat stops on drop"
    );
    assert!(
        store.holders().is_empty(),
        "no holder key reappears after drop"
    );
}

#[test]
fn heartbeat_failure_surfaces_on_next_ensure() {
    let store = FakeStore::with_save(SCHEDULE);
    let heartbeat = store.handle();
    let heartbeat_fail = Arc::clone(&heartbeat.fail);
    let mut suspension =
        SnapshotSuspension::acquire_with(store.handle(), heartbeat, timing(), None)
            .expect("acquire against the fake store");

    heartbeat_fail.store(true, Ordering::SeqCst);
    let failed = wait_until(&store, |state| state.failed_commands > 0);

    assert!(
        failed,
        "the heartbeat keeps refreshing the holder on its own connection"
    );
    assert!(
        suspension.ensure(None).is_err(),
        "the next ensure returns the heartbeat's failure"
    );
}
