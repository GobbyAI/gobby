//! The end of the process after a committed stop: a lifecycle that never ends, and a blocking
//! thread that never returns, hold it no longer than the stop's teardown end.
//!
//! The two process tests re-execute this test binary. Each role is a plain test that builds its
//! own runtime, as serve does, so the runtime's end is the one under test.

use std::process::ExitStatus;

use tokio::runtime::{Builder, Runtime};
use tokio::time::timeout;

use super::*;
use crate::lifecycle::stop::budget::{ESCALATION, TEARDOWN_END};
use crate::serve::ending::{by_teardown, end_runtime};

/// Name each role's directory. Only this file reads them.
const HANGING_ROLE_DIR: &str = "R6_HANGING_LIFECYCLE_CHILD";
const BLOCKED_ROLE_DIR: &str = "R6_BLOCKED_WRITER_CHILD";

/// When the parent ends a child that outlived its stop, from t0.
const PARENT_KILL: Duration = Duration::from_secs(40);

/// How far the hanging role's stop is back-dated.
const BACKDATED: Duration = Duration::from_secs(30);

fn role_dir(name: &str) -> Option<PathBuf> {
    std::env::var_os(name).map(PathBuf::from)
}

fn serve_runtime() -> Runtime {
    Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("the role's runtime")
}

/// Publishes the stop's t0 to the parent in one rename.
fn report_t0(dir: &Path, ms: u64) {
    let staged = dir.join("t0.staged");
    std::fs::write(&staged, ms.to_string()).expect("t0 is staged");
    std::fs::rename(staged, dir.join("t0")).expect("t0 is reported");
}

/// How one role ended: its status, None when the parent had to kill it, and when, from t0.
struct RoleEnd {
    status: Option<ExitStatus>,
    after: Duration,
}

/// Runs `role` in `dir` and waits for its exit, killing it at `PARENT_KILL`.
async fn run_role(role: &str, variable: &str, dir: &Path) -> RoleEnd {
    let (_, module) = module_path!().split_once("::").expect("a module path");
    let mut child = tokio::process::Command::new(std::env::current_exe().expect("the test binary"))
        .args([&format!("{module}::{role}"), "--exact", "--nocapture"])
        .env(variable, dir)
        .stdout(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("the role starts");
    let reported = dir.join("t0");
    let started = wait_until(SPAWN_WAIT, || {
        reported.exists() || child.try_wait().is_ok_and(|status| status.is_some())
    })
    .await;
    assert!(
        started && reported.exists(),
        "the role committed its stop: {:?}",
        child.try_wait()
    );
    let t0: u64 = std::fs::read_to_string(reported)
        .expect("t0 reads")
        .parse()
        .expect("t0 is a millisecond");
    let since = || Duration::from_millis(wall_ms().saturating_sub(t0));
    let left = PARENT_KILL.saturating_sub(since());
    match timeout(left, child.wait()).await {
        Ok(status) => RoleEnd {
            after: since(),
            status: Some(status.expect("the role is waited for")),
        },
        Err(_) => {
            let after = since();
            child.kill().await.expect("the role is killed");
            RoleEnd {
                status: None,
                after,
            }
        }
    }
}

/// A lifecycle that never ends, under a stop committed while serve waits for it.
#[test]
fn hanging_lifecycle_role() {
    let Some(dir) = role_dir(HANGING_ROLE_DIR) else {
        return;
    };
    let lines = logs();
    let runtime = serve_runtime();
    let (control, _requests) = StopControl::new();
    let result: anyhow::Result<()> = runtime.block_on(by_teardown(Some(&control), async {
        let lifecycle = tokio::spawn(std::future::pending::<anyhow::Result<()>>());
        // test-quality: allow SLEEP_IN_TEST -- The stop commits after the wait began.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let backdated = u64::try_from(BACKDATED.as_millis()).expect("the millisecond fits");
        let ms = wall_ms() - backdated;
        let reservation = control
            .begin(Instant::now() - BACKDATED)
            .expect("the idle control reserves");
        assert!(reservation.hand_off(signal_request()).is_ok());
        report_t0(&dir, ms);
        lifecycle.await?
    }));
    end_runtime(runtime, Some(&control));
    let logged = lines
        .daemon(tracing::Level::ERROR)
        .into_iter()
        .any(|line| line.message.starts_with("stop exceeded its budget"));
    std::fs::write(dir.join("logged"), logged.to_string()).expect("the log is reported");
    // As main ends: an error is status 1.
    std::process::exit(i32::from(result.is_err()));
}

#[tokio::test]
async fn hanging_lifecycle_exits_one_at_teardown() {
    let dir = tempfile::tempdir().expect("the role's directory");
    let end = run_role("hanging_lifecycle_role", HANGING_ROLE_DIR, dir.path()).await;
    assert_eq!(
        end.status.and_then(|status| status.code()),
        Some(1),
        "the hung stop exits 1: {:?} after {:?}",
        end.status,
        end.after
    );
    assert!(
        end.after >= TEARDOWN_END && end.after <= ESCALATION,
        "the hung stop ended at its teardown: {:?}",
        end.after
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("logged")).ok(),
        Some("true".to_owned()),
        "the overrun is logged"
    );
}

/// A worker's restart whose marker writer never leaves its renames.
#[test]
fn blocked_writer_role() {
    let Some(dir) = role_dir(BLOCKED_ROLE_DIR) else {
        return;
    };
    let home = dir.join("home");
    std::fs::create_dir(&home).expect("the role's home");
    let runtime = serve_runtime();
    let mut stop = None;
    let result: anyhow::Result<SupervisorExit> = runtime.block_on(async {
        let script = json!({ "periodic_groups": [FREE_A, FREE_B] });
        let mut supervisor =
            stop_supervisor(&home, &script).with_marker_publish(TestPublish::new(Write::HoldLock));
        let control = supervisor.stop_control();
        stop = Some(control.clone());
        let ops = supervisor.worker_ops();
        let (_shutdown, signalled) = watch::channel(false);
        let lifecycle = tokio::spawn(async move { supervisor.run(signalled).await });
        by_teardown(Some(&control), async {
            anyhow::ensure!(attached(&ops, &home).await, "generation 1 attached");
            let committed = commit(&control, http_restart(false));
            report_t0(&dir, committed.ms);
            lifecycle.await?
        })
        .await
    });
    end_runtime(runtime, stop.as_ref());
    assert_eq!(result.expect("a clean end"), SupervisorExit::Stopped);
}

#[tokio::test]
async fn blocked_task_at_exit_does_not_hold_the_os_process() {
    let dir = tempfile::tempdir().expect("the role's directory");
    let end = run_role("blocked_writer_role", BLOCKED_ROLE_DIR, dir.path()).await;
    let home = dir.path().join("home");
    assert!(
        end.status.is_some_and(|status| status.success()),
        "the process exits past its blocked writer: {:?} after {:?}",
        end.status,
        end.after
    );
    assert!(
        end.after <= ESCALATION,
        "the process exited inside the CLI's escalation: {:?}",
        end.after
    );
    assert!(sigterm_of(&home, 1).is_some(), "the worker was stopped");
    assert!(
        spawn_ops(&home, 2).is_empty(),
        "a stop with its marker pending does not respawn"
    );
    assert_eq!(
        marker_files(&home),
        [None, None],
        "nothing reached either marker path"
    );
}

/// Passes at red. Python mode has no stop control, and a Rust stop that never committed, or
/// whose restart finished, sets no end: each wait and each runtime end runs to its own.
#[test]
fn python_mode_lifecycle_await_unbounded_as_today() {
    let paused = Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .expect("a paused runtime");
    let (uncommitted, _requests) = StopControl::new();
    let (restarted, mut requests) = StopControl::new();
    paused.block_on(async {
        for stop in [None, Some(&uncommitted), Some(&restarted)] {
            if stop.is_some_and(|stop| std::ptr::eq(stop, &restarted)) {
                commit(&restarted, http_restart(false));
                requests.finish_generation();
            }
            let served = by_teardown(stop, async {
                // test-quality: allow SLEEP_IN_TEST -- A paused clock: four stops' whole budget.
                tokio::time::sleep(TEARDOWN_END * 4).await;
                Ok(7)
            });
            assert_eq!(served.await.ok(), Some(7));
        }
    });
    for stop in [None, Some(&uncommitted), Some(&restarted)] {
        let runtime = serve_runtime();
        let finished = Arc::new(AtomicBool::new(false));
        let (entered, started) = std::sync::mpsc::channel();
        let seen = Arc::clone(&finished);
        runtime.spawn_blocking(move || {
            entered.send(()).expect("the test waits for the task");
            std::thread::sleep(Duration::from_secs(1));
            seen.store(true, Ordering::SeqCst);
        });
        started.recv().expect("the blocking task starts");
        end_runtime(runtime, stop);
        assert!(
            finished.load(Ordering::SeqCst),
            "the runtime's end waited for the started blocking task"
        );
    }
}
