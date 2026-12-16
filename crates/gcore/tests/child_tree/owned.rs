//! Owned streaming children under a watchdog: per-stream modes and status, drop and cancelled
//! launches, and the ladder a watched child gets when its owner dies. The fixture binary is also
//! the watchdog host, entered through `--child-watchdog`. An owner that must die is this test
//! binary re-entered through the ignored `owner_process` test, leading its own process group.

use std::ffi::OsString;
use std::io::Write;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::adapter::owned::{
    ChildError, ChildSpec, OwnedChild, OwnerLoss, StdioSpec, StopLadder, Watchdog, detach, survive,
};
use super::fixture;
use super::one_shot::{
    GONE_LIMIT, READY_LIMIT, REAP_BUDGET, Reports, alive, ps_field, reaped, within,
};

const OWNER_MODE: &str = "GOBBY_TEST_CHILD_OWNER";
const OWNER_DIR: &str = "GOBBY_TEST_CHILD_OWNER_DIR";
/// A watchdog checks its owner at least this often.
const OWNER_POLL: Duration = Duration::from_secs(1);
/// Longer than the landed watchdog's fixed two-second TERM grace.
const TERM_GRACE: Duration = Duration::from_secs(3);
/// Even with coalesced fixture beats, distinguish the selected grace from two seconds.
const MIN_OBSERVED_GRACE: Duration = Duration::from_millis(2500);
/// Long enough for any reaper of a lost owner's tree to have acted: owner poll, ladder, slack.
const SURVIVE_WINDOW: Duration = Duration::from_secs(4);
/// A live host beats at least once in this window, however stretched the host's timers are.
const BEAT_WINDOW: Duration = Duration::from_secs(1);

fn reap_tree() -> OwnerLoss {
    OwnerLoss::ReapTree {
        watchdog: Watchdog::new(fixture()),
    }
}

fn provider<const N: usize>(dir: &std::path::Path, args: [OsString; N]) -> ChildSpec<'static> {
    ChildSpec::new(fixture(), dir).args(args)
}

/// `--stdio-echo <code>`: copies stdin to stdout behind `out:` and to stderr behind `err:`.
fn echo(reports: &Reports, code: &str) -> ChildSpec<'static> {
    provider(reports.path(), ["--stdio-echo".into(), code.into()])
}

/// `--tree <dir> 0`: a leader and a grandchild, both reported, writing nothing.
fn quiet_tree(dir: &Path) -> ChildSpec<'static> {
    provider(
        dir,
        ["--tree".into(), dir.as_os_str().to_owned(), "0".into()],
    )
    .stdout(StdioSpec::Null)
    .stderr(StdioSpec::Null)
}

/// `--beat-tree <dir>`: a beating leader and a sleeping grandchild, both reported.
fn beat_tree(dir: &Path) -> ChildSpec<'static> {
    provider(dir, ["--beat-tree".into(), dir.as_os_str().to_owned()])
}

/// Whether the host logs at least one new beat across `BEAT_WINDOW`.
async fn still_beating(reports: &Reports) -> bool {
    let before = reports.stamps("beat.log").len();
    tokio::time::sleep(BEAT_WINDOW).await;
    reports.stamps("beat.log").len() > before
}

/// What a survive test leaves running by design. Dropping it kills each pid that is still a live
/// fixture, with the leader's own group, so a failed assert leaves nothing behind.
struct Survivors(Vec<i32>);

impl Drop for Survivors {
    fn drop(&mut self) {
        for &pid in &self.0 {
            let fixture = ps_field(pid, "comm").is_some_and(|name| name.contains("child_tree_fix"));
            if alive(pid) && fixture {
                // SAFETY: plain signals to a live fixture this test started; a pid that leads no
                // group makes `killpg` fail harmlessly.
                unsafe {
                    libc::killpg(pid, libc::SIGKILL);
                    libc::kill(pid, libc::SIGKILL);
                }
            }
        }
    }
}

/// This process's children, without reaping any: `None` when it has none left, live or
/// unreaped, else what remains.
fn children_left() -> Option<String> {
    // SAFETY: `siginfo_t` is plain data, valid when zeroed; `waitid` only writes into it, and
    // `WNOWAIT` leaves any exited child waitable for its own reaper.
    let (found, info) = unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        let found = libc::waitid(
            libc::P_ALL,
            0,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        );
        (found, info)
    };
    if found == -1 {
        let error = std::io::Error::last_os_error();
        return (error.raw_os_error() != Some(libc::ECHILD)).then(|| format!("waitid: {error}"));
    }
    // `si_pid` is zero when only live children remain.
    // SAFETY: `waitid` filled `info` for a child-state query.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let pid = unsafe { info.si_pid() };
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let pid = info.si_pid;
    match pid {
        0 => Some("a live child".into()),
        pid => Some(format!("an unreaped child {pid}")),
    }
}

/// Waits `GONE_LIMIT` for this process to have no children, then reports in `dir/children`.
fn report_children(dir: &Path) {
    let mut left = children_left();
    within(GONE_LIMIT, || {
        left = children_left();
        left.is_none()
    });
    std::fs::write(dir.join("children"), left.as_deref().unwrap_or("none"))
        .expect("report the owner's children");
}

/// The watchdog that started `leader`, read before anything is stopped.
fn watchdog_of(leader: i32) -> i32 {
    ps_field(leader, "ppid")
        .and_then(|ppid| ppid.parse().ok())
        .expect("the provider's watchdog")
}

fn owner_command(mode: &str, reports: &Reports) -> Command {
    let mut command = Command::new(std::env::current_exe().expect("this test binary"));
    command
        .args([
            "owned::owner_process",
            "--exact",
            "--ignored",
            "--nocapture",
        ])
        .env(OWNER_MODE, mode)
        .env(OWNER_DIR, reports.path());
    command
}

/// An owner process leading its own group. Dropping it kills and reaps it.
struct Owner(Child);

impl Owner {
    fn start(mode: &str, reports: &Reports) -> Self {
        let child = owner_command(mode, reports)
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("owner starts");
        Self(child)
    }

    fn pid(&self) -> i32 {
        i32::try_from(self.0.id()).expect("owner pid")
    }

    fn kill(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }

    /// Waits up to `READY_LIMIT` for the owner to exit by itself: whether it succeeded.
    fn succeeded(&mut self) -> bool {
        let mut status = None;
        within(READY_LIMIT, || {
            status = self.0.try_wait().ok().flatten();
            status.is_some()
        });
        status.is_some_and(|status| status.success())
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        self.kill();
    }
}

/// Not a test: the owner `Owner` starts. It does nothing unless its environment names a mode.
#[tokio::test]
#[ignore = "re-entered as a child owner by the owner-loss, inherit and reap tests"]
async fn owner_process() {
    let (Ok(mode), Some(dir)) = (std::env::var(OWNER_MODE), std::env::var_os(OWNER_DIR)) else {
        return;
    };
    let dir = PathBuf::from(dir);
    // The reap modes start nothing but the launch, so any child left is its watchdog.
    if mode == "cancel" || mode == "control" {
        // The watchdog inherits this directory and reports its status there (see the fixture).
        std::fs::write(dir.join("watchdog.record"), "").expect("record the watchdog's status");
        std::env::set_current_dir(&dir).expect("enter the reports directory");
        let launch = OwnedChild::spawn(quiet_tree(&dir), reap_tree());
        if mode == "cancel" {
            assert!(
                tokio::time::timeout(Duration::ZERO, launch).await.is_err(),
                "the launch finished within a single poll"
            );
        } else {
            let child = launch
                .await
                .unwrap_or_else(|error| panic!("control launch failed: {error}"));
            let started = async {
                while !dir.join("leader.pid").exists() {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            };
            tokio::time::timeout(READY_LIMIT, started)
                .await
                .expect("the control provider never started");
            drop(child);
        }
        tokio::time::sleep(OWNER_POLL + GONE_LIMIT).await;
        report_children(&dir);
        return;
    }
    if mode == "survive" {
        let _child = OwnedChild::spawn(beat_tree(&dir), survive())
            .await
            .unwrap_or_else(|error| panic!("survive launch failed: {error}"));
        std::future::pending::<()>().await;
    }
    if mode == "missing" {
        let missing = OwnedChild::spawn(
            ChildSpec::new(dir.join("missing-program"), &dir),
            reap_tree(),
        )
        .await;
        assert!(missing.is_err(), "a missing provider launched");
        report_children(&dir);
        return;
    }
    if mode == "inherit" {
        let spec = provider(&dir, ["--stdio-echo".into(), "0".into()])
            .stdin(StdioSpec::Inherit)
            .stdout(StdioSpec::Inherit)
            .stderr(StdioSpec::Inherit);
        let mut child = OwnedChild::spawn(spec, reap_tree())
            .await
            .unwrap_or_else(|error| panic!("inherit launch failed: {error}"));
        let status = tokio::time::timeout(READY_LIMIT, child.wait())
            .await
            .expect("the inheriting provider never exited")
            .expect("the inheriting provider's status");
        assert_eq!(status.code(), Some(0), "the inheriting provider failed");
        return;
    }
    let ladder = if mode == "immediate" {
        StopLadder::immediate_force(REAP_BUDGET)
    } else {
        StopLadder::graceful(TERM_GRACE, REAP_BUDGET)
    };
    let spec = provider(
        &dir,
        [
            "--term-log".into(),
            dir.clone().into_os_string(),
            "ignore".into(),
        ],
    )
    .stop(ladder)
    .stdout(StdioSpec::Null)
    .stderr(StdioSpec::Null);
    let _child = OwnedChild::spawn(spec, reap_tree())
        .await
        .unwrap_or_else(|error| panic!("owned launch failed: {error}"));
    std::future::pending::<()>().await;
}

async fn read_all(mut stream: impl tokio::io::AsyncRead + Unpin) -> Vec<u8> {
    let mut bytes = Vec::new();
    stream
        .read_to_end(&mut bytes)
        .await
        .expect("read a piped stream");
    bytes
}

/// Red: the prior launch ignores the stream modes, so a file or null stream still hands the
/// parent a pipe and a file receives nothing.
#[tokio::test]
async fn owned_stdio_and_wait_preserve_bytes_and_status() {
    let reports = Reports::new();

    // Control: every stream piped, bytes and status both ways.
    let spec = echo(&reports, "3")
        .stdin(StdioSpec::Piped)
        .stdout(StdioSpec::Piped)
        .stderr(StdioSpec::Piped);
    let mut piped = OwnedChild::spawn(spec, reap_tree())
        .await
        .unwrap_or_else(|error| panic!("piped launch failed: {error}"));
    let mut stdin = piped.take_stdin().expect("a piped stdin");
    let stdout = piped.take_stdout().expect("a piped stdout");
    let stderr = piped.take_stderr().expect("a piped stderr");
    stdin.write_all(b"abc").await.expect("write stdin");
    drop(stdin);
    let (out, err) = tokio::join!(read_all(stdout), read_all(stderr));
    let status = piped.wait().await.expect("the piped status");
    assert_eq!(out, b"out:abc", "piped stdout");
    assert_eq!(err, b"err:abc", "piped stderr");
    assert_eq!(status.code(), Some(3), "the provider's exit code");

    // Null stdin and file outputs: no parent ends, the files hold the bytes.
    let out_path = reports.path().join("stdout.file");
    let err_path = reports.path().join("stderr.file");
    let spec = echo(&reports, "4")
        .stdin(StdioSpec::Null)
        .stdout(StdioSpec::File(
            std::fs::File::create(&out_path).expect("stdout file"),
        ))
        .stderr(StdioSpec::File(
            std::fs::File::create(&err_path).expect("stderr file"),
        ));
    let mut files = OwnedChild::spawn(spec, reap_tree())
        .await
        .unwrap_or_else(|error| panic!("file launch failed: {error}"));
    assert!(
        files.take_stdin().is_none()
            && files.take_stdout().is_none()
            && files.take_stderr().is_none(),
        "only a piped stream may hand the parent an end"
    );
    let status = tokio::time::timeout(READY_LIMIT, files.wait())
        .await
        .expect("the file provider never exited")
        .expect("the file status");
    assert_eq!(status.code(), Some(4), "the provider's exit code");
    assert_eq!(std::fs::read(&out_path).ok(), Some(b"out:".to_vec()));
    assert_eq!(std::fs::read(&err_path).ok(), Some(b"err:".to_vec()));

    // A file stdin and a null stdout beside a piped stderr.
    let in_path = reports.path().join("stdin.file");
    std::fs::write(&in_path, b"xyz").expect("stdin file");
    let spec = echo(&reports, "0")
        .stdin(StdioSpec::File(
            std::fs::File::open(&in_path).expect("open stdin file"),
        ))
        .stdout(StdioSpec::Null)
        .stderr(StdioSpec::Piped);
    let mut from_file = OwnedChild::spawn(spec, reap_tree())
        .await
        .unwrap_or_else(|error| panic!("file-stdin launch failed: {error}"));
    let err = read_all(from_file.take_stderr().expect("a piped stderr")).await;
    let status = from_file.wait().await.expect("the file-stdin status");
    assert_eq!(err, b"err:xyz", "a file stdin reaches the provider");
    assert_eq!(status.code(), Some(0), "the provider's exit code");

    // Inherited stdin, stdout and stderr are the owner's own streams.
    let mut helper = owner_command("inherit", &reports)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("inherit owner starts");
    helper
        .stdin
        .take()
        .expect("owner stdin")
        .write_all(b"inh")
        .expect("write the owner's stdin");
    let output = helper
        .wait_with_output()
        .expect("the inherit owner's output");
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("out:inh"),
        "an inherited stdin and stdout must be the owner's own streams"
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("err:inh"),
        "an inherited stderr must be the owner's own stream"
    );
    assert!(output.status.success(), "the inherit owner failed");

    // A stopped provider reports the signal that ended it, not its watchdog's own status.
    let spec = echo(&reports, "0").stdin(StdioSpec::Piped);
    let mut stopped = OwnedChild::spawn(spec, reap_tree())
        .await
        .unwrap_or_else(|error| panic!("stop launch failed: {error}"));
    let _held_open = stopped.take_stdin().expect("a piped stdin");
    stopped
        .stop(StopLadder::graceful(TERM_GRACE, REAP_BUDGET))
        .await
        .unwrap_or_else(|error| panic!("the stop was not confirmed: {error}"));
    let status = tokio::time::timeout(READY_LIMIT, stopped.wait())
        .await
        .expect("the stopped provider's watchdog never exited")
        .expect("the stopped status");
    assert_eq!(
        status.signal(),
        Some(libc::SIGTERM),
        "a stopped provider's status is the signal that ended it, got {status:?}"
    );
}

/// Red: the prior launch maps every launch failure to `LaunchFailed`, and a dropped handle
/// leaves its watchdog for the runtime to reap.
#[test]
fn owned_drop_and_failed_launch_reap() {
    let reports = Reports::new();
    let runtime = || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
    };
    let first = runtime();
    let child = first.block_on(async {
        let child = OwnedChild::spawn(quiet_tree(reports.path()), reap_tree())
            .await
            .unwrap_or_else(|error| panic!("tree launch failed: {error}"));
        reports.ready().await;
        child
    });
    let leader = reports.pid("leader.pid");
    let grandchild = reports.pid("grandchild.pid");
    let watchdog = watchdog_of(leader);
    drop(first);
    drop(child);
    assert!(
        within(OWNER_POLL + GONE_LIMIT * 2, || !alive(leader)
            && !alive(grandchild)),
        "a handle dropped after its runtime shut down left the tree running"
    );
    assert!(
        within(GONE_LIMIT, || reaped(watchdog)),
        "a dropped handle left its watchdog unreaped"
    );

    let missing = runtime().block_on(OwnedChild::spawn(
        ChildSpec::new(reports.path().join("missing-program"), reports.path()),
        reap_tree(),
    ));
    assert!(
        matches!(missing, Err(ChildError::ExecutableNotFound)),
        "a missing provider must be ExecutableNotFound, got {:?}",
        missing.err()
    );
    // In an owner with no other child, the failed launch's watchdog is reaped.
    let failed = Reports::new();
    let mut owner = Owner::start("missing", &failed);
    assert!(owner.succeeded(), "the failed-launch owner failed");
    assert_eq!(
        failed.read("children").as_deref(),
        Some("none"),
        "a failed launch left its watchdog unreaped"
    );
}

/// Red: the prior launch finishes its exchange after the launch is dropped, so the provider
/// still starts.
#[tokio::test]
async fn cancel_during_spawn_and_handshake_reaps() {
    // The proof channel: a watchdog reports the status it returned. A watchdog that launched
    // nothing returns 0 (its owner went away first) or WATCHDOG_REFUSED (a refused channel).
    // This provider never exits by itself, so absent or any other status means a provider
    // started. Each status is read after its owner saw no child left.
    let status = |reports: &Reports| {
        reports
            .read("watchdog.status")
            .unwrap_or_else(|| "absent".into())
    };
    let launched_nothing =
        |status: &str| status == "0" || status == gobby_core::child::WATCHDOG_REFUSED.to_string();

    // Control: a provider confirmed running, then its handle dropped, reports started.
    let control = Reports::new();
    let mut owner = Owner::start("control", &control);
    let finished = owner.succeeded();
    let controlled = status(&control);
    assert!(
        finished && control.path().join("leader.pid").exists(),
        "the control owner never saw its provider start (watchdog status {controlled})"
    );
    assert_eq!(
        control.read("children").as_deref(),
        Some("none"),
        "the control's watchdog was left unreaped (watchdog status {controlled})"
    );
    assert!(
        !launched_nothing(&controlled),
        "the proof channel reported no provider for a started one (watchdog status {controlled})"
    );

    // Before the reply, in an owner with no other child: one poll starts the launch, then it is
    // dropped. No provider starts and the already-started watchdog is reaped.
    let early = Reports::new();
    let mut owner = Owner::start("cancel", &early);
    let finished = owner.succeeded();
    let reported = status(&early);
    assert!(
        launched_nothing(&reported),
        "a provider started after its launch was dropped (watchdog status {reported}, control \
         {controlled})"
    );
    assert!(finished, "the cancelling owner failed");
    assert_eq!(
        early.read("children").as_deref(),
        Some("none"),
        "a launch dropped before its reply left its watchdog unreaped"
    );

    // After acquisition: dropping the handle reaps the tree and the watchdog.
    let late = Reports::new();
    let child = OwnedChild::spawn(quiet_tree(late.path()), reap_tree())
        .await
        .unwrap_or_else(|error| panic!("tree launch failed: {error}"));
    late.ready().await;
    let leader = late.pid("leader.pid");
    let grandchild = late.pid("grandchild.pid");
    let watchdog = watchdog_of(leader);
    drop(child);
    assert!(
        within(OWNER_POLL + GONE_LIMIT * 2, || !alive(leader)
            && !alive(grandchild)),
        "a dropped handle left the tree running"
    );
    assert!(
        within(GONE_LIMIT, || reaped(watchdog)),
        "a dropped handle left its watchdog unreaped"
    );
}

/// Red: the landed watchdog runs a fixed TERM, two seconds, KILL whatever ladder was chosen.
#[tokio::test]
async fn watched_owner_loss_stops_with_selected_ladder() {
    // Immediate force: the provider never sees TERM.
    let reports = Reports::new();
    let mut owner = Owner::start("immediate", &reports);
    reports.ready().await;
    let leader = reports.pid("leader.pid");
    owner.kill();
    assert!(
        within(OWNER_POLL + REAP_BUDGET + GONE_LIMIT, || !alive(leader)),
        "the watchdog never stopped its provider after the owner died"
    );
    assert!(
        reports.read("term.log").is_none(),
        "an immediate-force ladder sent TERM after owner loss"
    );

    // Graceful: TERM first, then the full grace before the force.
    let reports = Reports::new();
    let mut owner = Owner::start("graceful", &reports);
    reports.ready().await;
    let leader = reports.pid("leader.pid");
    owner.kill();
    assert!(
        within(OWNER_POLL + GONE_LIMIT, || reports
            .read("term.log")
            .is_some()),
        "a graceful ladder sent no TERM after owner loss"
    );
    assert!(
        within(TERM_GRACE + REAP_BUDGET + GONE_LIMIT, || !alive(leader)),
        "a graceful ladder never forced the TERM-ignoring provider"
    );
    let termed = reports.stamps("term.log")[0];
    let (last_beat, slack) = reports.last_beat_with_slack(TERM_GRACE);
    let observed_grace = last_beat.saturating_sub(termed);
    let required_grace = (TERM_GRACE.as_millis() - slack).max(MIN_OBSERVED_GRACE.as_millis());
    assert!(
        observed_grace >= required_grace,
        "observed {observed_grace} ms after TERM, below the {required_grace} ms bound for {} ms grace",
        TERM_GRACE.as_millis()
    );
}

/// Regression control, passing at red: the landed watchdog already starts its provider in a
/// fresh group. A Python stdio server without a stop file shares its owner's group, so the
/// control below (a child in the interrupted group) shows the interrupt it would receive.
#[tokio::test]
async fn watched_child_owns_its_group() {
    let control = Reports::new();
    let mut same_group = Command::new(fixture())
        .args([
            OsString::from("--term-log"),
            control.arg(),
            OsString::from("ignore"),
        ])
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("control starts");
    control.ready().await;
    let group = i32::try_from(same_group.id()).expect("control pid");
    // SAFETY: the control leads its own group, created just above.
    unsafe {
        libc::killpg(group, libc::SIGINT);
    }
    let observable = within(GONE_LIMIT, || control.read("int.log").is_some());
    let _ = same_group.kill();
    let _ = same_group.wait();
    assert!(observable, "control: a group interrupt was not observable");

    let reports = Reports::new();
    let owner = Owner::start("immediate", &reports);
    reports.ready().await;
    let leader = reports.pid("leader.pid");
    assert_ne!(
        ps_field(leader, "pgid"),
        Some(owner.pid().to_string()),
        "the provider shares its owner's process group"
    );
    // SAFETY: the owner leads its own group, created by `Owner::start`.
    unsafe {
        libc::killpg(owner.pid(), libc::SIGINT);
    }
    assert!(
        within(OWNER_POLL + REAP_BUDGET + GONE_LIMIT, || !alive(leader)),
        "the provider outlived its interrupted owner"
    );
    assert!(
        reports.read("int.log").is_none(),
        "the owner's terminal interrupt reached the provider"
    );
}

#[tokio::test]
async fn survive_leaves_host_alive_after_owner_death() {
    let reports = Reports::new();
    let mut owner = Owner::start("survive", &reports);
    reports.ready().await;
    let leader = reports.pid("leader.pid");
    let grandchild = reports.pid("grandchild.pid");
    let _survivors = Survivors(vec![leader, grandchild]);
    owner.kill();
    tokio::time::sleep(SURVIVE_WINDOW).await;
    assert!(alive(leader), "the leader died after owner loss");
    assert!(alive(grandchild), "the grandchild died after owner loss");
    // SAFETY: `getsid` only reads the session of a live process.
    let session = unsafe { libc::getsid(leader) };
    assert_eq!(
        session, leader,
        "the surviving leader does not lead a session of its own"
    );
    assert!(
        still_beating(&reports).await,
        "the surviving host stopped beating after owner loss"
    );
}

#[tokio::test]
async fn explicit_survive_transfer_leaves_host_alive_after_handle_drop() {
    // Control: an armed handle that is dropped still reaps its tree.
    let reports = Reports::new();
    let child = OwnedChild::spawn(beat_tree(reports.path()), survive())
        .await
        .unwrap_or_else(|error| panic!("survive launch failed: {error}"));
    reports.ready().await;
    let leader = reports.pid("leader.pid");
    let grandchild = reports.pid("grandchild.pid");
    let _survivors = Survivors(vec![leader, grandchild]);
    drop(child);
    assert!(
        within(SURVIVE_WINDOW, || !alive(leader) && !alive(grandchild)),
        "dropping an armed survive handle left its tree running"
    );
    assert!(
        within(GONE_LIMIT, || children_left().is_none()),
        "dropping an armed survive handle left a child unreaped"
    );

    // Transfer: once detached, the tree outlives the handle and keeps serving.
    let reports = Reports::new();
    let child = OwnedChild::spawn(beat_tree(reports.path()), survive())
        .await
        .unwrap_or_else(|error| panic!("survive launch failed: {error}"));
    reports.ready().await;
    let leader = reports.pid("leader.pid");
    let grandchild = reports.pid("grandchild.pid");
    let _survivors = Survivors(vec![leader, grandchild]);
    detach(child).expect("detach a survive child");
    tokio::time::sleep(SURVIVE_WINDOW).await;
    assert!(alive(leader), "detach reaped the host");
    assert!(alive(grandchild), "detach reaped the host's grandchild");
    assert!(
        still_beating(&reports).await,
        "the detached host stopped beating"
    );

    // The detached direct child is still reaped when it exits while this owner lives.
    // SAFETY: a plain signal to the live fixture leader this test started.
    unsafe {
        libc::kill(leader, libc::SIGKILL);
    }
    assert!(
        within(GONE_LIMIT, || children_left().is_none()),
        "the detached host exited and was left unreaped"
    );
}

#[tokio::test]
async fn survive_explicit_stop_before_transfer_reaps() {
    let reports = Reports::new();
    let ladder = StopLadder::graceful(TERM_GRACE, REAP_BUDGET);
    let mut child = OwnedChild::spawn(beat_tree(reports.path()).stop(ladder), survive())
        .await
        .unwrap_or_else(|error| panic!("survive launch failed: {error}"));
    reports.ready().await;
    let leader = reports.pid("leader.pid");
    let grandchild = reports.pid("grandchild.pid");
    let _survivors = Survivors(vec![leader, grandchild]);
    child
        .stop(ladder)
        .await
        .expect("an armed survive child stops cleanly");
    assert!(
        within(GONE_LIMIT, || !alive(leader) && !alive(grandchild)),
        "an explicit stop before transfer left the tree running"
    );
    let status = child.wait().await.expect("the stopped provider's status");
    assert_eq!(
        status.signal(),
        Some(libc::SIGTERM),
        "a graceful stop before transfer did not end the provider with TERM"
    );
}

/// A file the system cannot execute fails its launch with ENOEXEC and is never rerun under
/// `/bin/sh`, as in Python (green 14 ruling): the shell line it holds would leave a marker.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn an_unexecutable_file_fails_with_enoexec_and_runs_no_shell() {
    use std::os::unix::fs::PermissionsExt;

    let reports = Reports::new();
    let script = reports.path().join("no-interpreter-line");
    let marker = reports.path().join("ran");
    std::fs::write(&script, format!(": > '{}'\n", marker.display())).expect("write the file");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
        .expect("make the file executable");
    let launched =
        OwnedChild::spawn_reporting(ChildSpec::new(&script, reports.path()), reap_tree()).await;
    let failure = launched.expect_err("an unexecutable file launched");
    assert_eq!(
        failure.os,
        Some(libc::ENOEXEC),
        "the launch failure did not carry ENOEXEC"
    );
    assert!(
        matches!(failure.error, ChildError::LaunchFailed),
        "an unexecutable file must be LaunchFailed, got {:?}",
        failure.error
    );
    assert!(!marker.exists(), "the file was rerun under a shell");
}
