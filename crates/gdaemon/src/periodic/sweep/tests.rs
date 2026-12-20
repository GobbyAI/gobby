//! The test-schema sweep child.
//!
//! A test binary's `current_exe()` is the test harness, so the bounded-child cases run a
//! stand-in (`/bin/sh` that records its pid, then `exec`s `/bin/sleep`) through the same
//! launcher. Virtual deadlines (the 300 s run limit, the 3600 s cadence) run on the paused
//! clock. Process exits are waited for in real time inside a blocking task, which holds the
//! paused clock still meanwhile, so a kill and its reap are judged by the process table.

use std::ffi::OsString;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use gobby_core::write_fence::{EPOCH_ENV, TOKEN_ENV, WriteFence};
use tokio::time::{Instant, sleep};

use super::*;
use crate::lifecycle::worker_handshake::RunnerMode;
use crate::periodic::natives::{NATIVE_STEPS, NativeContext};
use crate::periodic::{AdmissionDeps, DriverHandle, Registry, start};

const SECOND: Duration = Duration::from_secs(1);
const REAL_LIMIT: Duration = Duration::from_secs(5);
/// A synthetic database URL the launcher pins; nothing connects to it.
const DAEMON_DATABASE_URL: &str = "postgresql://sweep-test@127.0.0.1:1/sweep_test";

/// A stand-in sweep that appends its pid to `pids` and then runs `tail`.
fn stand_in(pids: &Path, tail: &str) -> SweepLauncher {
    SweepLauncher {
        program: PathBuf::from("/bin/sh"),
        args: vec![
            OsString::from("-c"),
            OsString::from(format!("echo $$ >> '{}'; {tail}", pids.display())),
        ],
        database_url: DAEMON_DATABASE_URL.to_owned(),
        fence: None,
    }
}

fn recorded(pids: &Path) -> Vec<i32> {
    std::fs::read_to_string(pids)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.trim().parse().ok())
        .collect()
}

/// Whether `pid` is still in the process table. A killed child that was not reaped is a
/// zombie and still answers.
fn in_process_table(pid: i32) -> bool {
    // SAFETY: signal 0 delivers nothing; the pid is a stand-in child this test started.
    unsafe { libc::kill(pid, 0) == 0 }
}

/// Polls `condition` in real time, holding the paused clock still, for at most 5 s.
async fn real_wait(condition: impl Fn() -> bool + Send + 'static) -> bool {
    tokio::task::spawn_blocking(move || {
        let deadline = std::time::Instant::now() + REAL_LIMIT;
        loop {
            if condition() {
                return true;
            }
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    })
    .await
    .unwrap_or(false)
}

/// Runs `work` with the paused clock held still, and returns its output and its real time.
async fn held_still<F: Future>(work: F) -> (F::Output, Duration) {
    let done = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&done);
    let hold = tokio::task::spawn_blocking(move || {
        let deadline = std::time::Instant::now() + 2 * REAL_LIMIT;
        while !flag.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
    });
    let began = std::time::Instant::now();
    let output = work.await;
    let elapsed = began.elapsed();
    done.store(true, Ordering::SeqCst);
    let _ = hold.await;
    (output, elapsed)
}

fn sweep_lease(launcher: SweepLauncher) -> (Arc<Registry>, DriverHandle) {
    let registry = Arc::new(Registry::new(vec![sweep_group()]));
    let _ = registry.bind_native(SWEEP_STEP, Arc::new(SweepStep::new(launcher)));
    let handle = start(
        RunnerMode::Rust,
        Arc::clone(&registry),
        AdmissionDeps { hub: true },
    )
    .expect("Rust mode starts the periodic driver");
    (registry, handle)
}

fn sweep_ok(registry: &Registry) -> Option<bool> {
    registry
        .statuses()
        .group(SWEEP_GROUP)
        .and_then(|status| status.last_result.as_ref().map(|result| result.ok))
}

#[test]
fn sweep_program_is_current_exe_with_the_sweep_argv() {
    let current = std::env::current_exe().expect("the test binary has a path");
    let program = sweep_program().ok();
    assert_eq!(
        program.as_ref(),
        Some(&current),
        "the sweep runs the daemon's own binary"
    );
    assert!(
        program.as_ref().is_some_and(|path| path.is_absolute()),
        "an absolute program is never looked up on PATH"
    );
    let argv = ["schema", "sweep-test-schemas", "--age-hours", "24"].map(OsString::from);
    assert_eq!(
        sweep_args(),
        argv,
        "the sweep CLI with Python's 24 h retention"
    );

    let launcher = SweepLauncher::production(DAEMON_DATABASE_URL, None).ok();
    let command = launcher.as_ref().map(SweepLauncher::command);
    let std_command = command.as_ref().map(tokio::process::Command::as_std);
    assert_eq!(
        std_command.map(|command| PathBuf::from(command.get_program())),
        Some(current),
        "the child command's program is current_exe itself"
    );
    assert_eq!(
        std_command.map(|command| command.get_args().map(OsString::from).collect::<Vec<_>>()),
        Some(argv.to_vec()),
        "the child command carries the sweep argv"
    );
}

#[test]
fn sweep_child_is_pinned_to_the_daemon_database_url_and_drops_the_identity_override() {
    let launcher = SweepLauncher::production(DAEMON_DATABASE_URL, None).ok();
    let command = launcher.as_ref().map(SweepLauncher::command);
    let envs: Vec<(OsString, Option<OsString>)> = command
        .as_ref()
        .map(|command| {
            command
                .as_std()
                .get_envs()
                .map(|(key, value)| (key.to_owned(), value.map(OsString::from)))
                .collect()
        })
        .unwrap_or_default();
    assert!(
        envs.contains(&(
            OsString::from(DATABASE_URL_ENV),
            Some(OsString::from(DAEMON_DATABASE_URL))
        )),
        "the child gets the daemon's own database URL, as Python's caller pins it: {:?}",
        envs.iter().map(|(key, _)| key).collect::<Vec<_>>()
    );
    assert!(
        envs.contains(&(OsString::from(EXPECTED_SCHEMA_IDENTITY_ENV), None)),
        "the expected-identity override is removed, as Python's caller removes it"
    );
}

/// The child's drops run under the lease lifetime's write fence: the launcher hands its
/// epoch and token down, and a launcher with no fence leaves neither to inherit.
#[test]
fn sweep_child_carries_the_lease_fence() {
    let envs = |fence: Option<WriteFence>| -> Vec<(OsString, Option<OsString>)> {
        SweepLauncher::production(DAEMON_DATABASE_URL, fence)
            .map(|launcher| {
                launcher
                    .command()
                    .as_std()
                    .get_envs()
                    .map(|(key, value)| (key.to_owned(), value.map(OsString::from)))
                    .collect()
            })
            .unwrap_or_default()
    };
    let fenced = envs(Some(WriteFence::new("fedcba9876543210", 42)));
    assert!(
        fenced.contains(&(OsString::from(EPOCH_ENV), Some(OsString::from("42")))),
        "the child is handed the lifetime's epoch: {fenced:?}"
    );
    assert!(
        fenced.contains(&(
            OsString::from(TOKEN_ENV),
            Some(OsString::from("fedcba9876543210"))
        )),
        "the child is handed the deployment token"
    );
    let unfenced = envs(None);
    assert!(
        unfenced.contains(&(OsString::from(EPOCH_ENV), None))
            && unfenced.contains(&(OsString::from(TOKEN_ENV), None)),
        "a launcher with no fence removes both, so none is inherited"
    );
}

struct Idle;

impl NativeStep for Idle {
    fn run(&self, _stop: NativeStop) -> NativeFuture {
        Box::pin(async {
            NativeOutcome {
                ok: true,
                error: None,
                next_delay: None,
                count: None,
            }
        })
    }
}

/// A group's ordered steps, each with whether it is a native segment.
fn flattened(spec: &GroupSpec) -> Vec<(String, bool)> {
    spec.segments
        .iter()
        .flat_map(|segment| match segment {
            SegmentSpec::Python { steps } => {
                steps.iter().map(|step| (step.clone(), false)).collect()
            }
            SegmentSpec::Native { step, .. } => vec![(step.clone(), true)],
        })
        .collect()
}

#[test]
fn native_steps_overlay_unique_inventory_steps_at_their_ordinal() {
    let table = crate::periodic::steps::groups();
    let mut keys = std::collections::BTreeSet::new();
    for entry in NATIVE_STEPS {
        let key = (entry.group, entry.step);
        assert!(keys.insert(key), "{key:?} registers once");
        let before = table
            .iter()
            .find(|spec| spec.group == entry.group)
            .map(flattened)
            .unwrap_or_else(|| panic!("{key:?} names a group of the inventory"));
        let ordinal = before
            .iter()
            .position(|(step, _)| step == entry.step)
            .unwrap_or_else(|| panic!("{key:?} names a step of its group"));
        let registry = Registry::new(table.clone());
        assert_eq!(
            registry.bind_native(entry.step, Arc::new(Idle)),
            Ok(()),
            "{key:?} binds onto the inventory"
        );
        let after = registry
            .groups()
            .iter()
            .find(|spec| spec.group == entry.group)
            .map(flattened);
        let mut expected = before;
        expected[ordinal].1 = true;
        assert_eq!(
            after,
            Some(expected),
            "{key:?} reads as native at its ordinal, its siblings unchanged"
        );
    }
}

#[test]
fn sweep_entry_builds_from_native_context() {
    let context = NativeContext {
        database_url: DAEMON_DATABASE_URL,
        home: Path::new("/unused"),
        fence: None,
        family: None,
        native_families: None,
        clock: None,
    };
    let built = NATIVE_STEPS
        .iter()
        .find(|entry| entry.step == SWEEP_STEP)
        .map(|entry| (entry.construct)(&context).is_ok());
    assert_eq!(built, Some(true), "the production sweep step builds");
}

#[tokio::test(start_paused = true)]
async fn sweep_runs_at_startup_then_an_hour_after_each_finish() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    let dir = tempfile::tempdir().expect("tempdir");
    let pids = dir.path().join("pids");
    let (registry, _handle) = sweep_lease(stand_in(&pids, "exit 0"));
    let origin = Instant::now();

    let probe = Arc::clone(&registry);
    let file = pids.clone();
    let first = real_wait(move || recorded(&file).len() == 1 && sweep_ok(&probe) == Some(true));
    assert!(first.await, "the sweep ran once at startup and succeeded");
    assert_eq!(
        origin.elapsed(),
        Duration::ZERO,
        "the first run is at startup"
    );

    sleep(3599 * SECOND).await;
    assert_eq!(
        recorded(&pids).len(),
        1,
        "no second run before the hour is up"
    );
    sleep(2 * SECOND).await;
    let file = pids.clone();
    let second = real_wait(move || recorded(&file).len() == 2);
    assert!(
        second.await,
        "the second run starts an hour after the first finished"
    );
    let pids = recorded(&pids);
    assert!(pids[0] != pids[1], "each run is its own child: {pids:?}");
}

#[tokio::test(start_paused = true)]
async fn sweep_child_is_killed_and_reaped_at_the_run_limit() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    let dir = tempfile::tempdir().expect("tempdir");
    let pids = dir.path().join("pids");
    let (registry, _handle) = sweep_lease(stand_in(&pids, "exec /bin/sleep 1000"));

    let file = pids.clone();
    assert!(
        real_wait(move || recorded(&file).len() == 1).await,
        "the sweep child started"
    );
    let pid = recorded(&pids)[0];
    sleep(299 * SECOND).await;
    assert!(
        in_process_table(pid),
        "the child runs until the 300 s bound"
    );
    sleep(2 * SECOND).await;
    assert!(
        real_wait(move || !in_process_table(pid)).await,
        "the child was killed and reaped at 300 s"
    );
    let probe = Arc::clone(&registry);
    assert!(
        real_wait(move || sweep_ok(&probe) == Some(false)).await,
        "the killed run is a failed iteration"
    );
}

#[tokio::test(start_paused = true)]
async fn lease_replacement_kills_and_reaps_the_child_with_no_overlap() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    let dir = tempfile::tempdir().expect("tempdir");
    let pids = dir.path().join("pids");
    let (_old_registry, old) = sweep_lease(stand_in(&pids, "exec /bin/sleep 1000"));
    let file = pids.clone();
    assert!(
        real_wait(move || recorded(&file).len() == 1).await,
        "the first lease's sweep child started"
    );
    let first = recorded(&pids)[0];

    let ((), real) = held_still(old.lease_lost()).await;
    assert!(real < REAL_LIMIT, "lease loss joined in {real:?}");
    assert!(
        !in_process_table(first),
        "the old child is killed and reaped before the join ends"
    );

    let (_new_registry, new) = sweep_lease(stand_in(&pids, "exec /bin/sleep 1000"));
    let file = pids.clone();
    assert!(
        real_wait(move || recorded(&file).len() == 2).await,
        "the next lease runs its own sweep"
    );
    sleep(10 * SECOND).await;
    assert_eq!(
        recorded(&pids).len(),
        2,
        "the lost lease starts no second sweep"
    );
    let second = recorded(&pids)[1];
    assert!(
        second != first && !in_process_table(first),
        "the two sweeps never overlap"
    );

    let ((), real) = held_still(new.lease_lost()).await;
    assert!(real < REAL_LIMIT, "lease loss joined in {real:?}");
    assert!(!in_process_table(second), "the second child is reaped too");
}

#[tokio::test(start_paused = true)]
async fn teardown_with_a_blocked_child_is_bounded() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    let dir = tempfile::tempdir().expect("tempdir");
    let pids = dir.path().join("pids");
    let (_registry, handle) = sweep_lease(stand_in(&pids, "exec /bin/sleep 1000"));
    let file = pids.clone();
    assert!(
        real_wait(move || recorded(&file).len() == 1).await,
        "the sweep child started"
    );
    let pid = recorded(&pids)[0];

    let began = Instant::now();
    let ((), real) = held_still(handle.drain()).await;
    assert!(real < REAL_LIMIT, "drain joined in {real:?} of real time");
    assert!(
        began.elapsed() <= 35 * SECOND,
        "drain stayed in its 35 s bound"
    );
    assert!(
        !in_process_table(pid),
        "the blocked child is killed and reaped at drain"
    );
}
