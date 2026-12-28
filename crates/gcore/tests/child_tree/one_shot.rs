//! One-shot launch, capture and stop policy. Every fixture reports through files in its own
//! temporary directory; a guard force-stops any reported fixture process the run left behind,
//! and each absent-event assertion is paired with a control that shows the event is observable.
//! Timing is asserted only as lower bounds.

use std::ffi::OsString;
use std::io::ErrorKind;
use std::panic::AssertUnwindSafe;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::adapter::{
    CancelSignal, Capture, ChildError, ChildSpec, Cleanup, LeaderExit, RunOutcome, RunSpec,
    StopLadder, run, run_blocking,
};
use super::fixture;
use gobby_core::child::run_with_checked_stdin;

pub(super) const READY_LIMIT: Duration = Duration::from_secs(15);

fn large_input_spec(dir: &Path, script: &str) -> RunSpec<'static> {
    let mut launch = spec(
        ChildSpec::new("/bin/sh", dir).args(["-c", script]),
        Capture::Uncapped,
        Capture::Uncapped,
        LeaderExit::AwaitEof,
    );
    launch.stdin = Some(vec![b'x'; 2 * 1024 * 1024]);
    launch
}

#[tokio::test]
async fn checked_stdin_reports_early_success_without_input_delivery() {
    let dir = tempfile::tempdir().expect("private working directory");
    let launch = large_input_spec(dir.path(), "printf ready");
    let outcome =
        run_with_checked_stdin(launch, Instant::now() + READY_LIMIT, CancelSignal::new()).await;
    assert!(matches!(outcome, Err(ErrorKind::BrokenPipe)));
}

#[tokio::test]
async fn checked_stdin_delivers_all_input_and_eof() {
    let dir = tempfile::tempdir().expect("private working directory");
    let launch = large_input_spec(dir.path(), "exec /bin/cat");
    let outcome =
        run_with_checked_stdin(launch, Instant::now() + READY_LIMIT, CancelSignal::new()).await;
    assert!(
        matches!(outcome, Ok(RunOutcome::Exited { code: 0, capture, .. })
        if capture.stdout.len() == 2 * 1024 * 1024 && capture.stdout.iter().all(|&byte| byte == b'x'))
    );
}

#[tokio::test]
async fn checked_stdin_does_not_wait_for_a_descendant_holding_the_read_end() {
    let dir = tempfile::tempdir().expect("private working directory");
    let launch = large_input_spec(
        dir.path(),
        "exec 3<&0; /bin/sleep 30 <&3 >/dev/null 2>&1 & exit 0",
    );
    let outcome = tokio::time::timeout(
        Duration::from_secs(8),
        run_with_checked_stdin(
            launch,
            Instant::now() + Duration::from_secs(2),
            CancelSignal::new(),
        ),
    )
    .await
    .expect("the read end cannot delay the caller beyond its deadline and cleanup");
    assert!(matches!(
        outcome,
        Err(ErrorKind::BrokenPipe) | Ok(RunOutcome::TimedOut { .. })
    ));
}

#[tokio::test]
async fn unchecked_stdin_preserves_the_child_exit() {
    let dir = tempfile::tempdir().expect("private working directory");
    let launch = large_input_spec(dir.path(), "printf ready");
    let outcome = run(launch, Instant::now() + READY_LIMIT, CancelSignal::new()).await;
    assert!(
        matches!(outcome, RunOutcome::Exited { code: 0, capture, .. } if capture.stdout == b"ready")
    );
}
pub(super) const GONE_LIMIT: Duration = Duration::from_secs(2);
pub(super) const REAP_BUDGET: Duration = Duration::from_secs(1);
const FAR: Duration = Duration::from_secs(60);

/// The fixture's report directory. Dropping it force-stops every reported fixture process
/// that is still alive, so a failing assertion never leaks a tree.
pub(super) struct Reports(tempfile::TempDir);

impl Reports {
    pub(super) fn new() -> Self {
        Self(tempfile::tempdir().expect("report directory"))
    }

    pub(super) fn path(&self) -> &Path {
        self.0.path()
    }

    pub(super) fn arg(&self) -> OsString {
        self.path().as_os_str().to_owned()
    }

    pub(super) fn read(&self, name: &str) -> Option<String> {
        std::fs::read_to_string(self.path().join(name)).ok()
    }

    pub(super) fn stamps(&self, name: &str) -> Vec<u128> {
        self.read(name)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| line.parse().ok())
            .collect()
    }

    pub(super) fn last_beat_with_slack(&self, window: Duration) -> (u128, u128) {
        let beats = self.stamps("beat.log");
        let last = *beats.last().expect("the fixture never beat");
        let interval = beats
            .windows(2)
            .map(|pair| pair[1].saturating_sub(pair[0]))
            .max()
            .expect("the fixture never completed a beat interval");
        // TERM can arrive between two beats and the final beat can precede force by
        // another interval. Always require evidence for at least half the window.
        let slack = interval.saturating_mul(2).min(window.as_millis() / 2);
        (last, slack)
    }

    pub(super) fn pid(&self, name: &str) -> i32 {
        let path = self.path().join(name);
        assert!(
            within(READY_LIMIT, || path.exists()),
            "the fixture never reported {name}"
        );
        self.read(name)
            .and_then(|text| text.trim().parse().ok())
            .expect("a reported pid")
    }

    pub(super) async fn ready(&self) {
        let started = Instant::now();
        while !self.path().join("ready").exists() {
            assert!(
                started.elapsed() < READY_LIMIT,
                "the fixture never became ready"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

impl Drop for Reports {
    fn drop(&mut self) {
        for name in ["leader.pid", "grandchild.pid", "escapee.pid"] {
            let Some(pid) = self.read(name).and_then(|text| text.trim().parse().ok()) else {
                continue;
            };
            if alive(pid) && is_fixture(pid) {
                // SAFETY: the PID was reported by this test's fixture and still runs the fixture.
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                }
            }
        }
    }
}

/// A fixture the run must never touch, in the test's own process group.
struct Sibling(Child);

impl Sibling {
    fn start() -> Self {
        let child = Command::new(fixture())
            .arg("--sleep")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("sibling starts");
        Self(child)
    }

    fn assert_alive(&mut self) {
        assert!(
            matches!(self.0.try_wait(), Ok(None)),
            "the run stopped a foreign sibling"
        );
    }
}

impl Drop for Sibling {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Restores the test process's SIGXFSZ disposition on drop.
struct SigxfszIgnored(libc::sigaction);

impl SigxfszIgnored {
    fn new() -> Self {
        // SAFETY: both structs are fully initialized; only SIGXFSZ's disposition changes.
        unsafe {
            let mut ignore: libc::sigaction = std::mem::zeroed();
            ignore.sa_sigaction = libc::SIG_IGN;
            let mut previous: libc::sigaction = std::mem::zeroed();
            assert_eq!(libc::sigaction(libc::SIGXFSZ, &ignore, &mut previous), 0);
            let mut current: libc::sigaction = std::mem::zeroed();
            assert_eq!(
                libc::sigaction(libc::SIGXFSZ, std::ptr::null(), &mut current),
                0
            );
            assert_eq!(
                current.sa_sigaction,
                libc::SIG_IGN,
                "SIGXFSZ was not ignored"
            );
            Self(previous)
        }
    }
}

impl Drop for SigxfszIgnored {
    fn drop(&mut self) {
        // SAFETY: restores the disposition read in `new`.
        unsafe {
            libc::sigaction(libc::SIGXFSZ, &self.0, std::ptr::null_mut());
        }
    }
}

pub(super) fn within(limit: Duration, mut check: impl FnMut() -> bool) -> bool {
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

pub(super) fn ps_field(pid: i32, field: &str) -> Option<String> {
    let output = Command::new("ps")
        .args(["-o", &format!("{field}="), "-p", &pid.to_string()])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!text.is_empty()).then_some(text)
}

/// Whether `pid` runs and is not a zombie.
pub(super) fn alive(pid: i32) -> bool {
    // SAFETY: signal zero only probes for existence.
    let exists = unsafe { libc::kill(pid, 0) == 0 };
    exists && ps_field(pid, "stat").is_some_and(|stat| !stat.starts_with('Z'))
}

fn is_fixture(pid: i32) -> bool {
    ps_field(pid, "comm").is_some_and(|name| name.contains("child_tree_fix"))
}

/// Whether this process's child `pid` has been reaped: neither running nor a zombie.
pub(super) fn reaped(pid: i32) -> bool {
    // SAFETY: WNOWAIT leaves any zombie in place; `info` is a valid out-parameter.
    unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        let id = libc::id_t::try_from(pid).expect("positive pid");
        let flags = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
        libc::waitid(libc::P_PID, id, &mut info, flags) == -1
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD)
    }
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock after epoch")
        .as_millis()
}

fn child<const N: usize>(reports: &Reports, args: [OsString; N]) -> ChildSpec<'static> {
    ChildSpec::new(fixture(), reports.path()).args(args)
}

fn spec(
    child: ChildSpec<'static>,
    stdout: Capture,
    stderr: Capture,
    exit: LeaderExit,
) -> RunSpec<'static> {
    RunSpec {
        child,
        stdin: None,
        stdout,
        stderr,
        leader_exit: exit,
    }
}

fn pattern(range: std::ops::Range<usize>, stderr: bool) -> Vec<u8> {
    let step = if stderr { 7 } else { 1 };
    range.map(|index| ((index * step) % 251) as u8).collect()
}

/// A short, byte-free description of an outcome for assertion messages.
fn describe(outcome: &RunOutcome) -> String {
    let sizes = |capture: &super::adapter::Captured| {
        format!(
            "out {}/{} err {}/{} io {:?}",
            capture.stdout.len(),
            capture.stdout_total,
            capture.stderr.len(),
            capture.stderr_total,
            capture.io
        )
    };
    match outcome {
        RunOutcome::Exited {
            code,
            capture,
            cleanup,
        } => {
            format!("Exited({code}, {}, {cleanup:?})", sizes(capture))
        }
        RunOutcome::Signaled {
            signal,
            capture,
            cleanup,
        } => {
            format!("Signaled({signal}, {}, {cleanup:?})", sizes(capture))
        }
        RunOutcome::TimedOut { capture, cleanup } => {
            format!("TimedOut({}, {cleanup:?})", sizes(capture))
        }
        RunOutcome::Cancelled { capture, cleanup } => {
            format!("Cancelled({}, {cleanup:?})", sizes(capture))
        }
        RunOutcome::StageUnmet {
            cause,
            capture,
            cleanup,
        } => format!("StageUnmet({cause:?}, {}, {cleanup:?})", sizes(capture)),
        RunOutcome::SpawnFailed(error) => format!("SpawnFailed({error:?})"),
    }
}

fn tree_spec(reports: &Reports, bytes: &str) -> RunSpec<'static> {
    let child = child(reports, ["--tree".into(), reports.arg(), bytes.into()])
        .stop(StopLadder::force_at_deadline(REAP_BUDGET));
    spec(
        child,
        Capture::Head(1000),
        Capture::Tail(1000),
        LeaderExit::AwaitEof,
    )
}

/// The kept capture is within the cap, the totals count every byte, and the owned tree is gone
/// while the foreign sibling lives.
fn assert_capped_tree_stop(
    reports: &Reports,
    capture: &super::adapter::Captured,
    cleanup: Cleanup,
    sibling: &mut Sibling,
) {
    assert!(
        reports.read("ready").is_some(),
        "the tree never became ready"
    );
    assert_eq!(
        capture.stdout,
        vec![b'o'; 1000],
        "stdout was not kept to its 1,000-byte head"
    );
    assert_eq!(
        capture.stderr,
        vec![b'e'; 1000],
        "stderr was not kept to its 1,000-byte tail"
    );
    assert_eq!(
        (capture.stdout_total, capture.stderr_total),
        (100_000, 100_000)
    );
    assert_eq!(cleanup, Cleanup::Confirmed);
    assert!(
        reaped(reports.pid("leader.pid")),
        "the leader was not reaped"
    );
    let grandchild = reports.pid("grandchild.pid");
    assert!(
        within(GONE_LIMIT, || !alive(grandchild)),
        "the grandchild outlived the run"
    );
    sibling.assert_alive();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deadline_reaps_tree_and_keeps_capped_output() {
    let reports = Reports::new();
    let mut sibling = Sibling::start();
    let deadline = Instant::now() + Duration::from_secs(4);
    let outcome = run(tree_spec(&reports, "100000"), deadline, CancelSignal::new()).await;
    let summary = describe(&outcome);
    let RunOutcome::TimedOut { capture, cleanup } = outcome else {
        panic!("expected TimedOut, got {summary}");
    };
    assert_capped_tree_stop(&reports, &capture, cleanup, &mut sibling);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_cancel_reaps_tree_with_cancelled_outcome() {
    let reports = Reports::new();
    let mut sibling = Sibling::start();
    let cancel = CancelSignal::new();
    let (outcome, ()) = tokio::join!(
        run(
            tree_spec(&reports, "100000"),
            Instant::now() + FAR,
            cancel.clone()
        ),
        async {
            reports.ready().await;
            cancel.cancel();
        }
    );
    let summary = describe(&outcome);
    let RunOutcome::Cancelled { capture, cleanup } = outcome else {
        panic!("expected Cancelled, got {summary}");
    };
    assert_capped_tree_stop(&reports, &capture, cleanup, &mut sibling);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropping_run_reaps_without_a_zombie() {
    let reports = Reports::new();
    let mut sibling = Sibling::start();
    let finished = tokio::select! {
        outcome = run(tree_spec(&reports, "1000"), Instant::now() + FAR, CancelSignal::new()) => {
            Some(describe(&outcome))
        }
        () = reports.ready() => None,
    };
    assert_eq!(finished, None, "the run ended before it was dropped");
    let leader = reports.pid("leader.pid");
    let grandchild = reports.pid("grandchild.pid");
    assert!(
        within(Duration::from_secs(5), || reaped(leader)),
        "the dropped run left its leader running or unreaped"
    );
    assert!(
        within(GONE_LIMIT, || !alive(grandchild)),
        "the grandchild outlived the dropped run"
    );
    sibling.assert_alive();
}

fn term_spec(reports: &Reports, mode: &str, ladder: StopLadder) -> RunSpec<'static> {
    let child = child(reports, ["--term-log".into(), reports.arg(), mode.into()]).stop(ladder);
    spec(
        child,
        Capture::Uncapped,
        Capture::Uncapped,
        LeaderExit::AwaitEof,
    )
}

/// Control: a ladder that sends TERM is observed by the fixture, so an absent `term.log`
/// means no TERM was sent.
async fn assert_term_is_observable() {
    let reports = Reports::new();
    let ladder = StopLadder::graceful(Duration::from_secs(2), REAP_BUDGET);
    let deadline = Instant::now() + Duration::from_millis(1500);
    let outcome = run(
        term_spec(&reports, "exit", ladder),
        deadline,
        CancelSignal::new(),
    )
    .await;
    assert!(
        reports.read("ready").is_some(),
        "the control fixture never became ready"
    );
    assert!(
        reports.read("term.log").is_some(),
        "control: a graceful ladder sent no TERM the fixture could observe ({})",
        describe(&outcome)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn term_ignorer_gets_full_grace() {
    let reports = Reports::new();
    let grace = Duration::from_secs(1);
    let ladder = StopLadder::graceful(grace, REAP_BUDGET);
    let started = Instant::now();
    let deadline = started + Duration::from_millis(1500);
    let outcome = run(
        term_spec(&reports, "ignore", ladder),
        deadline,
        CancelSignal::new(),
    )
    .await;
    let elapsed = started.elapsed();
    assert!(
        matches!(outcome, RunOutcome::TimedOut { .. }),
        "expected TimedOut, got {}",
        describe(&outcome)
    );
    let term = *reports
        .stamps("term.log")
        .first()
        .expect("the stop ladder never sent TERM");
    let (last_beat, slack) = reports.last_beat_with_slack(grace);
    assert!(
        last_beat.saturating_sub(term) >= grace.as_millis() - slack,
        "the TERM ignorer was forced {} ms after TERM, inside its 1 s grace",
        last_beat.saturating_sub(term)
    );
    assert!(
        elapsed >= Duration::from_millis(2400),
        "the run returned before deadline plus grace"
    );
    assert!(
        reaped(reports.pid("leader.pid")),
        "the leader was not reaped"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn immediate_force_sends_no_term() {
    assert_term_is_observable().await;
    let reports = Reports::new();
    let ladder = StopLadder::immediate_force(REAP_BUDGET);
    let deadline = Instant::now() + Duration::from_millis(1500);
    let outcome = run(
        term_spec(&reports, "exit", ladder),
        deadline,
        CancelSignal::new(),
    )
    .await;
    assert!(
        matches!(outcome, RunOutcome::TimedOut { .. }),
        "expected TimedOut, got {}",
        describe(&outcome)
    );
    assert!(
        !reports.stamps("beat.log").is_empty(),
        "the fixture never ran"
    );
    assert_eq!(reports.read("term.log"), None, "immediate force sent TERM");
    assert!(
        reaped(reports.pid("leader.pid")),
        "the leader was not reaped"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn force_at_deadline_does_not_signal_early() {
    assert_term_is_observable().await;
    let reports = Reports::new();
    let ladder = StopLadder::force_at_deadline(REAP_BUDGET);
    let timeout = Duration::from_millis(1500);
    let started = Instant::now();
    let deadline_ms = now_ms() + timeout.as_millis();
    let deadline = started + timeout;
    let outcome = run(
        term_spec(&reports, "exit", ladder),
        deadline,
        CancelSignal::new(),
    )
    .await;
    assert!(
        started.elapsed() >= timeout,
        "the run returned before its deadline"
    );
    assert!(
        matches!(outcome, RunOutcome::TimedOut { .. }),
        "expected TimedOut, got {}",
        describe(&outcome)
    );
    assert_eq!(
        reports.read("term.log"),
        None,
        "force at deadline sent TERM"
    );
    let (last_beat, slack) = reports.last_beat_with_slack(timeout);
    assert!(
        last_beat >= deadline_ms.saturating_sub(slack),
        "the fixture stopped beating {} ms before the deadline",
        deadline_ms.saturating_sub(last_beat)
    );
}

fn overfill_spec(reports: &Reports, bytes: &str, code: &str) -> RunSpec<'static> {
    let child = child(reports, ["--overfill".into(), bytes.into(), code.into()]);
    spec(
        child,
        Capture::Uncapped,
        Capture::Uncapped,
        LeaderExit::AwaitEof,
    )
}

fn assert_exited_with_pattern(outcome: RunOutcome, code: i32, bytes: usize) {
    let summary = describe(&outcome);
    let RunOutcome::Exited {
        code: actual,
        capture,
        cleanup,
    } = outcome
    else {
        panic!("expected Exited({code}), got {summary}");
    };
    assert_eq!(actual, code);
    assert_eq!(capture.stdout, pattern(0..bytes, false));
    assert_eq!(capture.stderr, pattern(0..bytes, true));
    assert_eq!(cleanup, Cleanup::Confirmed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_blocking_inside_runtime_worker_returns_outcome() {
    let reports = Reports::new();
    let deadline = Instant::now() + FAR;
    let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
        run_blocking(overfill_spec(&reports, "4096", "3"), deadline)
    }));
    let outcome = result.unwrap_or_else(|_| panic!("run_blocking panicked on a runtime worker"));
    assert_exited_with_pattern(outcome, 3, 4096);
}

/// The outcomes `run_blocking` returns outside any runtime, each also driven through `run`.
#[test]
fn blocking_run_returns_the_same_outcomes() {
    let reports = Reports::new();
    let sleeper = |reports: &Reports| {
        let child =
            child(reports, ["--sleep".into()]).stop(StopLadder::force_at_deadline(REAP_BUDGET));
        spec(
            child,
            Capture::Uncapped,
            Capture::Uncapped,
            LeaderExit::AwaitEof,
        )
    };
    let absent = |reports: &Reports| {
        let child = ChildSpec::new(reports.path().join("absent-program"), reports.path());
        spec(
            child,
            Capture::Uncapped,
            Capture::Uncapped,
            LeaderExit::AwaitEof,
        )
    };
    let short = || Instant::now() + Duration::from_millis(500);

    assert_exited_with_pattern(
        run_blocking(overfill_spec(&reports, "4096", "3"), Instant::now() + FAR),
        3,
        4096,
    );
    let timed_out = run_blocking(sleeper(&reports), short());
    assert_eq!(
        describe(&timed_out),
        "TimedOut(out 0/0 err 0/0 io None, Confirmed)"
    );
    let missing = run_blocking(absent(&reports), Instant::now() + FAR);
    assert_eq!(describe(&missing), "SpawnFailed(ExecutableNotFound)");

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let exited = run(
            overfill_spec(&reports, "4096", "3"),
            Instant::now() + FAR,
            CancelSignal::new(),
        )
        .await;
        assert_exited_with_pattern(exited, 3, 4096);
        let timed_out_async = run(sleeper(&reports), short(), CancelSignal::new()).await;
        assert_eq!(describe(&timed_out_async), describe(&timed_out));
        let missing_async = run(absent(&reports), Instant::now() + FAR, CancelSignal::new()).await;
        assert_eq!(describe(&missing_async), describe(&missing));
    });
}

fn holding_spec(reports: &Reports, bytes: &str, exit: LeaderExit) -> RunSpec<'static> {
    let child = child(
        reports,
        ["--exit-holding".into(), reports.arg(), bytes.into()],
    )
    .stop(StopLadder::force_at_deadline(REAP_BUDGET));
    spec(child, Capture::Head(1000), Capture::Uncapped, exit)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn normal_exit_returns_with_descendant_holding_output() {
    let reports = Reports::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    let outcome = run(
        holding_spec(&reports, "5000", LeaderExit::Return),
        deadline,
        CancelSignal::new(),
    )
    .await;
    let summary = describe(&outcome);
    let RunOutcome::Exited {
        code,
        capture,
        cleanup,
    } = outcome
    else {
        panic!("expected Exited at leader exit, got {summary}");
    };
    assert_eq!(code, 0);
    assert_eq!(
        capture.stdout,
        vec![b'o'; 1000],
        "stdout was not kept to its 1,000-byte head"
    );
    assert_eq!(capture.stdout_total, 5000);
    assert_eq!(cleanup, Cleanup::LeaderOnly);
    let grandchild = reports.pid("grandchild.pid");
    assert!(
        alive(grandchild),
        "Return signalled the descendant holding the output"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn await_eof_times_out_on_held_pipe() {
    let reports = Reports::new();
    let deadline = Instant::now() + Duration::from_secs(3);
    let outcome = run(
        holding_spec(&reports, "1000", LeaderExit::AwaitEof),
        deadline,
        CancelSignal::new(),
    )
    .await;
    let summary = describe(&outcome);
    let RunOutcome::TimedOut { capture, cleanup } = outcome else {
        panic!("expected TimedOut on the held pipe, got {summary}");
    };
    assert_eq!(
        capture.stdout,
        vec![b'o'; 1000],
        "the output written before the hold was lost"
    );
    assert_eq!(capture.stdout_total, 1000);
    assert_eq!(cleanup, Cleanup::Confirmed);
    let grandchild = reports.pid("grandchild.pid");
    assert!(
        within(GONE_LIMIT, || !alive(grandchild)),
        "the pipe-holding descendant outlived the run"
    );
}

/// A descendant that holds no pipe outlives the leader's exit and both EOFs. AwaitEof owns the
/// whole tree, so the run stops it with the preset ladder, TERM first, and keeps the exit code.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn await_eof_exit_stops_a_pipeless_survivor() {
    let reports = Reports::new();
    let ladder = StopLadder::graceful(Duration::from_secs(1), REAP_BUDGET);
    let child = child(&reports, ["--exit-pipeless".into(), reports.arg()]).stop(ladder);
    let outcome = run(
        spec(
            child,
            Capture::Uncapped,
            Capture::Uncapped,
            LeaderExit::AwaitEof,
        ),
        Instant::now() + FAR,
        CancelSignal::new(),
    )
    .await;
    let summary = describe(&outcome);
    let RunOutcome::Exited { code, cleanup, .. } = outcome else {
        panic!("expected Exited from the leader's own exit, got {summary}");
    };
    assert_eq!(code, 0, "the leader's exit code was not kept: {summary}");
    assert_eq!(
        cleanup,
        Cleanup::Confirmed,
        "the run returned with its pipeless survivor still owned by nobody"
    );
    let grandchild = reports.pid("grandchild.pid");
    assert!(
        within(GONE_LIMIT, || !alive(grandchild)),
        "the pipeless survivor outlived the run"
    );
    assert!(
        !reports.stamps("term.log").is_empty(),
        "the survivor was forced without the ladder's TERM grace"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn signal_death_reports_signaled() {
    let reports = Reports::new();
    let killed = spec(
        child(&reports, ["--self-kill".into()]),
        Capture::Uncapped,
        Capture::Uncapped,
        LeaderExit::AwaitEof,
    );
    let outcome = run(killed, Instant::now() + FAR, CancelSignal::new()).await;
    assert!(
        matches!(
            outcome,
            RunOutcome::Signaled {
                signal: libc::SIGKILL,
                cleanup: Cleanup::Confirmed,
                ..
            }
        ),
        "expected Signaled(SIGKILL), got {}",
        describe(&outcome)
    );
    let normal = run(
        overfill_spec(&reports, "0", "0"),
        Instant::now() + FAR,
        CancelSignal::new(),
    )
    .await;
    assert!(
        matches!(normal, RunOutcome::Exited { code: 0, .. }),
        "got {}",
        describe(&normal)
    );
    let sleeper =
        child(&reports, ["--sleep".into()]).stop(StopLadder::force_at_deadline(REAP_BUDGET));
    let sleeper = spec(
        sleeper,
        Capture::Uncapped,
        Capture::Uncapped,
        LeaderExit::AwaitEof,
    );
    let timed_out = run(
        sleeper,
        Instant::now() + Duration::from_millis(300),
        CancelSignal::new(),
    )
    .await;
    assert!(
        matches!(timed_out, RunOutcome::TimedOut { .. }),
        "got {}",
        describe(&timed_out)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn success_path_overfill_keeps_cap_and_totals() {
    let reports = Reports::new();
    let child = child(&reports, ["--overfill".into(), "300000".into(), "0".into()]);
    let overfill = spec(
        child,
        Capture::Head(1000),
        Capture::Tail(1000),
        LeaderExit::AwaitEof,
    );
    let outcome = run(overfill, Instant::now() + FAR, CancelSignal::new()).await;
    let summary = describe(&outcome);
    let RunOutcome::Exited {
        code: 0,
        capture,
        cleanup,
    } = outcome
    else {
        panic!("expected Exited(0), got {summary}");
    };
    assert_eq!(
        (capture.stdout.len(), capture.stderr.len()),
        (1000, 1000),
        "the kept bytes exceeded their caps"
    );
    assert_eq!(capture.stdout, pattern(0..1000, false), "stdout head");
    assert_eq!(
        capture.stderr,
        pattern(299_000..300_000, true),
        "stderr tail"
    );
    assert_eq!(
        (capture.stdout_total, capture.stderr_total),
        (300_000, 300_000)
    );
    assert_eq!(capture.io, None);
    assert_eq!(cleanup, Cleanup::Confirmed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cwd_and_fixed_spawn_failed_diagnostic() {
    let reports = Reports::new();
    let args = [
        "--argv-cwd".into(),
        reports.arg(),
        "a b".into(),
        "".into(),
        "c".into(),
    ];
    let control = spec(
        child(&reports, args),
        Capture::Uncapped,
        Capture::Uncapped,
        LeaderExit::AwaitEof,
    );
    let outcome = run(control, Instant::now() + FAR, CancelSignal::new()).await;
    assert!(
        matches!(outcome, RunOutcome::Exited { code: 0, .. }),
        "got {}",
        describe(&outcome)
    );
    let argv = std::fs::read(reports.path().join("argv")).expect("argv report");
    assert_eq!(argv, b"a b\0\0c\0");
    let cwd = reports.read("cwd").expect("cwd report");
    assert_eq!(
        std::fs::canonicalize(cwd).expect("reported cwd"),
        std::fs::canonicalize(reports.path()).expect("report directory")
    );

    let missing_cwd =
        ChildSpec::new(fixture(), reports.path().join("missing-cwd")).args(["--sleep"]);
    let missing_program = ChildSpec::new(reports.path().join("absent-program"), reports.path());
    for (spec_child, expected) in [
        (missing_cwd, ChildError::CwdNotFound),
        (missing_program, ChildError::ExecutableNotFound),
    ] {
        let failed = spec(
            spec_child,
            Capture::Uncapped,
            Capture::Uncapped,
            LeaderExit::AwaitEof,
        );
        let outcome = run(failed, Instant::now() + FAR, CancelSignal::new()).await;
        let RunOutcome::SpawnFailed(error) = outcome else {
            panic!(
                "expected SpawnFailed({expected:?}), got {}",
                describe(&outcome)
            );
        };
        assert_eq!(error, expected);
        let text = error.to_string();
        let directory = reports.path().to_string_lossy();
        assert!(
            !text.contains("missing-cwd")
                && !text.contains("absent-program")
                && !text.contains(&*directory),
            "the spawn diagnostic named a path"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn absent_stdin_is_eof_and_sigxfsz_is_reset() {
    let _ignored = SigxfszIgnored::new();
    for (stdin, length) in [(None, "0"), (Some(vec![7_u8; 100_000]), "100000")] {
        let reports = Reports::new();
        let child = child(&reports, ["--stdin-and-sigxfsz".into(), reports.arg()]);
        let mut probe = spec(
            child,
            Capture::Uncapped,
            Capture::Uncapped,
            LeaderExit::AwaitEof,
        );
        probe.stdin = stdin;
        let deadline = Instant::now() + Duration::from_secs(10);
        let outcome = run(probe, deadline, CancelSignal::new()).await;
        assert!(
            matches!(outcome, RunOutcome::Exited { code: 0, .. }),
            "got {}",
            describe(&outcome)
        );
        assert_eq!(
            reports.read("stdin.len").as_deref(),
            Some(length),
            "stdin did not end after its bytes"
        );
        assert_eq!(
            reports.read("sigxfsz").as_deref(),
            Some("default"),
            "the child inherited the launcher's ignored SIGXFSZ"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tracked_escapee_is_reaped() {
    let reports = Reports::new();
    let child = child(&reports, ["--escapee".into(), reports.arg()])
        .stop(StopLadder::force_at_deadline(REAP_BUDGET));
    let escape = spec(
        child,
        Capture::Uncapped,
        Capture::Uncapped,
        LeaderExit::AwaitEof,
    );
    let deadline = Instant::now() + Duration::from_secs(4);
    let (outcome, escapee) = tokio::join!(run(escape, deadline, CancelSignal::new()), async {
        reports.ready().await;
        let escapee = reports.pid("escapee.pid");
        assert!(
            alive(escapee),
            "control: the escapee was not running before the deadline"
        );
        escapee
    });
    let summary = describe(&outcome);
    let RunOutcome::TimedOut { cleanup, .. } = outcome else {
        panic!("expected TimedOut, got {summary}");
    };
    assert_eq!(cleanup, Cleanup::Confirmed);
    assert!(
        reaped(reports.pid("leader.pid")),
        "the leader was not reaped"
    );
    assert!(
        within(GONE_LIMIT, || !alive(escapee)),
        "the setsid escapee outlived the run"
    );
}
