//! The lock poll's deadline edges on a fake clock, the recovery scan's entry rule, and the
//! stale-temp sweep's sync-before-delete order.

use std::cell::Cell;
use std::ffi::OsString;
use std::io;
use std::time::{Duration, Instant};

use super::{Clock, MAX_LOCK_WAIT, MetadataRefusal, classify_entries, lock_deadline, poll_lock};

/// A clock whose sleep advances its time by exactly the requested duration.
struct FakeClock {
    now: Cell<Instant>,
}

impl FakeClock {
    fn new() -> Self {
        Self {
            now: Cell::new(Instant::now()),
        }
    }
}

impl Clock for FakeClock {
    fn now(&self) -> Instant {
        self.now.get()
    }

    fn sleep(&self, duration: Duration) {
        self.now.set(self.now.get() + duration);
    }
}

/// Polls with a counted `answer`, returning the outcome, the attempts and the fake time spent.
fn poll(
    clock: &FakeClock,
    remaining: Duration,
    mut answer: impl FnMut(&FakeClock, Instant) -> io::Result<bool>,
) -> (Result<(), MetadataRefusal>, u32, Duration) {
    let start = clock.now();
    let deadline = lock_deadline(start, remaining);
    let mut attempts = 0;
    let outcome = poll_lock(deadline, clock, || {
        attempts += 1;
        answer(clock, deadline)
    });
    (outcome, attempts, clock.now() - start)
}

fn interrupted() -> io::Result<bool> {
    Err(io::Error::from(io::ErrorKind::Interrupted))
}

#[test]
fn contention_expires() {
    let clock = FakeClock::new();
    let (outcome, attempts, spent) = poll(&clock, Duration::from_millis(100), |_, _| Ok(false));
    assert_eq!(outcome, Err(MetadataRefusal::LockDeadline));
    assert_eq!(
        attempts, 10,
        "one attempt per 10 ms step of a 100 ms budget"
    );
    assert_eq!(spent, Duration::from_millis(100));
}

#[test]
fn eintr_storm_expires() {
    let clock = FakeClock::new();
    let (outcome, attempts, _) = poll(&clock, Duration::from_millis(50), |_, _| interrupted());
    assert_eq!(outcome, Err(MetadataRefusal::LockDeadline));
    assert_eq!(
        attempts, 5,
        "an interrupted attempt counts like a contended one"
    );

    let (outcome, attempts, _) = poll(&clock, Duration::ZERO, |_, _| interrupted());
    assert_eq!(outcome, Err(MetadataRefusal::LockDeadline));
    assert_eq!(
        attempts, 1,
        "a zero budget never retries an interrupted attempt"
    );
}

#[test]
fn free_after_expiry_is_not_taken() {
    let clock = FakeClock::new();
    let (outcome, attempts, _) = poll(&clock, Duration::from_millis(30), |clock, deadline| {
        Ok(clock.now() >= deadline)
    });
    assert_eq!(outcome, Err(MetadataRefusal::LockDeadline));
    assert_eq!(attempts, 3, "no attempt runs once the deadline has passed");
}

#[test]
fn zero_budget_tries_once() {
    let clock = FakeClock::new();
    let (outcome, attempts, spent) = poll(&clock, Duration::ZERO, |_, _| Ok(false));
    assert_eq!(outcome, Err(MetadataRefusal::LockDeadline));
    assert_eq!(attempts, 1);
    assert_eq!(spent, Duration::ZERO, "a zero budget never sleeps");

    let (outcome, attempts, _) = poll(&clock, Duration::ZERO, |_, _| Ok(true));
    assert_eq!(outcome, Ok(()), "a first attempt that succeeds wins");
    assert_eq!(attempts, 1);
}

#[test]
fn cap_applies() {
    let clock = FakeClock::new();
    let (outcome, attempts, spent) = poll(&clock, Duration::from_secs(30), |_, _| Ok(false));
    assert_eq!(outcome, Err(MetadataRefusal::LockDeadline));
    assert_eq!(spent, MAX_LOCK_WAIT, "a 30 s budget expires at the 2 s cap");
    assert_eq!(attempts, 200);
}

#[test]
fn other_lock_error_is_lock_invalid() {
    let clock = FakeClock::new();
    let (outcome, attempts, _) = poll(&clock, Duration::from_millis(100), |_, _| {
        Err(io::Error::from(io::ErrorKind::PermissionDenied))
    });
    assert_eq!(outcome, Err(MetadataRefusal::LockInvalid));
    assert_eq!(attempts, 1, "a lock error other than EINTR is not retried");
}

fn names(list: &[&str]) -> Vec<io::Result<OsString>> {
    list.iter().map(|name| Ok(OsString::from(name))).collect()
}

#[test]
fn only_dot_entries_permit_access() {
    assert_eq!(classify_entries(names(&[]).into_iter()), Ok(()));
    assert_eq!(classify_entries(names(&[".", ".."]).into_iter()), Ok(()));
}

#[test]
fn any_entry_is_pending_recovery() {
    assert_eq!(
        classify_entries(names(&[".", "..", ".hidden"]).into_iter()),
        Err(MetadataRefusal::PendingRecovery)
    );
    assert_eq!(
        classify_entries(names(&["journal"]).into_iter()),
        Err(MetadataRefusal::PendingRecovery)
    );
}

#[test]
fn scan_error_is_recovery_invalid() {
    let mut entries = names(&["."]);
    entries.push(Err(io::Error::other("injected readdir failure")));
    assert_eq!(
        classify_entries(entries.into_iter()),
        Err(MetadataRefusal::RecoveryInvalid)
    );
}

#[cfg(unix)]
#[test]
fn sweep_sync_failure_deletes_nothing() {
    use std::fs::{self, File, OpenOptions};
    use std::os::fd::AsFd as _;
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};

    let temp = tempfile::tempdir().expect("a temp dir");
    let gobby = temp.path().join(".gobby");
    fs::create_dir(&gobby).expect("the .gobby dir");
    let metadata_path = gobby.join("project.json");
    let stale = gobby.join(".project.json.abc123.tmp");
    fs::write(&metadata_path, b"{\"id\": \"p1\"}\n").expect("project.json");
    fs::hard_link(&metadata_path, &stale).expect("the stale temp link");

    let dir = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY)
        .open(&gobby)
        .expect("the .gobby descriptor");
    let metadata = File::open(&metadata_path).expect("project.json descriptor");
    let mut synced = false;
    let outcome = super::unix::sweep(dir.as_fd(), &metadata, || {
        synced = true;
        let links = fs::metadata(&metadata_path).expect("project.json").nlink();
        assert_eq!(links, 2, "the sync runs before any delete");
        assert!(
            stale.exists(),
            "the matching temp is still there at sync time"
        );
        Err(io::Error::other("injected fsync failure"))
    });

    assert!(synced, "the sweep syncs the directory once a temp matches");
    assert_eq!(outcome, Err(MetadataRefusal::MetadataInvalid));
    assert!(stale.exists(), "a failed sync deletes nothing");
    let links = fs::metadata(&metadata_path).expect("project.json").nlink();
    assert_eq!(links, 2);
}

/// macOS can answer `NotFound` to one of two callers that create the same missing file at once.
#[cfg(unix)]
#[test]
fn simultaneous_first_opens_all_get_the_sidecar() -> anyhow::Result<()> {
    use std::sync::Barrier;

    let temp = tempfile::tempdir()?;
    for round in 0..1000 {
        let gobby = temp.path().join(round.to_string());
        std::fs::create_dir(&gobby)?;
        let dir = std::fs::File::open(&gobby)?;
        let barrier = Barrier::new(2);
        let open = || {
            barrier.wait();
            super::unix::open_sidecar(&dir).map(drop)
        };
        let opened = std::thread::scope(|scope| {
            let other = scope.spawn(open);
            [open(), other.join().expect("the other caller ends")]
        });
        assert_eq!(opened, [Ok(()), Ok(())], "round {round}");
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn a_sidecar_in_a_removed_directory_is_refused() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let gobby = temp.path().join(".gobby");
    std::fs::create_dir(&gobby)?;
    let dir = std::fs::File::open(&gobby)?;
    std::fs::remove_dir(&gobby)?;
    assert_eq!(
        super::unix::open_sidecar(&dir).map(drop),
        Err(MetadataRefusal::LockInvalid)
    );
    Ok(())
}

/// Dropping the guard frees the sidecar even while a child still holds a copy of its
/// description, so the next writer is never kept out because this process was starting a child.
#[cfg(unix)]
#[test]
fn dropping_a_metadata_guard_frees_the_sidecar_while_a_child_holds_a_copy() -> anyhow::Result<()> {
    use crate::mid_spawn::{MidSpawnChild, lock_is_free};

    let temp = tempfile::tempdir()?;
    let gobby = temp.path().join(".gobby");
    std::fs::create_dir(&gobby)?;
    let guard = super::lock(temp.path(), Duration::from_secs(1))
        .map_err(|refusal| anyhow::anyhow!("lock refused: {refusal:?}"))?;
    let child = MidSpawnChild::start()?;
    drop(guard);
    let free = lock_is_free(&gobby.join(".project.json.lock"))?;
    child.finish()?;
    assert!(
        free,
        "the dropped guard's sidecar stayed locked through the child's copy"
    );
    Ok(())
}
