//! Windows graceful teardown: a tree with a console group of its own gets `CTRL_BREAK_EVENT`
//! before its job is forced, and a tree without a console gets no break anywhere and is forced
//! after the same grace. The fixture's `--ctrl-log` mode logs a break and ignores it. The
//! consoleless owner is this test binary re-entered through the ignored `windows_owner_process`
//! test with `DETACHED_PROCESS`.
//!
//! Type-checked only on the macOS gate (operator ruling 31); both runtime legs are recorded
//! unrun.

use std::ffi::OsString;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
use windows_sys::Win32::System::Threading::{
    DETACHED_PROCESS, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    WaitForSingleObject,
};

use super::adapter::windows::{ChildSpec, OwnedChild, OwnerLoss, StdioSpec, StopLadder, Watchdog};
use super::fixture;

const OWNER_DIR: &str = "GOBBY_TEST_CHILD_OWNER_DIR";
const READY_LIMIT: Duration = Duration::from_secs(15);
const GONE_LIMIT: Duration = Duration::from_secs(2);
/// The cooperative stage's grace.
const GRACE: Duration = Duration::from_secs(3);
/// How long a forced job has to be gone.
const SETTLE: Duration = Duration::from_secs(2);
/// One fixture beat (20 ms) plus scheduling slack.
const BEAT_SLACK_MS: u128 = 100;

fn ladder() -> StopLadder {
    StopLadder::graceful(GRACE, SETTLE)
}

fn ctrl_log(dir: &Path) -> ChildSpec<'static> {
    let args: [OsString; 2] = ["--ctrl-log".into(), dir.as_os_str().to_owned()];
    ChildSpec::new(fixture(), dir)
        .args(args)
        .stop(ladder())
        .stdout(StdioSpec::Null)
        .stderr(StdioSpec::Null)
}

fn reap_tree() -> OwnerLoss {
    OwnerLoss::ReapTree {
        watchdog: Watchdog::new(fixture()),
    }
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis())
        .unwrap_or(0)
}

fn within(limit: Duration, mut check: impl FnMut() -> bool) -> bool {
    let started = Instant::now();
    loop {
        if check() {
            return true;
        }
        if started.elapsed() >= limit {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn stamps(dir: &Path, name: &str) -> Vec<u128> {
    std::fs::read_to_string(dir.join(name))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.trim().parse().ok())
        .collect()
}

fn pid(dir: &Path, name: &str) -> u32 {
    std::fs::read_to_string(dir.join(name))
        .ok()
        .and_then(|text| text.trim().parse().ok())
        .unwrap_or_else(|| panic!("the fixture never reported {name}"))
}

fn ready(dir: &Path) {
    assert!(
        within(READY_LIMIT, || dir.join("ready").exists()),
        "the fixture never became ready"
    );
}

/// Whether process `pid` has exited, or no longer exists.
fn gone(pid: u32) -> bool {
    // SAFETY: the handle is checked for null and closed after one zero-timeout wait.
    unsafe {
        let process = OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            pid,
        );
        if process.is_null() {
            return true;
        }
        let exited = WaitForSingleObject(process, 0) == WAIT_OBJECT_0;
        CloseHandle(process);
        exited
    }
}

/// Asserts the provider was forced no earlier than `GRACE` after `asked`.
fn assert_full_grace(dir: &Path, asked: u128) {
    let last_beat = stamps(dir, "beat.log")
        .last()
        .copied()
        .expect("the provider beat");
    assert!(
        last_beat + BEAT_SLACK_MS >= asked + GRACE.as_millis(),
        "the tree was forced {} ms after the stop began, before its {} ms grace",
        last_beat.saturating_sub(asked),
        GRACE.as_millis()
    );
}

#[tokio::test]
async fn windows_graceful_break_then_job_force() {
    let reports = tempfile::tempdir().expect("reports directory");
    let dir = reports.path();
    let mut child = OwnedChild::spawn(ctrl_log(dir), reap_tree())
        .await
        .expect("the console provider launches");
    ready(dir);
    let leader = pid(dir, "leader.pid");
    let grandchild = pid(dir, "grandchild.pid");
    child
        .stop(ladder())
        .await
        .expect("the forced tree is confirmed gone");
    let broken = stamps(dir, "break.log");
    assert!(
        !broken.is_empty(),
        "no CTRL_BREAK_EVENT reached the tree's console group before the force"
    );
    assert_full_grace(dir, broken[0]);
    assert!(
        within(GONE_LIMIT, || gone(leader) && gone(grandchild)),
        "the tree outlived its job's force"
    );
}

#[tokio::test]
#[ignore = "re-entered without a console by windows_consoleless_skips_break_and_stops_the_job"]
async fn windows_owner_process() {
    let Some(dir) = std::env::var_os(OWNER_DIR) else {
        return;
    };
    let dir = Path::new(&dir);
    let mut child = OwnedChild::spawn(ctrl_log(dir), reap_tree())
        .await
        .expect("the consoleless provider launches");
    ready(dir);
    std::fs::write(dir.join("asked"), now_ms().to_string()).expect("record the stop");
    let stopped = child.stop(ladder()).await;
    std::fs::write(
        dir.join("stopped"),
        if stopped.is_ok() { "ok" } else { "failed" },
    )
    .expect("record the stop's result");
}

#[tokio::test]
async fn windows_consoleless_skips_break_and_stops_the_job() {
    // A break-logging sibling in this test's own console group catches a wrong-group broadcast.
    let control_reports = tempfile::tempdir().expect("control directory");
    let mut control = Command::new(fixture())
        .args([
            OsString::from("--ctrl-log"),
            control_reports.path().as_os_str().to_owned(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("the control starts");
    ready(control_reports.path());

    let reports = tempfile::tempdir().expect("reports directory");
    let dir = reports.path();
    let mut owner = Command::new(std::env::current_exe().expect("this test binary"))
        .args([
            "windows_teardown::windows_owner_process",
            "--exact",
            "--ignored",
            "--nocapture",
        ])
        .env(OWNER_DIR, dir)
        .creation_flags(DETACHED_PROCESS)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("the consoleless owner starts");
    let finished = within(READY_LIMIT + GRACE + SETTLE + GONE_LIMIT, || {
        dir.join("stopped").exists()
    });
    let _ = owner.kill();
    let _ = owner.wait();
    let control_broken = stamps(control_reports.path(), "break.log");
    let _ = control.kill();
    let _ = control.wait();

    assert!(finished, "the consoleless owner never finished its stop");
    assert!(
        stamps(dir, "break.log").is_empty(),
        "a tree without a console was sent CTRL_BREAK_EVENT"
    );
    assert!(
        control_broken.is_empty(),
        "the consoleless stop broadcast a break into the owner's console group"
    );
    let asked = stamps(dir, "asked")[0];
    assert_full_grace(dir, asked);
    assert_eq!(
        std::fs::read_to_string(dir.join("stopped")).ok().as_deref(),
        Some("ok"),
        "the consoleless tree's job force was not confirmed"
    );
    let grandchild = pid(dir, "grandchild.pid");
    assert!(
        within(GONE_LIMIT, || gone(grandchild)),
        "the consoleless tree's grandchild outlived its job's force"
    );
}
