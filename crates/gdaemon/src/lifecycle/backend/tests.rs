use super::spawn::spawn_bounded;
use super::*;
use crate::lease::NamedLock;
use crate::lifecycle::pid_file::{Role, claim_pid_file};
use crate::lifecycle::services::{StartEntry, run_start_list};
use crate::lifecycle::test_channel::ScriptedChannel;
use crate::lifecycle::worker_channel::{
    WORKER_CHANNEL_FD_ENV, WORKER_CREDENTIAL_FD_ENV, WORKER_FENCING_EPOCH_ENV, WORKER_MARKER_ENV,
};
use crate::lifecycle::worker_handshake::WorkerSession;
use crate::lifecycle::worker_handshake::{
    ErrorBody, INIT_PHASES, ProtocolViolation, UnknownOutcome, WorkerCallError, WorkerHandshake,
};
use crate::lifecycle::worker_phases::{RecoveryFailure, WorkerStartError, public_refusal_reason};
use gobby_core::family::lifecycle::{PublicRefusal, StartFailure};
use gobby_core::schema::SchemaIdentityContract;
use serde_json::json;
use std::{
    collections::BTreeSet,
    io,
    os::fd::{AsRawFd, OwnedFd},
    process::Stdio,
    sync::Mutex as StdMutex,
    time::Duration,
};
use tokio::{process::Command, time::timeout};

#[tokio::test]
async fn a_selected_worker_gets_the_literal_config_argument() -> Result<()> {
    use gobby_core::bootstrap::BOOTSTRAP_PATH_ENV;

    let home = tempfile::tempdir()?;
    let config_path = home.path().join("selected bootstrap.yaml");
    let command = serde_json::to_string(&[
        "/bin/sh",
        "-c",
        "printf '%s\\n' \"$@\" > \"$GOBBY_HOME/worker-args\"",
        "worker-probe",
        "original-argument",
    ])?;
    let mut config = BackendConfig::from_command_json(home.path(), Some(&command))?;
    for selected in [false, true] {
        if selected {
            config
                .environment
                .insert(BOOTSTRAP_PATH_ENV.into(), config_path.as_os_str().into());
        }
        let mut backend =
            BackendChild::spawn_fenced(&config, Some(&GenerationSource::default()), Some(1))
                .await?;
        let status = timeout(Duration::from_secs(10), backend.child.wait()).await??;
        backend.finish_stderr().await;
        assert!(status.success(), "fake worker exited with {status}");
        let arguments = std::fs::read_to_string(home.path().join("worker-args"))?;
        let mut expected = String::from("original-argument\n");
        if selected {
            expected.push_str(&format!("--config\n{}\n", config_path.display()));
        }
        assert_eq!(arguments, expected);
    }
    Ok(())
}

#[tokio::test]
async fn backend_exec_seals_inherited_descriptors() -> anyhow::Result<()> {
    use std::os::fd::{FromRawFd, OwnedFd};

    // Descriptor 512 lies past launchd's default soft limit of 256.
    raise_soft_nofile()?;
    let home = tempfile::tempdir()?;
    let source = std::fs::File::open("/dev/null")?;
    // SAFETY: F_DUPFD duplicates a live owned descriptor. The successful result
    // is uniquely owned below; unlike F_DUPFD_CLOEXEC it deliberately survives exec.
    let raw = unsafe { libc::fcntl(source.as_raw_fd(), libc::F_DUPFD, 512) };
    if raw < 0 {
        return Err(io::Error::last_os_error().into());
    }
    // SAFETY: the successful duplication returned a new, unowned descriptor.
    let inherited = unsafe { OwnedFd::from_raw_fd(raw) };
    let program = r#"import errno,os,sys
try:
    os.fstat(int(sys.argv[1]))
except OSError as error:
    assert error.errno == errno.EBADF
else:
    raise AssertionError('inherited descriptor survived backend exec')
assert os.read(int(os.environ['GOBBY_SUPERVISOR_FD']),4096).endswith(b'\n')
"#;
    let command = serde_json::to_string(&[
        "uv",
        "run",
        "--no-sync",
        "python",
        "-c",
        program,
        &raw.to_string(),
    ])?;
    let config = BackendConfig::from_command_json(home.path(), Some(&command))?;
    let mut backend = BackendChild::spawn(&config, None).await?;
    let status = timeout(Duration::from_secs(10), backend.child.wait()).await??;
    backend.finish_stderr().await;
    assert!(status.success(), "the backend exited with {status}");
    drop(inherited);
    Ok(())
}

/// Raise this process's soft `RLIMIT_NOFILE` toward 2^20, capped by its hard limit.
fn raise_soft_nofile() -> io::Result<libc::rlimit> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` is a valid, writable rlimit for getrlimit to fill.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        return Err(io::Error::last_os_error());
    }
    limit.rlim_cur = (1 << 20).min(limit.rlim_max);
    // SAFETY: `limit` is initialized and its soft value does not exceed its hard value; nextest
    // runs each test in its own process.
    if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(limit)
}

/// CPU time, user and system, of this process's reaped children.
fn children_cpu_time() -> io::Result<Duration> {
    // SAFETY: rusage is plain data; getrusage fills the zeroed value it is handed.
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: `usage` is a valid, writable rusage.
    if unsafe { libc::getrusage(libc::RUSAGE_CHILDREN, &mut usage) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let micros = |time: libc::timeval| {
        u64::try_from(time.tv_sec).unwrap_or(0) * 1_000_000
            + u64::try_from(time.tv_usec).unwrap_or(0)
    };
    Ok(Duration::from_micros(
        micros(usage.ru_utime) + micros(usage.ru_stime),
    ))
}

/// The fork child's sealing work follows the descriptors it holds, not the soft descriptor
/// limit. A daemon started from a shell keeps that shell's limit, a million on a typical
/// Mac, and a scan of every number below it costs the child about 0.3 s of CPU before exec on
/// each backend spawn, which host load stretches to seconds of wall time. The measure is the
/// child's own CPU time, which load does not stretch; a spawn at a 4096 limit spends about 6 ms.
#[tokio::test]
async fn backend_seal_work_does_not_follow_the_descriptor_limit() -> anyhow::Result<()> {
    let limit = raise_soft_nofile()?;
    let home = tempfile::tempdir()?;
    let command = serde_json::to_string(&["/usr/bin/true"])?;
    let config = BackendConfig::from_command_json(home.path(), Some(&command))?;
    let before = children_cpu_time()?;
    let mut backend = BackendChild::spawn(&config, None).await?;
    let status = timeout(Duration::from_secs(10), backend.child.wait()).await??;
    backend.finish_stderr().await;
    assert!(status.success());
    let spent = children_cpu_time()?.saturating_sub(before);
    assert!(
        spent < Duration::from_millis(50),
        "a spawn at soft limit {} spent {spent:?} of child CPU time",
        limit.rlim_cur
    );
    Ok(())
}

#[tokio::test]
async fn sealed_backend_exec_still_reports_spawn_errors() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let command = serde_json::to_string(&[home.path().join("absent-executable")])?;
    let config = BackendConfig::from_command_json(home.path(), Some(&command))?;
    let result = BackendChild::spawn(&config, None).await;
    let error = match result {
        Ok(_) => anyhow::bail!("missing executable unexpectedly spawned"),
        Err(error) => error,
    };
    assert_eq!(
        error
            .root_cause()
            .downcast_ref::<io::Error>()
            .map(io::Error::kind),
        Some(io::ErrorKind::NotFound)
    );
    Ok(())
}

/// A lease lock held by another task is reported each interval while it stays held, and taking
/// it succeeds once the holder releases it.
#[tokio::test]
async fn lock_reporting_reports_each_interval_until_the_lock_is_released() {
    let lock = NamedLock::new(7u8);
    let held = lock.lock_as("test holder").await;
    let lines = StdMutex::new(Vec::<String>::new());
    let reporter = |line: &str| lines.lock().expect("report sink").push(line.to_owned());

    let waited = timeout(
        Duration::from_millis(250),
        lock_reporting(
            &lock,
            Duration::from_millis(20),
            Duration::from_secs(60),
            &reporter,
        ),
    )
    .await;
    assert!(
        waited.is_err(),
        "the wait ends only when the lock is released"
    );
    let reports = lines.lock().expect("report sink").clone();
    assert!(
        reports.len() >= 3,
        "expected a report each interval: {reports:?}"
    );
    assert!(
        reports
            .iter()
            .all(|line| line.contains("lease lock") && line.contains("test holder")),
        "every report must name the lock holder: {reports:?}"
    );

    drop(held);
    let guard = lock_reporting(
        &lock,
        Duration::from_millis(20),
        Duration::from_secs(60),
        &reporter,
    )
    .await
    .expect("the lock is free once released");
    assert_eq!(*guard, 7);
}

/// A lease lock still held past the supervisor's bound fails the wait, and the error names the
/// holder. The wait does not go on silently.
#[tokio::test]
async fn lock_reporting_gives_up_at_its_bound_and_names_the_holder() {
    let lock = NamedLock::new(7u8);
    let _held = lock.lock_as("test holder").await;
    let reporter = |_: &str| {};

    let outcome = timeout(
        Duration::from_secs(5),
        lock_reporting(
            &lock,
            Duration::from_millis(20),
            Duration::from_millis(200),
            &reporter,
        ),
    )
    .await;
    let error = match outcome {
        Ok(Err(error)) => error,
        Ok(Ok(_)) => panic!("the lock is held, so the wait cannot succeed"),
        Err(_) => panic!("the wait did not end within its bound"),
    };
    assert!(
        format!("{error:#}").contains("test holder"),
        "the error must name the holder: {error:#}"
    );
}

/// Darwin reports EPERM for a group whose members have all exited, and `waitpid` reports an
/// exited leader only after that. Signalling a group that has just finished must report it as
/// done, not as a permission error.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn group_signal_after_leader_exit_is_not_a_permission_error() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let config =
        BackendConfig::from_command_json(home.path(), Some(r#"["/bin/sh","-c","exit 0"]"#))?;
    for trial in 0..200 {
        let mut backend = BackendChild::spawn(&config, None).await?;
        let mut reaped = false;
        for _ in 0..10_000 {
            // drain and kill_group signal the group until the leader is reaped.
            let signalled = backend.signal_owned_group(libc::SIGKILL);
            assert!(
                signalled.is_ok(),
                "trial {trial}: signalling a group whose leader exited: {signalled:?}"
            );
            if backend.child.try_wait()?.is_some() {
                // The leader is reaped, so Drop must not signal its released group ID.
                backend.group = None;
                reaped = true;
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(reaped, "trial {trial}: the leader was never reaped");
    }
    Ok(())
}

/// How long the forked child stalls before exec. Its exec-status pipe stays open the whole time.
const STALL: Duration = Duration::from_secs(5);

/// A backend command whose forked child stalls in `pre_exec` before it execs.
fn stalled_command() -> Command {
    let mut command = Command::new("/usr/bin/true");
    command.kill_on_drop(true);
    // SAFETY: the closure only sleeps in the forked child before exec. Sleeping is
    // async-signal-safe there, and the closure touches no shared state.
    unsafe {
        command.pre_exec(|| {
            std::thread::sleep(STALL);
            Ok(())
        });
    }
    command
}

/// Reproduction without the fix: `Command::spawn` returns only after the child execs, so a child
/// stalled before exec blocks the caller for the whole stall.
#[tokio::test]
async fn plain_spawn_blocks_for_a_child_stalled_before_exec() {
    let started = std::time::Instant::now();
    let _child = stalled_command()
        .spawn()
        .expect("the stalled child execs after the stall");
    let waited = started.elapsed();
    assert!(
        waited >= STALL,
        "spawn returned after {waited:?}, before the stall ended"
    );
}

/// Passing rerun with the fix: the bounded spawn returns at its deadline while the child is still
/// stalled, and the error names the deadline.
#[tokio::test]
async fn bounded_spawn_returns_at_its_deadline_for_a_stalled_child() {
    let started = std::time::Instant::now();
    let error = spawn_bounded(
        Vec::new(),
        || stalled_command().spawn(),
        Duration::from_millis(200),
    )
    .await
    .expect_err("a stalled child must not hold the spawn past its deadline");
    let waited = started.elapsed();
    assert!(waited < STALL, "bounded spawn blocked for {waited:?}");
    assert!(error.to_string().contains("did not exec"), "{error:#}");
}

/// The runtime keeps running while a spawn waits on a stalled child. The clock is paused, so the
/// 50 ms timer is the first event and the spawn must still be pending when it fires. A blocking
/// wait finishes the spawn first, when the real stall ends, and fails the select. Virtual time
/// makes the ordering independent of host load.
#[tokio::test(start_paused = true)]
async fn bounded_spawn_leaves_the_runtime_free_while_a_child_is_stalled() {
    let spawn = spawn_bounded(
        Vec::new(),
        || stalled_command().spawn(),
        Duration::from_millis(500),
    );
    tokio::pin!(spawn);
    assert!(
        timeout(Duration::from_millis(50), &mut spawn)
            .await
            .is_err(),
        "spawn finished before the timer; the stalled child blocked the runtime"
    );
    assert!(
        spawn.await.is_err(),
        "a stalled child must miss the deadline"
    );
}

/// The descriptor hazard. `BackendChild::spawn` hands the liveness read end to `spawn_bounded`, and
/// a `pre_exec` clears CLOEXEC on its raw number. The caller gives up while the spawn is stalled
/// before fork. If the caller had released the read end, an unrelated descriptor would take its
/// number, and the child would inherit it. The helper must keep the number occupied until spawn
/// returns, so the child finds the liveness pipe there.
#[tokio::test]
async fn bounded_spawn_never_hands_the_child_a_descriptor_reused_after_the_caller_gave_up() {
    use std::io::Read;
    use std::os::fd::AsRawFd;

    let (reader, _writer) = std::io::pipe().expect("liveness pipe");
    let read_fd = reader.as_raw_fd();
    let (mut done, done_writer) = std::io::pipe().expect("completion pipe");
    let (release, gate) = std::sync::mpsc::channel::<()>();
    // The child reports `unexpected` when its liveness number is not a pipe, then `done`.
    let script = format!("test -p /dev/fd/{read_fd} || echo unexpected >&2; echo done >&2");
    let mut command = Command::new("/bin/sh");
    // Stdout is discarded; the child's report travels on stderr.
    command
        .args(["-c", script.as_str()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(done_writer);
    // SAFETY: the closure runs only in the forked child before exec and touches only the captured
    // integer, as the production pre_exec does.
    unsafe {
        command.pre_exec(move || {
            let flags = libc::fcntl(read_fd, libc::F_GETFD);
            if flags < 0 || libc::fcntl(read_fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let error = spawn_bounded(
        vec![OwnedFd::from(reader)],
        move || {
            // The helper stays stalled before fork until the test releases it.
            let _ = gate.recv();
            command.spawn()
        },
        Duration::from_millis(100),
    )
    .await
    .expect_err("a spawn stalled before fork must miss its deadline");
    assert!(error.to_string().contains("did not exec"), "{error:#}");

    // The caller has given up. A released liveness number is free, and an unrelated descriptor
    // opened now takes it. An owner that still holds the number leaves it occupied.
    // SAFETY: fcntl on a descriptor number only reads its flags.
    if unsafe { libc::fcntl(read_fd, libc::F_GETFD) } < 0 {
        let unrelated = std::fs::File::open("/dev/null").expect("unrelated descriptor");
        // SAFETY: dup2 writes only the target number, which is free in this branch.
        let taken = unsafe { libc::dup2(unrelated.as_raw_fd(), read_fd) };
        assert_eq!(
            taken, read_fd,
            "the unrelated descriptor missed the freed number"
        );
    }

    release.send(()).expect("release the stalled spawn");
    let mut completed = String::new();
    done.read_to_string(&mut completed)
        .expect("read the child's completion");
    assert_eq!(
        completed, "done\n",
        "the child must find the liveness pipe at its number, not an unrelated descriptor"
    );
}

/// A supervisor in Rust mode over a backend command that exits at once.
pub(super) fn rust_mode_supervisor(home: &tempfile::TempDir) -> BackendSupervisor {
    let pid_file = home.path().join("gobby.pid");
    let claim = claim_pid_file(&pid_file, Role::Daemon)
        .expect("pid file is writable")
        .expect("fresh pid file is claimable");
    let config =
        BackendConfig::from_command_json(home.path(), Some(r#"["/bin/sh","-c","exit 0"]"#))
            .expect("backend config");
    BackendSupervisor::with_runner(None, claim, config, RunnerMode::Rust)
}

async fn assert_admission_resets_on_exit(
    lease: Option<ActiveDaemonLease>,
    expected_exit: SupervisorExit,
) -> Result<()> {
    use crate::front_door::worker_admission::{AdmissionState, AdmissionWriter};
    use gobby_core::bootstrap::RunMode;
    use gobby_core::family::FamilyContext;
    use gobby_core::recovery_step::{RecoveryProgress, RecoverySlot};

    let home = tempfile::tempdir()?;
    let claim = claim_pid_file(&home.path().join("gobby.pid"), Role::Daemon)?
        .context("claim the test PID file")?;
    // Keep the worker alive without replying to the handshake, so neither a handshake
    // failure nor an ordinary child exit can reset the admission snapshot first.
    let mut config = BackendConfig::from_command_json(home.path(), Some(r#"["/bin/sleep","60"]"#))?;
    config.drain_timeout = Duration::from_millis(10);
    config.heartbeat_interval = Duration::from_millis(100);
    let loss = lease.as_ref().map(ActiveDaemonLease::loss);
    let (writer, admission) = AdmissionWriter::new();
    let driver = RecoveryDriver::new(
        &[],
        Vec::new(),
        Vec::new(),
        FamilyContext::unconfigured(),
        RecoveryProgress::new(),
        RunMode::Standalone,
        0,
    )
    .with_admission(writer.clone());
    let lease = lease.map(|lease| Arc::new(NamedLock::new(lease)));
    let mut supervisor = BackendSupervisor::with_runner(lease, claim, config, RunnerMode::Rust)
        .with_recovery(Arc::new(driver));
    let mut states = supervisor.subscribe();
    let control = supervisor.stop.clone();
    let (stop, shutdown) = watch::channel(false);
    let interrupt = async {
        states
            .wait_for(|state| matches!(state, BackendStatus::Starting { .. }))
            .await?;
        let generation = admission.snapshot().generation;
        assert_ne!(generation, 0);
        writer.bound(generation);
        writer.carry_set(generation, true, None);
        assert!(writer.slot_ok(generation, RecoverySlot::DeadHandoffResume));
        assert!(writer.worker_serving(generation));
        assert_eq!(admission.snapshot().state, AdmissionState::Open);
        assert!(admission.snapshot().opened_worker_live);
        // A lifecycle claim entering now, while admission reads Open.
        let admitted = control.admitted_under();
        let mut late_commit = None;
        if let Some(loss) = loss {
            loss.publish();
            // Review finding 3, round 2: a claim admitted under the lifetime commits after its
            // loss is published, before the supervisor sees the loss or takes the generation.
            let reservation = control.begin_admitted(Instant::now(), admitted);
            late_commit = Some(reservation.is_ok_and(|reservation| {
                reservation
                    .hand_off(crate::lifecycle::stop::control::StopRequest {
                        intent: crate::lifecycle::stop::control::StopIntent::Restart,
                        drain_terminals: false,
                        source: "http_restart",
                        marker: None,
                    })
                    .is_ok()
            }));
        } else {
            stop.send_replace(true);
        }
        Ok::<_, anyhow::Error>((generation, admitted, late_commit))
    };
    let (exit, entered) = timeout(Duration::from_secs(30), async {
        tokio::join!(supervisor.run(shutdown), interrupt)
    })
    .await?;
    let (generation, admitted, late_commit) = entered?;
    assert_ne!(
        late_commit,
        Some(true),
        "a claim committed its stop after its lease lifetime's loss was published"
    );
    assert_eq!(exit?, expected_exit);
    if expected_exit == SupervisorExit::LeaseLost {
        let mut requests = supervisor
            .stop_requests
            .try_lock()
            .expect("the lifetime released the stop requests");
        assert!(
            requests.try_recv().is_none(),
            "a stop of the lost lifetime is still queued for the next one"
        );
        // Review finding 3: a preflight delayed across the lease loss commits nothing.
        assert!(
            matches!(
                control.begin_admitted(Instant::now(), admitted),
                Err(crate::lifecycle::stop::control::BeginError::Superseded)
            ),
            "a claim admitted under the lost lease lifetime reserved the stop"
        );
        assert!(!control.in_progress());
    }
    let generation = Ok::<_, anyhow::Error>(generation);
    let snapshot = admission.snapshot();
    assert_eq!(snapshot.generation, generation?);
    assert_eq!(snapshot.state, AdmissionState::Unbound);
    assert!(
        !snapshot.opened_worker_live,
        "the supervisor reaped the worker it opened, so no opened worker is live"
    );
    Ok(())
}

#[tokio::test]
async fn admission_resets_when_the_backend_drains() -> Result<()> {
    assert_admission_resets_on_exit(None, SupervisorExit::Stopped).await?;
    Ok(())
}

/// What one observed stop drain showed: whether the worker had been reaped, and whether it had
/// exited, when admission closed, and how long after the stop admission stayed Open.
struct ObservedDrain {
    /// The worker's pid, from its `Starting` status.
    pid: u32,
    unreaped_at_close: bool,
    exited_at_close: bool,
    open_after_stop: Duration,
}

/// A stop drain leaves the generation Open through the worker's grace window, so the Stop hooks
/// sent then are forwarded. A worker that the drain has to kill is reaped before admission closes.
#[tokio::test]
async fn a_stop_drain_keeps_the_generation_open_until_the_worker_is_reaped() -> Result<()> {
    // The worker ignores SIGTERM, so it lives through the whole grace and is reaped only after
    // the drain's kill. The stop waits for the trap: a SIGTERM that lands before it kills the
    // shell at once, and admission then closes at that exit while the pid is still unreaped.
    let observed = observe_armed_stop_drain(
        r#"["/bin/sh","-c","trap '' TERM; : > \"$GOBBY_HOME/armed\"; sleep 60"]"#,
        Duration::from_secs(2),
        Some("armed"),
    )
    .await?;
    assert!(
        !observed.unreaped_at_close,
        "admission closed before the killed worker was reaped"
    );
    Ok(())
}

/// A worker that leaves early in the grace closes admission at its exit, not at the grace's end.
#[tokio::test]
async fn a_worker_that_exits_inside_the_grace_closes_admission_at_its_exit() -> Result<()> {
    // The leader's sleep ends at once on the drain's SIGTERM; the grace is far longer than the
    // test's bound. The group member ignores SIGTERM and is armed only after its trap, so the
    // group stays non-empty and the exited leader stays unreaped through the group wait. A close
    // at the exit then sees the leader exited and unreaped; a close at the reap sees it reaped.
    let grace = Duration::from_secs(20);
    let observed = observe_armed_stop_drain(
        r#"["/bin/sh","-c","(trap '' TERM; : > \"$GOBBY_HOME/armed\"; exec sleep 60) & exec sleep 60"]"#,
        grace,
        Some("armed"),
    )
    .await?;
    assert!(
        observed.exited_at_close,
        "admission closed while the worker still ran"
    );
    assert!(
        observed.unreaped_at_close,
        "admission closed only after the reap, not at the worker's exit"
    );
    assert!(
        observed.open_after_stop < Duration::from_secs(5),
        "admission stayed Open {:?} after the worker exited, inside a {grace:?} grace",
        observed.open_after_stop
    );
    Ok(())
}

/// Starts `command` as a backend and returns it with the PID its shell wrote to `descendant`.
async fn spawn_with_descendant(
    home: &tempfile::TempDir,
    command: &str,
    generation: Option<&GenerationSource>,
) -> Result<(BackendChild, i32)> {
    let config = BackendConfig::from_command_json(home.path(), Some(command))?;
    let backend = BackendChild::spawn(&config, generation).await?;
    let path = home.path().join("descendant");
    let descendant = timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(text) = std::fs::read_to_string(&path)
                && let Ok(pid) = text.trim().parse::<i32>()
            {
                return pid;
            }
            // test-quality: allow SLEEP_IN_TEST -- a poll for a file the shell writes; there is no change wait on it
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await?;
    Ok((backend, descendant))
}

/// Whether `pid` exists, as signal 0 reports it.
fn pid_exists(pid: i32) -> bool {
    // SAFETY: signal 0 only probes whether the pid exists; it sends nothing.
    unsafe { libc::kill(pid, 0) == 0 }
}

/// Waits up to five seconds for `pid` to be gone; init reaps a killed orphan with no wait to await.
async fn gone_within_five_seconds(pid: i32) -> bool {
    let by = std::time::Instant::now() + Duration::from_secs(5);
    while pid_exists(pid) && std::time::Instant::now() < by {
        // test-quality: allow SLEEP_IN_TEST -- the killed orphan is reaped by init, which offers no wait
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    !pid_exists(pid)
}

/// Reaping the leader frees its PID, and with it the group ID. Nothing then proves the ID still
/// names the group the supervisor spawned, so it is never signalled again, even while a former
/// member lives: a reused ID would name an unrelated group.
#[tokio::test]
async fn a_reaped_leader_s_group_id_is_never_signalled() -> Result<()> {
    let home = tempfile::tempdir()?;
    let (mut backend, descendant) = spawn_with_descendant(
        &home,
        r#"["/bin/sh","-c","(trap '' TERM; exec sleep 60) & echo $! > \"$GOBBY_HOME/descendant\"; exit 0"]"#,
        None,
    )
    .await?;
    let status = timeout(Duration::from_secs(10), backend.child.wait()).await??;
    assert!(status.success(), "the leader exited with {status}");
    let signalled = backend.signal_owned_group(libc::SIGKILL);
    let survived = pid_exists(descendant);
    // SAFETY: the descendant is this test's own process; SIGKILL ends it whatever the assertions say.
    unsafe { libc::kill(descendant, libc::SIGKILL) };
    assert!(
        matches!(signalled, Ok(false)),
        "the saved group ID was signalled after its leader was reaped: {signalled:?}"
    );
    assert!(survived, "a signal reached the reaped leader's group ID");
    Ok(())
}

/// A Rust-mode drain whose worker leaves inside the grace kills the descendant the worker left at
/// the worker's exit. It signals the group while the exited leader still holds the group ID, and
/// reaps the leader after.
#[tokio::test]
async fn a_rust_mode_drain_kills_the_descendant_its_worker_left_at_the_worker_s_exit() -> Result<()>
{
    let home = tempfile::tempdir()?;
    let (mut backend, descendant) = spawn_with_descendant(
        &home,
        r#"["/bin/sh","-c","trap 'exit 0' TERM; (trap '' TERM; exec sleep 60) & echo $! > \"$GOBBY_HOME/descendant\"; while :; do sleep 0.1; done"]"#,
        Some(&GenerationSource::default()),
    )
    .await?;
    assert!(backend.worker_generation().is_some(), "a Rust-mode child");
    let grace = Duration::from_secs(20);
    let started = std::time::Instant::now();
    let drained = timeout(Duration::from_secs(10), backend.drain(grace, || {})).await??;
    assert!(
        started.elapsed() < grace / 2,
        "the drain waited {:?} after its worker exited",
        started.elapsed()
    );
    assert_eq!(
        drained.status.code(),
        Some(0),
        "the worker exited on its own"
    );
    assert!(!drained.leader_killed);
    let killed = gone_within_five_seconds(descendant).await;
    if !killed {
        // SAFETY: the descendant is this test's own process; the kill only cleans up after a failure.
        unsafe { libc::kill(descendant, libc::SIGKILL) };
    }
    assert!(killed, "the descendant outlived its worker's drain");
    Ok(())
}

/// A Rust-mode drain whose worker leaves inside the grace gives a group member that is leaving on
/// its own the bounded group wait, as after a worker's own exit, before any group kill.
#[tokio::test]
async fn a_rust_mode_drain_lets_a_leaving_member_finish_before_the_group_kill() -> Result<()> {
    let home = tempfile::tempdir()?;
    let (mut backend, descendant) = spawn_with_descendant(
        &home,
        r#"["/bin/sh","-c","sh -c 'trap \"\" TERM; echo $$ > \"$GOBBY_HOME/descendant\"; sleep 1; : > \"$GOBBY_HOME/finished\"' & trap 'exit 0' TERM; while :; do sleep 0.1; done"]"#,
        Some(&GenerationSource::default()),
    )
    .await?;
    let grace = Duration::from_secs(20);
    let started = std::time::Instant::now();
    let drained = timeout(Duration::from_secs(10), backend.drain(grace, || {})).await??;
    assert!(
        started.elapsed() < grace / 2,
        "the drain waited {:?} after its worker exited",
        started.elapsed()
    );
    assert!(!drained.leader_killed);
    let gone = gone_within_five_seconds(descendant).await;
    if !gone {
        // SAFETY: the descendant is this test's own process; the kill only cleans up after a failure.
        unsafe { libc::kill(descendant, libc::SIGKILL) };
    }
    assert!(gone, "the leaving member outlived the drain");
    assert!(
        home.path().join("finished").exists(),
        "the group was killed before a member leaving on its own could finish"
    );
    Ok(())
}

/// A worker that exits on its own closes admission at its exit, though a descendant it left keeps
/// the group alive through the bounded group wait that follows.
#[tokio::test]
async fn a_worker_s_own_exit_closes_admission_before_the_group_wait() -> Result<()> {
    use crate::front_door::worker_admission::{AdmissionState, AdmissionWriter};
    use gobby_core::bootstrap::RunMode;
    use gobby_core::family::FamilyContext;
    use gobby_core::recovery_step::{RecoveryProgress, RecoverySlot};

    let home = tempfile::tempdir()?;
    let claim = claim_pid_file(&home.path().join("gobby.pid"), Role::Daemon)?
        .context("claim the test PID file")?;
    let config = BackendConfig::from_command_json(home.path(), Some(r#"["/bin/true"]"#))?;
    let (writer, admission) = AdmissionWriter::new();
    let driver = Arc::new(
        RecoveryDriver::new(
            &[],
            Vec::new(),
            Vec::new(),
            FamilyContext::unconfigured(),
            RecoveryProgress::new(),
            RunMode::Standalone,
            0,
        )
        .with_admission(writer.clone()),
    );
    let supervisor = BackendSupervisor::with_runner(None, claim, config, RunnerMode::Rust)
        .with_recovery(Arc::clone(&driver));
    let round = driver.begin_round(&**crate::startup::progress::shared()).n;
    writer.reset(round);
    writer.bound(round);
    writer.carry_set(round, true, None);
    assert!(writer.slot_ok(round, RecoverySlot::DeadHandoffResume));
    assert!(writer.worker_serving(round));
    assert_eq!(admission.snapshot().state, AdmissionState::Open);
    let (mut backend, descendant) = spawn_with_descendant(
        &home,
        r#"["/bin/sh","-c","(trap '' TERM; exec sleep 60) & echo $! > \"$GOBBY_HOME/descendant\"; exit 0"]"#,
        Some(&GenerationSource::default()),
    )
    .await?;
    // The wait loop ends a worker only once its leader's exit was observed.
    let leader = i32::try_from(backend.child.id().context("the leader is unreaped")?)?;
    assert!(
        timeout(
            Duration::from_secs(10),
            super::group_exit::leader_exit(leader)
        )
        .await??
    );
    let observed = std::time::Instant::now();
    let closed = async {
        while admission.snapshot().state == AdmissionState::Open {
            // test-quality: allow SLEEP_IN_TEST -- a poll interval inside the test's deadline; the admission handle offers no change wait, and paused time would skip the real group wait
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        observed.elapsed()
    };
    let (status, open_after_exit) = timeout(Duration::from_secs(10), async {
        tokio::join!(supervisor.end_exited_worker(&mut backend), closed)
    })
    .await?;
    let status = status?;
    let gone = gone_within_five_seconds(descendant).await;
    if !gone {
        // SAFETY: the descendant is this test's own process; the kill only cleans up after a failure.
        unsafe { libc::kill(descendant, libc::SIGKILL) };
    }
    assert!(status.success(), "the worker exited with {status}");
    assert!(
        open_after_exit < super::group_exit::GROUP_EXIT_WAIT,
        "admission stayed Open {open_after_exit:?} after the worker exited, through the group wait"
    );
    assert!(gone, "the descendant outlived the group wait");
    Ok(())
}

/// Opens a generation for `command`'s worker, stops the supervisor, and watches admission until
/// it closes. The worker never answers its handshake, so only the stop drain ends it. With
/// `armed`, the stop waits until the worker has written that file under its home, so a worker
/// that installs a signal trap first has it in place when the stop arrives.
async fn observe_armed_stop_drain(
    command: &str,
    drain_timeout: Duration,
    armed: Option<&str>,
) -> Result<ObservedDrain> {
    use crate::front_door::worker_admission::{AdmissionState, AdmissionWriter};
    use gobby_core::bootstrap::RunMode;
    use gobby_core::family::FamilyContext;
    use gobby_core::recovery_step::{RecoveryProgress, RecoverySlot};

    let home = tempfile::tempdir()?;
    let claim = claim_pid_file(&home.path().join("gobby.pid"), Role::Daemon)?
        .context("claim the test PID file")?;
    let mut config = BackendConfig::from_command_json(home.path(), Some(command))?;
    config.drain_timeout = drain_timeout;
    config.heartbeat_interval = Duration::from_millis(100);
    let (writer, admission) = AdmissionWriter::new();
    let driver = RecoveryDriver::new(
        &[],
        Vec::new(),
        Vec::new(),
        FamilyContext::unconfigured(),
        RecoveryProgress::new(),
        RunMode::Standalone,
        0,
    )
    .with_admission(writer.clone());
    let mut supervisor = BackendSupervisor::with_runner(None, claim, config, RunnerMode::Rust)
        .with_recovery(Arc::new(driver));
    let mut states = supervisor.subscribe();
    let (stop, shutdown) = watch::channel(false);
    let observe = async {
        let pid = match *states
            .wait_for(|state| matches!(state, BackendStatus::Starting { .. }))
            .await?
        {
            BackendStatus::Starting { pid } => pid,
            _ => anyhow::bail!("wait_for returned a status other than Starting"),
        };
        let generation = admission.snapshot().generation;
        writer.bound(generation);
        writer.carry_set(generation, true, None);
        assert!(writer.slot_ok(generation, RecoverySlot::DeadHandoffResume));
        assert!(writer.worker_serving(generation));
        if let Some(armed) = armed {
            let armed = home.path().join(armed);
            while !armed.exists() {
                // test-quality: allow SLEEP_IN_TEST -- a poll for a file the worker writes; there is no change wait on it, and the call's 30 s timeout bounds it
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
        let stopped_at = std::time::Instant::now();
        stop.send_replace(true);
        while admission.snapshot().state == AdmissionState::Open {
            // test-quality: allow SLEEP_IN_TEST -- a poll interval inside the test's deadline; the admission handle offers no change wait, and paused time would skip the real drain grace
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let open_after_stop = stopped_at.elapsed();
        let leader = i32::try_from(pid)?;
        // kill(pid, 0) also succeeds for an exited worker that is not reaped yet, so it cannot
        // tell whether the worker still ran.
        let unreaped = super::group_exit::leader_unreaped(leader)?;
        let exited = !unreaped || super::child::leader_has_exited(leader);
        Ok::<_, anyhow::Error>((pid, generation, unreaped, exited, open_after_stop))
    };
    let (exit, observed) = timeout(Duration::from_secs(30), async {
        tokio::join!(supervisor.run(shutdown), observe)
    })
    .await?;
    assert_eq!(exit?, SupervisorExit::Stopped);
    let (pid, generation, unreaped_at_close, exited_at_close, open_after_stop) = observed?;
    let snapshot = admission.snapshot();
    assert_eq!(snapshot.generation, generation);
    assert_eq!(snapshot.state, AdmissionState::Unbound);
    assert!(!snapshot.opened_worker_live);
    Ok(ObservedDrain {
        pid,
        unreaped_at_close,
        exited_at_close,
        open_after_stop,
    })
}

/// Every field of lifecycle events at one level, as `name=value` text.
#[derive(Clone)]
struct LifecycleLog(Arc<StdMutex<Vec<String>>>, tracing::Level);

impl LifecycleLog {
    fn new(level: tracing::Level) -> Self {
        Self(Arc::default(), level)
    }
}

#[derive(Default)]
struct Fields(Vec<String>);

impl tracing::field::Visit for Fields {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.0.push(format!("{}={value:?}", field.name()));
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for LifecycleLog {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _context: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let metadata = event.metadata();
        if *metadata.level() != self.1 || metadata.target() != "gobby.lifecycle" {
            return;
        }
        let mut fields = Fields::default();
        event.record(&mut fields);
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(fields.0.join(" "));
    }
}

/// Stops the supervisor over `command`'s worker and returns the drain's log line with the
/// worker's pid.
async fn drain_line(
    command: &str,
    drain_timeout: Duration,
    armed: Option<&str>,
) -> Result<(String, u32)> {
    use tracing_subscriber::layer::SubscriberExt as _;
    let lines = LifecycleLog::new(tracing::Level::INFO);
    let subscriber = tracing_subscriber::Registry::default().with(lines.clone());
    let _guard = tracing::subscriber::set_default(subscriber);
    let observed = observe_armed_stop_drain(command, drain_timeout, armed).await?;
    let lines = lines
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let drained: Vec<&String> = lines
        .iter()
        .filter(|line| line.contains("worker drained"))
        .collect();
    match drained.as_slice() {
        [line] => Ok(((*line).clone(), observed.pid)),
        _ => anyhow::bail!("one drain line was logged: {lines:?}"),
    }
}

/// The stop drain logs the worker's pid, generation and how it exited: by its signal, by its
/// own exit code, or with its leader killed at the drain bound.
#[tokio::test]
async fn the_stop_drain_logs_how_the_worker_exited() -> Result<()> {
    let grace = Duration::from_secs(20);
    let (signalled, pid) = drain_line(r#"["/bin/sleep","60"]"#, grace, None).await?;
    let fields: Vec<&str> = signalled.split(' ').collect();
    for field in [
        format!("pid={pid}"),
        "generation=1".to_owned(),
        "signal=Some(15)".to_owned(),
        "code=None".to_owned(),
        "leader_killed=false".to_owned(),
    ] {
        assert!(fields.contains(&field.as_str()), "{field} in {signalled}");
    }
    let (clean, _) = drain_line(
        r#"["/bin/sh","-c","trap 'exit 0' TERM; : > \"$GOBBY_HOME/armed\"; while :; do sleep 0.1; done"]"#,
        grace,
        Some("armed"),
    )
    .await?;
    for field in ["code=Some(0)", "signal=None", "leader_killed=false"] {
        assert!(clean.contains(field), "{field} in {clean}");
    }
    let (killed, _) = drain_line(
        r#"["/bin/sh","-c","trap '' TERM; : > \"$GOBBY_HOME/armed\"; while :; do sleep 0.1; done"]"#,
        Duration::from_secs(1),
        Some("armed"),
    )
    .await?;
    for field in ["signal=Some(9)", "leader_killed=true"] {
        assert!(killed.contains(field), "{field} in {killed}");
    }
    Ok(())
}

#[tokio::test]
async fn admission_resets_when_the_handshake_loses_its_lease() -> Result<()> {
    use crate::lease::LeaseMode;
    use gobby_core::postgres_pool::{Pool, PoolSettings};
    use gobby_test_support::{
        database::start_run_database,
        hub_guard::{check_test_hub, database_url_for_tests},
    };

    let url = database_url_for_tests().context("lease test requires the isolated test hub")?;
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let database = start_run_database(&guard)?;
    let (client, connection) =
        tokio_postgres::connect(database.url(), tokio_postgres::NoTls).await?;
    let connection = tokio::spawn(connection);
    client
        .batch_execute(
            "CREATE TABLE deployment_runtime (deployment_token text PRIMARY KEY, \
             fencing_epoch bigint NOT NULL, grant_signing_secret text NOT NULL, \
             epoch_updated_at timestamptz NOT NULL)",
        )
        .await?;
    drop(client);
    connection.await??;
    let pool = Pool::build(
        database.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-admission-lease-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?;
    let mut lease =
        ActiveDaemonLease::new(Arc::new(pool), "admission-test", "test", LeaseMode::Hub)?;
    assert!(lease.try_acquire().await?);
    assert_admission_resets_on_exit(Some(lease), SupervisorExit::LeaseLost).await
}

/// A protocol violation in the handshake refuses the supervisor, and the refusal names the
/// handshake as its reason.
#[test]
fn handshake_sticky_failure_refuses_the_supervisor() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let supervisor = rust_mode_supervisor(&home);
    let exit = supervisor.handle_handshake_failure(&WorkerStartError::Handshake(
        WorkerCallError::Protocol(ProtocolViolation::Malformed),
    ));
    assert_eq!(exit, Some(SupervisorExit::Refused));
    let state = supervisor.subscribe();
    assert_eq!(
        state.borrow().clone(),
        BackendStatus::Refused {
            reason: "worker handshake failed: protocol".to_owned(),
        }
    );
    Ok(())
}

/// Text no public body may carry: a path, a user id, a credential, a key and a URL with userinfo
/// and query.
const SENTINELS: [&str; 5] = [
    "/Users/sentinel-home/.gobby/x",
    "sentinel-user-6f1c",
    "sentinel-pass-91ab",
    "qdrant-key-sentinel-7f3a",
    "postgresql://u:sentinel-pass-91ab@h/db?sslpassword=sentinel-query-3d",
];

/// Records the message of every warn event.
#[derive(Clone, Default)]
struct Warnings(Arc<StdMutex<Vec<String>>>);

impl Warnings {
    fn messages(&self) -> Vec<String> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

/// The `message` field of one event.
#[derive(Default)]
struct MessageOf(String);

impl tracing::field::Visit for MessageOf {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Warnings {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _context: tracing_subscriber::layer::Context<'_, S>,
    ) {
        if *event.metadata().level() != tracing::Level::WARN {
            return;
        }
        let mut message = MessageOf::default();
        event.record(&mut message);
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(message.0);
    }
}

/// Applies `error` with every warn event captured; returns the exit and the warnings.
fn fail_capturing(
    supervisor: &BackendSupervisor,
    error: &WorkerStartError,
) -> (Option<SupervisorExit>, Vec<String>) {
    use tracing_subscriber::layer::SubscriberExt as _;
    let warnings = Warnings::default();
    let subscriber = tracing_subscriber::Registry::default().with(warnings.clone());
    let exit = tracing::subscriber::with_default(subscriber, || {
        supervisor.handle_handshake_failure(error)
    });
    (exit, warnings.messages())
}

fn refused_reason(supervisor: &BackendSupervisor) -> Option<String> {
    match supervisor.subscribe().borrow().clone() {
        BackendStatus::Refused { reason } => Some(reason),
        _ => None,
    }
}

/// A worker refusal at a phase refuses the supervisor with the phase's fixed reason; the worker's
/// message reaches only the log.
#[test]
fn phase_refusal_publishes_only_the_fixed_reason() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let supervisor = rust_mode_supervisor(&home);
    let message = SENTINELS.join(" ");
    let error = WorkerStartError::PhaseRefused {
        phase: "config_runtime",
        message: message.clone(),
    };
    let (exit, warnings) = fail_capturing(&supervisor, &error);
    assert_eq!(
        exit,
        Some(SupervisorExit::Refused),
        "a phase refusal is sticky"
    );
    let reason = refused_reason(&supervisor);
    assert_eq!(
        reason.as_deref(),
        Some("worker phase config_runtime refused the start; see the daemon log"),
        "the reason is the phase's fixed text"
    );
    let reason = reason.unwrap_or_default();
    for sentinel in SENTINELS {
        assert!(
            !reason.contains(sentinel),
            "the reason holds {sentinel}: {reason}"
        );
    }
    assert!(
        warnings.iter().any(|line| line.contains(&message)),
        "no warning holds the worker's message: {warnings:?}"
    );
    Ok(())
}

/// The public refusal reason depends only on the phase Rust sent.
#[test]
fn phase_refusal_reason_never_comes_from_the_reply() {
    for phase in INIT_PHASES {
        assert_eq!(
            public_refusal_reason(phase),
            format!("worker phase {phase} refused the start; see the daemon log"),
            "{phase}"
        );
    }
    assert_eq!(
        public_refusal_reason("not_a_phase"),
        "worker refused the start; see the daemon log",
        "a phase outside INIT_PHASES gets the generic text"
    );
}

/// A phase refusal ends the lifetime: the exit is sticky, the status is Refused with the fixed
/// reason, and the next `run` returns at entry without spawning a worker. The kill and reap
/// before this mapping are backend.rs's `Failed` arm; no respawn and the kept PID claim are pinned
/// by `start_refusal_is_not_respawned` (tests/lifecycle.rs), the lease release by
/// `refused_daemon_releases_lease_to_standby`, and the service stop by `RuntimeState::run`, which
/// stops services after every supervisor exit.
#[tokio::test]
async fn phase_refusal_ends_the_lifetime_and_spawns_no_worker_again() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let mut supervisor = rust_mode_supervisor(&home);
    let exit = supervisor.handle_handshake_failure(&WorkerStartError::PhaseRefused {
        phase: "storage_and_config",
        message: "database schema does not match".to_owned(),
    });
    assert_eq!(
        exit,
        Some(SupervisorExit::Refused),
        "a phase refusal is sticky"
    );
    assert_eq!(
        refused_reason(&supervisor).as_deref(),
        Some("worker phase storage_and_config refused the start; see the daemon log"),
    );
    let (_stop, stop) = watch::channel(false);
    let next = timeout(Duration::from_secs(10), supervisor.run(stop)).await?;
    assert_eq!(
        next?,
        SupervisorExit::Refused,
        "a refused lifetime returns at entry"
    );
    assert_eq!(
        supervisor.issued_generations(),
        0,
        "no worker is spawned again"
    );
    Ok(())
}

/// A failed phase takes the crash path: no sticky exit and no refused status.
#[test]
fn phase_failure_is_a_crash() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let supervisor = rust_mode_supervisor(&home);
    let exit = supervisor.handle_handshake_failure(&WorkerStartError::PhaseFailed {
        phase: "config_runtime",
        message: "boom".to_owned(),
        error_type: "RuntimeError".to_owned(),
    });
    assert_eq!(exit, None, "a failed phase respawns");
    assert_eq!(
        refused_reason(&supervisor),
        None,
        "a failed phase never refuses"
    );
    Ok(())
}

fn refused_body() -> ErrorBody {
    ErrorBody {
        code: "phase_out_of_order".to_owned(),
        message: "phase is not the next phase".to_owned(),
    }
}

/// An initialize refusal names initialize, not the handshake, in its fixed reason.
#[test]
fn initialize_refusal_reason_differs_from_handshake() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let supervisor = rust_mode_supervisor(&home);
    let exit = supervisor.handle_handshake_failure(&WorkerStartError::Initialize(
        WorkerCallError::Refused(refused_body()),
    ));
    assert_eq!(
        exit,
        Some(SupervisorExit::Refused),
        "an initialize refusal is sticky"
    );
    assert_eq!(
        refused_reason(&supervisor).as_deref(),
        Some("worker initialize failed: refused"),
    );
    Ok(())
}

/// A handshake refusal keeps today's text.
#[test]
fn handshake_refusal_text_is_unchanged() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let supervisor = rust_mode_supervisor(&home);
    let exit = supervisor.handle_handshake_failure(&WorkerStartError::Handshake(
        WorkerCallError::Refused(refused_body()),
    ));
    assert_eq!(exit, Some(SupervisorExit::Refused));
    assert_eq!(
        refused_reason(&supervisor).as_deref(),
        Some("worker handshake failed: refused"),
    );
    Ok(())
}

fn recovery_fatal(relaunch_could_clear: bool) -> WorkerStartError {
    WorkerStartError::Recovery {
        step: "worktree_delete_recovery",
        cause: RecoveryFailure::Fatal(StartFailure {
            family: "probe_family",
            message: "probe".to_owned(),
            relaunch_could_clear,
            public_reason: None,
        }),
    }
}

/// A recovery failure with a public reason refuses with that text alone.
#[test]
fn a_refused_recovery_step_shows_its_public_reason() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let supervisor = rust_mode_supervisor(&home);
    let exit = supervisor.handle_handshake_failure(&WorkerStartError::Recovery {
        step: "worktree_delete_recovery",
        cause: RecoveryFailure::Fatal(StartFailure {
            family: "probe_family",
            message: "the private cause".to_owned(),
            relaunch_could_clear: false,
            public_reason: Some(PublicRefusal("the public reason".to_owned())),
        }),
    });
    assert_eq!(exit, Some(SupervisorExit::Refused));
    assert_eq!(
        refused_reason(&supervisor).as_deref(),
        Some("the public reason"),
    );
    Ok(())
}

/// A recovery call's error of any class, an incomplete barrier and a fatal failure a relaunch
/// could clear each take the crash path: no sticky exit and no refused status.
#[test]
fn a_recovery_start_error_is_a_crash() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let supervisor = rust_mode_supervisor(&home);
    let errors = [
        WorkerStartError::Recovery {
            step: "hook_inbox_drain",
            cause: RecoveryFailure::Call(WorkerCallError::Unknown(UnknownOutcome {
                command: "invoke",
                generation: 7,
                operation_id: "7:1".to_owned(),
            })),
        },
        WorkerStartError::Recovery {
            step: "hook_inbox_drain",
            cause: RecoveryFailure::Call(WorkerCallError::Protocol(ProtocolViolation::Malformed)),
        },
        WorkerStartError::Recovery {
            step: "hook_barrier_classification",
            cause: RecoveryFailure::BarrierIncomplete,
        },
        recovery_fatal(true),
    ];
    for error in &errors {
        assert_eq!(
            supervisor.handle_handshake_failure(error),
            None,
            "{error:?} respawns"
        );
        assert_eq!(refused_reason(&supervisor), None, "{error:?} never refuses");
    }
    Ok(())
}

/// The scripted worker's replies to the start list: each entry before `failing` ran, and
/// `failing` answers `op_failed`.
fn start_list_failing_at(failing: usize) -> ScriptedChannel {
    start_list_replies(Some(failing))
}

/// The scripted worker's replies to the first four start entries: each ran, except `failing`,
/// which answers `op_failed` and ends the script.
fn start_list_replies(failing: Option<usize>) -> ScriptedChannel {
    let ids = [
        "message_processor",
        "owner_loop_bindings",
        "coordination_waits",
        "http_serve",
    ];
    let count = failing.map_or(ids.len(), |failing| failing + 1);
    ScriptedChannel::replying(ids.iter().take(count).enumerate().map(move |(index, id)| {
        let payload = if Some(index) == failing {
            ("error", json!({"code": "op_failed", "message": "probe"}))
        } else {
            ("result", json!({"entry": id, "ran": true, "result": null}))
        };
        Ok(json!({
            "protocol_version": 1,
            "generation": 7,
            "operation_id": format!("7:{}", index + 1),
            (payload.0): payload.1,
        })
        .to_string()
        .into_bytes())
    }))
}

/// A start list that fails before the worker's listener is bound, at `owner_loop_bindings`,
/// `coordination_waits` or `http_serve`, or whose reply misses its deadline, takes the crash
/// path: no sticky exit and no refused status.
#[tokio::test(start_paused = true)]
async fn a_start_list_failure_before_bind_is_a_crash() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let supervisor = rust_mode_supervisor(&home);
    let list = [
        StartEntry::MessageProcessor,
        StartEntry::OwnerLoopBindings,
        StartEntry::CoordinationWaits,
        StartEntry::HttpServe,
    ];
    let mut errors = Vec::new();
    for (failing, entry) in [
        (1, "owner_loop_bindings"),
        (2, "coordination_waits"),
        (3, "http_serve"),
    ] {
        let mut channel = start_list_failing_at(failing);
        let mut session = WorkerSession::new(7).expect("a nonzero generation");
        let result = run_start_list(&mut channel, &mut session, &list, &[]).await;
        assert!(
            matches!(
                &result,
                Err(WorkerStartError::Recovery {
                    step: "start_list",
                    cause: RecoveryFailure::StartBeforeBind { entry: failed },
                }) if *failed == entry
            ),
            "failing at {entry}: {result:?}"
        );
        errors.extend(result.err());
    }
    let mut channel = start_list_replies(None).delayed(Duration::from_secs(301));
    let mut session = WorkerSession::new(7).expect("a nonzero generation");
    let result = run_start_list(&mut channel, &mut session, &list, &[]).await;
    assert!(
        matches!(
            &result,
            Err(WorkerStartError::Recovery {
                step: "start_list",
                cause: RecoveryFailure::Call(WorkerCallError::Unknown(_)),
            })
        ),
        "a missed deadline is an unknown outcome: {result:?}"
    );
    errors.extend(result.err());
    for error in &errors {
        assert_eq!(
            supervisor.handle_handshake_failure(error),
            None,
            "{error:?} respawns"
        );
        assert_eq!(refused_reason(&supervisor), None, "{error:?} never refuses");
    }
    Ok(())
}

/// A fatal recovery failure that no relaunch clears refuses the supervisor, with the failing
/// family's name as the reason.
#[test]
fn a_fatal_recovery_failure_a_relaunch_cannot_clear_is_a_sticky_refusal() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let supervisor = rust_mode_supervisor(&home);
    let exit = supervisor.handle_handshake_failure(&recovery_fatal(false));
    assert_eq!(exit, Some(SupervisorExit::Refused));
    assert_eq!(refused_reason(&supervisor).as_deref(), Some("probe_family"));
    Ok(())
}

#[test]
fn rust_mode_runs_its_configured_start_list() -> anyhow::Result<()> {
    static LIST: [StartEntry; 2] = [StartEntry::MessageProcessor, StartEntry::HttpServe];
    let home = tempfile::tempdir()?;
    let rust = rust_mode_supervisor(&home).with_service_list(&LIST);
    assert_eq!(
        rust.service_list(),
        &LIST,
        "a Rust-mode worker runs its list"
    );
    Ok(())
}

/// The mode a supervisor is built with is the mode it reports.
#[test]
fn with_runner_stores_the_mode() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let supervisor = rust_mode_supervisor(&home);
    assert_eq!(supervisor.runner_mode(), RunnerMode::Rust);
    Ok(())
}

/// A child spawned with a generation source serves the source's first generation, and a child
/// spawned without one serves none.
#[tokio::test]
async fn spawn_assigns_generation_from_source() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let config =
        BackendConfig::from_command_json(home.path(), Some(r#"["/bin/sh","-c","exit 0"]"#))?;
    let source = GenerationSource::default();
    let serving = BackendChild::spawn(&config, Some(&source)).await?;
    assert_eq!(serving.worker_generation(), Some(1));
    let plain = BackendChild::spawn(&config, None).await?;
    assert_eq!(plain.worker_generation(), None);
    Ok(())
}

/// The argument a probe child receives as its `$0`.
const PROBE_ARGUMENT: &str = "probe-argument";

/// Records what a probe child sees in `$GOBBY_HOME/probe.txt`: each descriptor above 2 that is
/// open at exec, the environment, its argument and how many follow it, and the text read from its
/// credential descriptor.
const PROBE_SCRIPT: &str = r#"p="$GOBBY_HOME/probe.txt"
i=3
while [ $i -le 1024 ]; do
  if [ -e "/dev/fd/$i" ]; then echo "open $i" >> "$p"; fi
  i=$((i + 1))
done
env >> "$p"
echo "arg $0" >> "$p"
echo "argc $#" >> "$p"
if [ -n "${GOBBY_WORKER_CREDENTIAL_FD-}" ]; then
  echo "credential $(cat "/dev/fd/$GOBBY_WORKER_CREDENTIAL_FD")" >> "$p"
fi
"#;

/// A backend configuration whose child runs the probe, with its home at `home`.
fn probe_config(home: &Path) -> anyhow::Result<BackendConfig> {
    let command = serde_json::to_string(&["/bin/sh", "-c", PROBE_SCRIPT, PROBE_ARGUMENT])?;
    BackendConfig::from_command_json(home, Some(&command))
}

/// Spawns the probe with `source` (a Rust-mode spawn when Some) and waits for it to exit. Returns
/// the child, which holds any worker attachment, and what the probe recorded.
async fn run_probe(
    config: &BackendConfig,
    source: Option<&GenerationSource>,
) -> anyhow::Result<(BackendChild, String)> {
    let mut child = BackendChild::spawn_fenced(config, source, Some(PROBE_EPOCH)).await?;
    let status = timeout(Duration::from_secs(10), child.child.wait()).await??;
    child.finish_stderr().await;
    assert!(status.success(), "the probe exited with {status}");
    let recorded = std::fs::read_to_string(config.home.join("probe.txt"))?;
    Ok((child, recorded))
}

/// The lease epoch a probe's lifetime is spawned under.
const PROBE_EPOCH: i64 = 7;

/// The value a probe recorded for an environment variable, when the variable was set.
fn recorded_env<'a>(recorded: &'a str, name: &str) -> Option<&'a str> {
    let prefix = format!("{name}=");
    recorded
        .lines()
        .find_map(|line| line.strip_prefix(prefix.as_str()))
}

/// A recorded environment value read as a descriptor number.
fn recorded_fd(recorded: &str, name: &str) -> Option<i32> {
    recorded_env(recorded, name).and_then(|value| value.parse::<i32>().ok())
}

/// The descriptors above 2 that the probe found open at exec.
fn recorded_descriptors(recorded: &str) -> BTreeSet<i32> {
    recorded
        .lines()
        .filter_map(|line| line.strip_prefix("open "))
        .map(|fd| {
            fd.parse::<i32>()
                .expect("the probe records descriptor numbers")
        })
        .collect()
}

/// The text the probe read from its credential descriptor, when it read one.
fn recorded_credential(recorded: &str) -> Option<&str> {
    recorded
        .lines()
        .find_map(|line| line.strip_prefix("credential "))
}

/// A Rust-mode child inherits exactly three descriptors above 2: its liveness pipe, the child end of
/// the worker channel and the credential pipe. The two worker descriptors are named by variables.
#[tokio::test]
async fn worker_link_child_end_is_the_only_inherited_channel() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let config = probe_config(home.path())?;
    let (_child, recorded) = run_probe(&config, Some(&GenerationSource::default())).await?;
    let supervisor_fd = recorded_fd(&recorded, "GOBBY_SUPERVISOR_FD");
    let channel_fd = recorded_fd(&recorded, WORKER_CHANNEL_FD_ENV);
    let credential_fd = recorded_fd(&recorded, WORKER_CREDENTIAL_FD_ENV);
    assert!(
        channel_fd.is_some() && credential_fd.is_some(),
        "a Rust-mode child is named its channel and credential descriptors"
    );
    let expected: BTreeSet<i32> = [supervisor_fd, channel_fd, credential_fd]
        .into_iter()
        .flatten()
        .collect();
    assert_eq!(
        recorded_descriptors(&recorded),
        expected,
        "exactly the liveness, channel and credential descriptors are inherited"
    );
    Ok(())
}

/// The credential reaches a Rust-mode child on its own inherited pipe. The child reads the
/// attached credential, and the credential is in neither the argument vector nor any environment
/// value.
#[tokio::test]
async fn rust_mode_credential_rides_an_inherited_pipe_only() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let config = probe_config(home.path())?;
    let (child, recorded) = run_probe(&config, Some(&GenerationSource::default())).await?;
    assert!(
        child.worker.is_some(),
        "a Rust-mode spawn attaches a worker with a credential"
    );
    let credential = child
        .worker
        .as_ref()
        .map(|worker| worker.credential.clone())
        .expect("attached above");
    // Compared without printing either value, so a failure never echoes the credential.
    assert!(
        recorded_credential(&recorded) == Some(credential.as_str()),
        "the child reads the attached credential from its own pipe"
    );
    assert_eq!(
        credential.len(),
        43,
        "32 random bytes, encoded as URL-safe base64 without padding"
    );
    assert!(
        recorded
            .lines()
            .filter(|line| !line.starts_with("credential "))
            .all(|line| !line.contains(credential.as_str())),
        "the credential is in an environment value or the probe's record outside its pipe"
    );
    assert!(
        !config
            .command
            .iter()
            .any(|arg| arg.to_string_lossy().contains(credential.as_str())),
        "the credential is in the argument vector"
    );
    Ok(())
}

/// A Rust-mode start marks the worker and names the lease epoch it holds.
#[tokio::test]
async fn rust_mode_spawn_sets_the_marker_and_fencing_epoch() -> anyhow::Result<()> {
    let rust_home = tempfile::tempdir()?;
    let (_rust, rust_recorded) = run_probe(
        &probe_config(rust_home.path())?,
        Some(&GenerationSource::default()),
    )
    .await?;
    assert_eq!(
        recorded_env(&rust_recorded, WORKER_MARKER_ENV),
        Some("1"),
        "a Rust-mode start is marked"
    );
    assert_eq!(
        recorded_env(&rust_recorded, WORKER_FENCING_EPOCH_ENV),
        Some(PROBE_EPOCH.to_string().as_str()),
        "a Rust-mode worker is named the lease epoch its lifetime holds"
    );
    Ok(())
}

/// A supervisor built without a named runner launches its backend as the marked worker: the
/// spawn carries the marker with its channel and credential descriptors, and the child holds the
/// worker attachment.
#[tokio::test]
async fn the_default_supervisor_launches_a_marked_worker() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let claim = claim_pid_file(&home.path().join("gobby.pid"), Role::Daemon)?
        .expect("fresh pid file is claimable");
    let supervisor = BackendSupervisor::with_lease(None, claim, probe_config(home.path())?);
    let (child, recorded) = run_probe(&supervisor.config, supervisor.spawn_generations()).await?;
    assert_eq!(
        recorded_env(&recorded, WORKER_MARKER_ENV),
        Some("1"),
        "a default start is marked"
    );
    assert!(
        recorded_fd(&recorded, WORKER_CHANNEL_FD_ENV).is_some()
            && recorded_fd(&recorded, WORKER_CREDENTIAL_FD_ENV).is_some(),
        "a default start is named its channel and credential descriptors"
    );
    assert!(
        child.worker.is_some(),
        "a default start holds the worker attachment"
    );
    Ok(())
}

/// Each spawn draws its worker generation exactly once: the child serves the drawn value, and the
/// supervisor's source has issued exactly one.
#[tokio::test]
async fn one_spawn_draws_one_generation() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let supervisor = rust_mode_supervisor(&home);
    let child = BackendChild::spawn(&supervisor.config, supervisor.spawn_generations()).await?;
    assert_eq!(
        child.worker_generation(),
        Some(1),
        "the first spawn serves the first generation"
    );
    assert_eq!(
        supervisor.issued_generations(),
        1,
        "one spawn draws one generation"
    );
    Ok(())
}

/// Counts the child starts the supervisor reports. Returns once `want` have been seen, or once the
/// state channel closes.
async fn count_starts(states: &mut watch::Receiver<BackendStatus>, want: usize) -> usize {
    let mut seen = 0;
    loop {
        if matches!(*states.borrow_and_update(), BackendStatus::Starting { .. }) {
            seen += 1;
            if seen == want {
                return seen;
            }
        }
        if states.changed().await.is_err() {
            return seen;
        }
    }
}

/// A Rust-mode child that ends before it answers its handshake is a crash. The supervisor starts
/// the next child, and each start draws a new generation.
#[tokio::test]
async fn rust_mode_channel_loss_respawns_with_a_new_generation() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let mut supervisor = rust_mode_supervisor(&home);
    // The probe child exits at once but stays unreaped, so a drain would hold it for its whole
    // grace budget. This test is about the respawn, so it shortens that budget.
    supervisor.config.drain_timeout = Duration::from_secs(1);
    let mut states = supervisor.subscribe();
    let (stop, stop_rx) = watch::channel(false);
    let observed = async {
        let starts = timeout(Duration::from_secs(30), count_starts(&mut states, 2))
            .await
            .unwrap_or(0);
        // Stop the supervisor whether or not a restart was seen, so that its run ends.
        let _ = stop.send(true);
        starts
    };
    let (exit, starts) = tokio::join!(supervisor.run(stop_rx), observed);
    exit?;
    assert!(
        starts >= 2,
        "the supervisor started {starts} children; a lost handshake must respawn the child"
    );
    assert!(
        supervisor.issued_generations() >= 2,
        "each start draws a generation, and {} were drawn",
        supervisor.issued_generations()
    );
    Ok(())
}

/// A Rust-mode start of the real worker answers the handshake over its attached channel with the
/// embedded schema identity and the three commands. As in production, the supervisor's lease holds
/// this home's deployment_runtime row before the spawn: the worker binds its read-only view of that
/// row before serving. The row lives in a run database on the isolated test hub.
#[tokio::test]
async fn rust_mode_handshake_against_real_python() -> anyhow::Result<()> {
    use crate::lease::LeaseMode;
    use gobby_core::postgres_pool::{Pool, PoolSettings};
    use gobby_test_support::{
        database::start_run_database,
        hub_guard::{check_test_hub, database_url_for_tests},
    };
    use std::os::unix::fs::PermissionsExt;

    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let python = repo_root.join(".venv/bin/python");
    assert!(
        python.is_file(),
        "the real-worker test needs the checkout's interpreter at {}",
        python.display()
    );
    let hub_url =
        database_url_for_tests().context("DATABASE_URL must name the isolated test hub")?;
    let guard = check_test_hub(Some(&hub_url), &|name| std::env::var(name).ok(), None)?;
    let database = start_run_database(&guard)?;
    let database_url = database.url().to_owned();
    let (client, connection) =
        tokio_postgres::connect(&database_url, tokio_postgres::NoTls).await?;
    let connection = tokio::spawn(connection);
    client
        .batch_execute(
            "CREATE TABLE deployment_runtime (deployment_token text PRIMARY KEY, \
             fencing_epoch bigint NOT NULL, grant_signing_secret text NOT NULL, \
             epoch_updated_at timestamptz NOT NULL)",
        )
        .await?;
    drop(client);
    connection.await??;
    let home = tempfile::tempdir()?;
    let pool = Pool::build(
        &database_url,
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-real-worker-handshake-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?;
    let mut lease = ActiveDaemonLease::new(
        Arc::new(pool),
        "real-worker-handshake-test",
        &gobby_core::grant::deployment_token(home.path()),
        LeaseMode::Hub,
    )?;
    assert!(
        lease.try_acquire().await?,
        "the test lease writes the deployment row"
    );
    let files_home = home.path().join("files-home");
    std::fs::create_dir(&files_home)?;
    let bootstrap = home.path().join("bootstrap.yaml");
    std::fs::write(
        &bootstrap,
        format!(
            "database_url: {}\nfiles_home: {}\n",
            serde_json::to_string(&database_url)?,
            serde_json::to_string(&files_home.display().to_string())?,
        ),
    )?;
    std::fs::set_permissions(&bootstrap, std::fs::Permissions::from_mode(0o600))?;
    // The handshake bound is the production deadline, and it starts when the request is written.
    // The worker reads its channel only after its imports, so the prelude imports the worker's
    // modules, then touches the marker, then runs the runner as `-m gobby.runner` would. The test
    // starts the handshake only once the marker exists, so interpreter start and imports spend
    // the test's own bound instead of the handshake's.
    let imported = home.path().join("imported");
    let prelude = "import os, pathlib, runpy\n\
                   import gobby.runner, gobby.worker.channel, gobby.worker.facade\n\
                   pathlib.Path(os.environ['HANDSHAKE_TEST_IMPORTED_PATH']).touch()\n\
                   runpy.run_module('gobby.runner', run_name='__main__', alter_sys=True)\n";
    let command = serde_json::to_string(&[
        python.display().to_string(),
        "-c".to_owned(),
        prelude.to_owned(),
    ])?;
    let mut config = BackendConfig::from_command_json(home.path(), Some(&command))?;
    config
        .environment
        .insert("PYTHONPATH".into(), repo_root.join("src").into_os_string());
    for (name, value) in [
        ("DATABASE_URL", database_url.as_str()),
        ("GOBBY_TEST_PROTECT", "1"),
        ("GOBBY_ALLOW_WORKTREE_DAEMON", "1"),
    ] {
        config.environment.insert(name.into(), value.into());
    }
    config.environment.insert(
        "HANDSHAKE_TEST_IMPORTED_PATH".into(),
        imported.clone().into_os_string(),
    );
    // The worker launches at the epoch the lease holds, as an admitted lifetime's spawn does.
    let epoch = lease.write_fence().map(|fence| fence.epoch());
    let mut child =
        BackendChild::spawn_fenced(&config, Some(&GenerationSource::default()), epoch).await?;
    assert!(
        child.worker.is_some(),
        "a Rust-mode spawn attaches the worker channel"
    );
    timeout(Duration::from_secs(300), async {
        while !imported.exists() {
            if let Some(status) = child.child.try_wait()? {
                anyhow::bail!("the worker exited with {status} before it finished its imports");
            }
            // test-quality: allow SLEEP_IN_TEST -- a poll interval inside a deadline loop; the marker is a file another process creates, which offers no event to await, and paused time would advance over the real interpreter start
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Ok(())
    })
    .await
    .context("the worker did not finish its imports within 300 s")??;
    let mut attachment = child.worker.take().expect("attached above");
    let supervisor = rust_mode_supervisor(&home);
    let handshake = supervisor
        .handshake_worker_for(
            RunnerMode::Rust,
            &mut attachment.link,
            &mut attachment.session,
            &attachment.credential,
        )
        .await
        .map_err(|error| anyhow::anyhow!("the Rust handshake failed: {error:?}"))?;
    let result = match handshake {
        WorkerHandshake::Ready(result) => result,
        other => anyhow::bail!("the Rust handshake did not complete: {other:?}"),
    };
    assert_eq!(
        result.schema_identity,
        serde_json::to_value(SchemaIdentityContract::embedded())
            .expect("the installed schema contract serializes"),
        "the worker reports the embedded schema identity"
    );
    assert_eq!(
        result.commands,
        ["handshake", "initialize", "invoke"],
        "the worker serves the three commands"
    );
    // Closing the parent's end ends the worker's serve loop. The worker must then exit on its own,
    // and the test reaps it, so that no worker process outlives the test.
    drop(attachment);
    let status = timeout(Duration::from_secs(30), child.child.wait())
        .await
        .context("the worker did not exit after its channel closed")??;
    child.finish_stderr().await;
    assert!(
        status.success(),
        "the worker exited with {status} after its channel closed"
    );
    Ok(())
}

/// The startup gate's place in the supervised lifetime (E1, G3, H2, I2): after the entry
/// heartbeat, on the held lease, before a second heartbeat and the admission. The cases that
/// need a held lease run on the isolated test hub under the lease fixtures' key, each with its
/// own temporary home, token and prefix, in nextest's serial database group.
mod gate {
    const PRIVATE_RECOVERY_DETAIL: &str = "fixture-private-recovery-detail";

    struct FatalRecovery {
        relaunch_could_clear: bool,
    }

    impl gobby_core::recovery_step::NativeRecoveryStep for FatalRecovery {
        fn run<'a>(
            &'a self,
            _: &'a gobby_core::family::FamilyContext,
            _: gobby_core::recovery_step::StepInput<'a>,
        ) -> gobby_core::route_family::BoxFut<
            'a,
            std::result::Result<
                gobby_core::recovery_step::StepOutput,
                gobby_core::family::lifecycle::HookError,
            >,
        > {
            Box::pin(async move {
                Err(gobby_core::family::lifecycle::HookError::Fatal {
                    message: PRIVATE_RECOVERY_DETAIL.into(),
                    relaunch_could_clear: self.relaunch_could_clear,
                })
            })
        }
    }

    #[tokio::test]
    async fn no_worker_fatal_recovery_omits_private_error_details() -> anyhow::Result<()> {
        let (exit, lines) = capture_fatal_recovery(false).await?;
        assert!(matches!(exit?, SupervisorExit::Refused));
        assert!(lines.iter().any(|line| line.contains("fixture-recovery")));
        assert!(
            lines
                .iter()
                .all(|line| !line.contains(PRIVATE_RECOVERY_DETAIL)),
            "a native recovery failure logged its internal message"
        );
        Ok(())
    }

    #[tokio::test]
    async fn no_worker_relaunchable_recovery_returns_a_safe_error() -> anyhow::Result<()> {
        let (exit, _) = capture_fatal_recovery(true).await?;
        let error = exit.expect_err("relaunchable recovery ends the supervisor");
        assert!(error.to_string().contains("fixture-recovery"));
        assert!(!format!("{error:#}").contains(PRIVATE_RECOVERY_DETAIL));
        Ok(())
    }

    async fn capture_fatal_recovery(
        relaunch_could_clear: bool,
    ) -> anyhow::Result<(anyhow::Result<SupervisorExit>, Vec<String>)> {
        use crate::lifecycle::recovery::RECOVERY_ORDER;
        use gobby_core::recovery_step::{RecoveryRegistry, StepTiming};
        use tracing_subscriber::layer::SubscriberExt as _;

        let registry = RecoveryRegistry::default();
        registry
            .register(
                "fixture-recovery",
                RecoverySlot::HookInboxDrain,
                StepTiming::EveryStart,
                Arc::new(FatalRecovery {
                    relaunch_could_clear,
                }),
            )
            .expect("register the refusing recovery step");
        let driver = Arc::new(RecoveryDriver::new(
            RECOVERY_ORDER,
            registry.freeze(),
            Vec::new(),
            gobby_core::family::FamilyContext::unconfigured(),
            RecoveryProgress::new(),
            gobby_core::bootstrap::RunMode::Standalone,
            0,
        ));
        let home = tempfile::tempdir()?;
        let mut supervisor = supervisor_over(home.path(), None, RunnerMode::Rust, EXIT_AT_ONCE)
            .without_child()
            .with_recovery(driver);
        let lines = LifecycleLog::new(tracing::Level::ERROR);
        let subscriber = tracing_subscriber::Registry::default().with(lines.clone());
        let _guard = tracing::subscriber::set_default(subscriber);
        let (_stop, stopped) = watch::channel(false);
        let exit = timeout(Duration::from_secs(5), supervisor.run(stopped)).await?;
        let lines = lines.0.lock().expect("captured lifecycle logs").clone();
        Ok((exit, lines))
    }

    struct RetryDrain {
        calls: AtomicUsize,
        called: Notify,
    }

    struct RetryClassification;

    impl gobby_core::recovery_step::NativeRecoveryStep for RetryClassification {
        fn run<'a>(
            &'a self,
            _: &'a gobby_core::family::FamilyContext,
            input: gobby_core::recovery_step::StepInput<'a>,
        ) -> gobby_core::route_family::BoxFut<
            'a,
            std::result::Result<
                gobby_core::recovery_step::StepOutput,
                gobby_core::family::lifecycle::HookError,
            >,
        > {
            Box::pin(async move {
                use gobby_core::recovery_step::{BarrierOutcome, StepOutput};

                assert!(
                    input.drain.is_some(),
                    "only a successful drain reaches classification"
                );
                Ok(StepOutput::Outcome(BarrierOutcome {
                    settled: true,
                    session_recovery_safe: true,
                    excluded_session_ids: Vec::new(),
                    queued_run_ids: Vec::new(),
                    queued_session_ids: Vec::new(),
                }))
            })
        }
    }

    impl gobby_core::recovery_step::NativeRecoveryStep for RetryDrain {
        fn run<'a>(
            &'a self,
            _: &'a gobby_core::family::FamilyContext,
            _: gobby_core::recovery_step::StepInput<'a>,
        ) -> gobby_core::route_family::BoxFut<
            'a,
            std::result::Result<
                gobby_core::recovery_step::StepOutput,
                gobby_core::family::lifecycle::HookError,
            >,
        > {
            Box::pin(async move {
                use gobby_core::family::lifecycle::HookError;
                use gobby_core::recovery_step::{DrainFields, StepOutput};

                let call = self.calls.fetch_add(1, Ordering::SeqCst);
                self.called.notify_one();
                if call == 0 {
                    return Err(HookError::Ordinary {
                        message: "the first drain failed".into(),
                    });
                }
                Ok(StepOutput::Drain(DrainFields {
                    replayed: 0,
                    timed_out: false,
                    unresolved_run_ids: Vec::new(),
                    unresolved_session_ids: Vec::new(),
                    residue_hook_count: 0,
                    live_hook_count: 0,
                    receipt_count: 0,
                }))
            })
        }
    }

    #[tokio::test]
    async fn no_worker_retries_failed_native_drain_on_the_same_lease() -> anyhow::Result<()> {
        hub_case(async |hub| {
            let (exit, calls) = check_no_worker_drain_retry(hub, false).await?;
            assert!(matches!(exit, SupervisorExit::Stopped));
            assert_eq!(calls, 2);
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn no_worker_lease_loss_during_retry_delay_cancels_the_round() -> anyhow::Result<()> {
        hub_case(async |hub| {
            let (exit, calls) = check_no_worker_drain_retry(hub, true).await?;
            assert!(matches!(exit, SupervisorExit::LeaseLost));
            assert_eq!(calls, 1);
            Ok(())
        })
        .await
    }

    async fn check_no_worker_drain_retry(
        hub: &Hub,
        lose_lease: bool,
    ) -> anyhow::Result<(SupervisorExit, usize)> {
        use crate::lifecycle::recovery::RECOVERY_ORDER;
        use gobby_core::recovery_step::{RecoveryRegistry, StepTiming};

        let (lease, _) = held_lease(hub).await?;
        let first_fence = lease
            .lock_as("test capture lease")
            .await
            .write_fence()
            .unwrap();
        let drain = Arc::new(RetryDrain {
            calls: AtomicUsize::new(0),
            called: Notify::new(),
        });
        let registry = RecoveryRegistry::default();
        registry
            .register(
                "fixture-hooks",
                RecoverySlot::HookInboxDrain,
                StepTiming::EveryStart,
                drain.clone(),
            )
            .expect("register the native drain");
        registry
            .register(
                "fixture-hooks",
                RecoverySlot::HookBarrierClassification,
                StepTiming::EveryStart,
                Arc::new(RetryClassification),
            )
            .expect("register the native classification");
        let progress = RecoveryProgress::new();
        let driver = Arc::new(RecoveryDriver::new(
            RECOVERY_ORDER,
            registry.freeze(),
            Vec::new(),
            gobby_core::family::FamilyContext::unconfigured(),
            progress.clone(),
            gobby_core::bootstrap::RunMode::Standalone,
            0,
        ));
        let mut supervisor = supervisor_over(
            hub.home.path(),
            Some(Arc::clone(&lease)),
            RunnerMode::Rust,
            EXIT_AT_ONCE,
        )
        .without_child()
        .with_recovery(driver);
        supervisor.config.heartbeat_interval = Duration::from_millis(100);
        let (stop, stopped) = watch::channel(false);
        let observe = async {
            let result = async {
                timeout(Duration::from_secs(5), drain.called.notified())
                    .await
                    .context("the no-worker supervisor runs the native drain")?;
                let first = progress.current();
                assert!(first.failed.contains(&RecoverySlot::HookInboxDrain));
                assert!(
                    !first
                        .succeeded
                        .contains(&RecoverySlot::HookBarrierClassification)
                );
                if lose_lease {
                    lease.lock_as("test lose lease").await.loss().publish();
                } else {
                    timeout(Duration::from_secs(10), drain.called.notified())
                        .await
                        .context("the no-worker supervisor retries the failed native drain")?;
                    let second = progress.current();
                    assert_ne!(second.spawn, first.spawn);
                    assert!(second.succeeded.contains(&RecoverySlot::HookInboxDrain));
                    assert!(
                        second
                            .succeeded
                            .contains(&RecoverySlot::HookBarrierClassification)
                    );
                    let next_fence = lease
                        .lock_as("test check lease")
                        .await
                        .write_fence()
                        .unwrap();
                    assert_eq!(next_fence.epoch(), first_fence.epoch());
                }
                Ok::<_, anyhow::Error>(())
            }
            .await;
            if !lose_lease || result.is_err() {
                stop.send_replace(true);
            }
            result
        };
        let (exit, observed) = tokio::join!(
            timeout(Duration::from_secs(20), supervisor.run(stopped)),
            observe
        );
        observed?;
        Ok((exit??, drain.calls.load(Ordering::SeqCst)))
    }

    use super::*;
    use crate::lease::{LeaseMode, LeaseState};
    use crate::startup::gate::tests::hub::{Hub, Session, hub_case};
    use crate::startup::gate::{
        GATE_DEADLINE, GateError, GatePause, GateRequest, PausePoint, StartGate, sever_with,
    };
    use futures_util::future::BoxFuture;
    use gobby_core::deployment::terminal_fence_key;
    use gobby_core::postgres_pool::{Pool, PoolSettings};
    use gobby_core::recovery_step::{RecoveryProgress, RecoverySlot};
    use gobby_core::write_fence::WriteFence;
    use std::future::Future;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Notify;

    /// A backend command that exits at once; the cases that admit stop before any spawn.
    const EXIT_AT_ONCE: &str = r#"["/bin/sh","-c","exit 0"]"#;

    /// The ordered record of a case's gate and lease work.
    #[derive(Clone, Default)]
    struct Log(Arc<StdMutex<Vec<String>>>);

    impl Log {
        fn push(&self, entry: impl Into<String>) {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(entry.into());
        }

        fn entries(&self) -> Vec<String> {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        }
    }

    fn entries(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    /// `supervisor` with a lease registry builder that records `admit` each time a Rust-mode
    /// lifetime starts its lease work, and that stops the lifetime then when `stop` is set.
    fn recording(
        supervisor: BackendSupervisor,
        log: &Log,
        stop: Option<watch::Sender<bool>>,
    ) -> BackendSupervisor {
        let log = log.clone();
        let build = move || {
            log.push("admit");
            if let Some(stop) = &stop {
                stop.send_replace(true);
            }
            Arc::new(crate::periodic::Registry::new(Vec::new()))
        };
        supervisor.with_periodic(build, crate::periodic::AdmissionDeps { hub: true })
    }

    /// What a scripted gate does on the held lease.
    enum Script {
        /// Commits at once.
        Pass,
        /// Answers this error.
        Fail(GateError),
        /// Publishes the lease lost, then commits, so the heartbeat after the gate fails.
        LoseLease,
        /// Records the lease session's last statement, as another session sees it.
        ObserveLease {
            observer: Arc<Session>,
            lease_name: String,
        },
        /// Signals `entered`, then never finishes.
        Hold(Arc<Notify>),
        /// The real gate over `token`, paused before its first termination when `pause` is set,
        /// recording what it answered.
        Real {
            token: String,
            pause: Option<Arc<GatePause>>,
            answered: Arc<StdMutex<Option<Result<(), GateError>>>>,
        },
    }

    /// A gate that counts its runs, records `gate` and then runs its script.
    struct ScriptedGate {
        log: Log,
        runs: AtomicUsize,
        script: Script,
    }

    impl ScriptedGate {
        fn new(log: &Log, script: Script) -> Arc<Self> {
            Arc::new(Self {
                log: log.clone(),
                runs: AtomicUsize::new(0),
                script,
            })
        }

        fn runs(&self) -> usize {
            self.runs.load(Ordering::SeqCst)
        }
    }

    impl StartGate for ScriptedGate {
        fn run<'a>(
            &'a self,
            lease: &'a mut ActiveDaemonLease,
        ) -> BoxFuture<'a, Result<(), GateError>> {
            Box::pin(async move {
                self.runs.fetch_add(1, Ordering::SeqCst);
                match &self.script {
                    Script::Pass => {
                        self.log.push("gate");
                        Ok(())
                    }
                    Script::Fail(error) => {
                        self.log.push("gate");
                        Err(error.clone())
                    }
                    Script::LoseLease => {
                        self.log.push("gate");
                        lease.loss().publish();
                        Ok(())
                    }
                    Script::ObserveLease {
                        observer,
                        lease_name,
                    } => {
                        let last = observer
                            .client
                            .query_opt(
                                "SELECT query FROM pg_stat_activity WHERE application_name = $1",
                                &[lease_name],
                            )
                            .await
                            .ok()
                            .flatten()
                            .and_then(|row| row.try_get::<_, String>(0).ok())
                            .unwrap_or_default();
                        self.log.push(format!("gate after {last}"));
                        Ok(())
                    }
                    Script::Hold(entered) => {
                        self.log.push("gate");
                        entered.notify_one();
                        std::future::pending().await
                    }
                    Script::Real {
                        token,
                        pause,
                        answered,
                    } => {
                        self.log.push("gate");
                        let request = GateRequest {
                            token,
                            exclude_family: None,
                            deadline: GATE_DEADLINE,
                        };
                        let outcome = sever_with(lease, request, pause.clone()).await;
                        *answered
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) =
                            Some(outcome.clone());
                        outcome
                    }
                }
            })
        }
    }

    /// A supervisor over `home`'s PID file and `command`, with a short drain.
    fn supervisor_over(
        home: &Path,
        lease: Option<Arc<NamedLock<ActiveDaemonLease>>>,
        mode: RunnerMode,
        command: &str,
    ) -> BackendSupervisor {
        let claim = claim_pid_file(&home.join("gobby.pid"), Role::Daemon)
            .expect("pid file is writable")
            .expect("fresh pid file is claimable");
        let mut config =
            BackendConfig::from_command_json(home, Some(command)).expect("backend config");
        config.drain_timeout = Duration::from_secs(2);
        BackendSupervisor::with_runner(lease, claim, config, mode)
    }

    /// The case's lease, acquired, behind the supervisor's lock.
    async fn held_lease(hub: &Hub) -> anyhow::Result<(Arc<NamedLock<ActiveDaemonLease>>, String)> {
        let mut lease = hub.lease()?;
        anyhow::ensure!(lease.try_acquire().await?, "the case acquires the lease");
        let name = lease.application_name().to_owned();
        Ok((Arc::new(NamedLock::new(lease)), name))
    }

    /// Runs `supervisor`'s lifetime beside `during`, which may flip `stop`.
    async fn run_beside(
        supervisor: &mut BackendSupervisor,
        stop: watch::Receiver<bool>,
        during: impl Future<Output = ()>,
    ) -> Result<SupervisorExit> {
        let (exit, ()) = tokio::join!(
            timeout(Duration::from_secs(60), supervisor.run(stop)),
            during
        );
        exit.context("the lifetime ended within 60 s")?
    }

    fn describe(exit: &Result<SupervisorExit>) -> String {
        match exit {
            Ok(exit) => format!("{exit:?}"),
            Err(error) => format!("Err({error:#})"),
        }
    }

    #[tokio::test]
    async fn no_lease_runtime_runs_no_gate() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let log = Log::default();
        let gate = ScriptedGate::new(&log, Script::Pass);
        let supervisor = supervisor_over(home.path(), None, RunnerMode::Rust, EXIT_AT_ONCE)
            .without_child()
            .with_gate(gate.clone());
        let (stop, stopped) = watch::channel(false);
        let mut supervisor = recording(supervisor, &log, Some(stop));

        let exit = run_beside(&mut supervisor, stopped, async {}).await;

        assert_eq!(describe(&exit), "Stopped", "the no-lease lifetime runs");
        assert_eq!(gate.runs(), 0, "a node owns no hub, so no gate runs");
        assert_eq!(log.entries(), entries(&["admit"]));
        Ok(())
    }

    #[tokio::test]
    async fn standby_start_never_runs_gate() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        // Never acquired, so the entry heartbeat fails without a statement; nothing connects.
        let pool = Pool::build(
            "postgresql://gobby_test:gobby_test@127.0.0.1:60892/gobby_test",
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-gate-standby-fixture".to_owned(),
                acquire_timeout: Duration::from_secs(1),
            },
        )?;
        let lease = ActiveDaemonLease::new(
            Arc::new(pool),
            "gate-standby-fixture",
            "0123456789abcdef",
            LeaseMode::Standalone,
        )?;
        let log = Log::default();
        let gate = ScriptedGate::new(&log, Script::Pass);
        let supervisor = supervisor_over(
            home.path(),
            Some(Arc::new(NamedLock::new(lease))),
            RunnerMode::Rust,
            EXIT_AT_ONCE,
        )
        .with_gate(gate.clone());
        let (stop, stopped) = watch::channel(false);
        let mut supervisor = recording(supervisor, &log, Some(stop));

        let exit = run_beside(&mut supervisor, stopped, async {}).await;

        assert_eq!(describe(&exit), "Standby", "an unheld lease goes Standby");
        assert_eq!(gate.runs(), 0, "a Standby start never fences");
        assert_eq!(log.entries(), Vec::<String>::new(), "nothing is admitted");
        Ok(())
    }

    #[tokio::test]
    async fn gate_runs_after_heartbeat_before_admit() -> anyhow::Result<()> {
        hub_case(async |hub| {
            let (lease, lease_name) = held_lease(hub).await?;
            let observer = Arc::new(hub.session("gdaemon-gate-fixture-observer").await?);
            let log = Log::default();
            let gate = ScriptedGate::new(
                &log,
                Script::ObserveLease {
                    observer,
                    lease_name,
                },
            );
            let supervisor =
                supervisor_over(hub.home.path(), Some(lease), RunnerMode::Rust, EXIT_AT_ONCE)
                    .with_gate(gate.clone());
            let (stop, stopped) = watch::channel(false);
            let mut supervisor = recording(supervisor, &log, Some(stop));

            let exit = run_beside(&mut supervisor, stopped, async {}).await;

            assert_eq!(
                log.entries(),
                entries(&["gate after SELECT 1", "admit"]),
                "the gate follows the entry heartbeat and precedes lease work admission"
            );
            assert_eq!(describe(&exit), "Stopped");
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn gate_runs_at_same_point_in_no_worker_form() -> anyhow::Result<()> {
        hub_case(async |hub| {
            let (lease, lease_name) = held_lease(hub).await?;
            let observer = Arc::new(hub.session("gdaemon-gate-fixture-observer").await?);
            let log = Log::default();
            let gate = ScriptedGate::new(
                &log,
                Script::ObserveLease {
                    observer,
                    lease_name,
                },
            );
            let supervisor =
                supervisor_over(hub.home.path(), Some(lease), RunnerMode::Rust, EXIT_AT_ONCE)
                    .without_child()
                    .with_gate(gate.clone());
            let (stop, stopped) = watch::channel(false);
            let mut supervisor = recording(supervisor, &log, Some(stop));

            let exit = run_beside(&mut supervisor, stopped, async {}).await;

            assert_eq!(
                log.entries(),
                entries(&["gate after SELECT 1", "admit"]),
                "the no-worker lifetime fences at the worker form's point"
            );
            assert_eq!(describe(&exit), "Stopped");
            Ok(())
        })
        .await
    }

    async fn with_prior_repair(
        supervisor: BackendSupervisor,
        lease: &NamedLock<ActiveDaemonLease>,
    ) -> (BackendSupervisor, RecoveryProgress) {
        let progress = RecoveryProgress::new();
        let driver = Arc::new(RecoveryDriver::new(
            &[],
            Vec::new(),
            Vec::new(),
            gobby_core::family::FamilyContext::unconfigured(),
            progress.clone(),
            gobby_core::bootstrap::RunMode::Standalone,
            0,
        ));
        let supervisor = supervisor.with_recovery(driver);
        let mut held = lease.lock_as("fixture recovery").await;
        supervisor.configure_epoch_retirement(&mut held);
        progress.begin_attempt(1);
        progress.succeed(1, RecoverySlot::MemoryProjectionRepair);
        progress.succeed(1, RecoverySlot::MemoryDreamReconcile);
        (supervisor, progress)
    }

    #[tokio::test]
    async fn no_worker_regains_the_lease_without_recovery() -> anyhow::Result<()> {
        hub_case(async |hub| {
            let (lease, _) = held_lease(hub).await?;
            let supervisor = supervisor_over(
                hub.home.path(),
                Some(Arc::clone(&lease)),
                RunnerMode::Rust,
                EXIT_AT_ONCE,
            )
            .without_child();
            let mut held = lease.lock_as("no-worker recovery").await;
            supervisor.configure_epoch_retirement(&mut held);
            let epoch = held.fence().expect("initial fence").epoch;
            held.loss().publish();
            assert!(held.try_acquire().await?);
            assert!(held.fence().expect("new fence").epoch > epoch);
            assert_eq!(
                *held.subscribe().borrow(),
                gobby_core::family::LeaseState::Active
            );
            held.release().await
        })
        .await
    }

    #[tokio::test]
    async fn lease_lost_between_gate_commit_and_admit_returns_standby() -> anyhow::Result<()> {
        hub_case(async |hub| {
            let (lease, _) = held_lease(hub).await?;
            let log = Log::default();
            let gate = ScriptedGate::new(&log, Script::LoseLease);
            let supervisor = supervisor_over(
                hub.home.path(),
                Some(Arc::clone(&lease)),
                RunnerMode::Rust,
                EXIT_AT_ONCE,
            )
            .without_child()
            .with_gate(gate.clone());
            let (supervisor, progress) = with_prior_repair(supervisor, &lease).await;
            let (stop, stopped) = watch::channel(false);
            let mut supervisor = recording(supervisor, &log, Some(stop));

            let exit = run_beside(&mut supervisor, stopped, async {}).await;

            assert_eq!(
                describe(&exit),
                "Standby",
                "the heartbeat after the gate fails"
            );
            assert_eq!(
                log.entries(),
                entries(&["gate"]),
                "nothing is admitted after the gate when the lease is lost"
            );
            let mut held = lease.lock_as("reacquire after heartbeat loss").await;
            assert!(held.try_acquire().await?);
            assert!(
                progress.current().succeeded.is_empty(),
                "post-gate loss retired repair"
            );
            held.release().await?;
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn lease_lost_gate_refusal_goes_standby_not_exit_one() -> anyhow::Result<()> {
        hub_case(async |hub| {
            let (lease, _) = held_lease(hub).await?;
            let log = Log::default();
            let gate = ScriptedGate::new(
                &log,
                Script::Fail(GateError::LeaseLost("fixture lease loss".to_owned())),
            );
            let supervisor = supervisor_over(
                hub.home.path(),
                Some(Arc::clone(&lease)),
                RunnerMode::Rust,
                EXIT_AT_ONCE,
            )
            .without_child()
            .with_gate(gate.clone());
            let (supervisor, progress) = with_prior_repair(supervisor, &lease).await;
            let (stop, stopped) = watch::channel(false);
            let mut supervisor = recording(supervisor, &log, Some(stop));

            let exit = run_beside(&mut supervisor, stopped, async {}).await;

            assert_eq!(
                describe(&exit),
                "Standby",
                "a lost lease is Standby, never exit 1"
            );
            assert_eq!(log.entries(), entries(&["gate"]), "nothing is admitted");
            let mut held = lease.lock_as("reacquire after gate loss").await;
            held.loss().publish();
            assert!(held.try_acquire().await?);
            assert!(
                progress.current().succeeded.is_empty(),
                "gate loss retired repair"
            );
            held.release().await?;
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn gate_runs_before_first_worker_spawn() -> anyhow::Result<()> {
        hub_case(async |hub| {
            let (lease, _) = held_lease(hub).await?;
            let log = Log::default();
            let gate = ScriptedGate::new(&log, Script::Pass);
            let command = r#"["/bin/sh","-c","exec sleep 30"]"#;
            let supervisor =
                supervisor_over(hub.home.path(), Some(lease), RunnerMode::Rust, command)
                    .with_gate(gate);
            let (stop, stopped) = watch::channel(false);
            let mut supervisor = recording(supervisor, &log, None);
            let (release_spawn, held) = watch::channel(true);
            let parked = Arc::new(Notify::new());
            supervisor.spawn_hold = Some(ExitReadHold {
                held,
                parked: Arc::clone(&parked),
            });
            let mut at_spawn = None;

            let exit = run_beside(&mut supervisor, stopped, async {
                if timeout(Duration::from_secs(10), parked.notified())
                    .await
                    .is_ok()
                {
                    at_spawn = Some(log.entries());
                }
                stop.send_replace(true);
                release_spawn.send_replace(false);
            })
            .await;

            let at_spawn = at_spawn.expect("the first worker spawned");
            assert_eq!(
                at_spawn.first().map(String::as_str),
                Some("gate"),
                "the gate runs before the first worker spawn: {at_spawn:?}"
            );
            assert_eq!(describe(&exit), "Stopped");
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn shutdown_during_gate_admits_nothing() -> anyhow::Result<()> {
        assert_gate_admits_nothing(false).await?;
        assert_gate_admits_nothing(true).await
    }

    fn commit_gate_stop(control: &StopControl) {
        use crate::lifecycle::stop::control::{StopIntent, StopRequest};
        let reservation = control
            .begin(Instant::now())
            .expect("a free stop reservation");
        assert!(
            reservation
                .hand_off(StopRequest {
                    intent: StopIntent::Stop,
                    drain_terminals: false,
                    source: "test",
                    marker: None,
                })
                .is_ok()
        );
    }

    async fn assert_gate_admits_nothing(committed: bool) -> anyhow::Result<()> {
        hub_case(async |hub| {
            let (lease, _) = held_lease(hub).await?;
            let entered = Arc::new(Notify::new());
            let log = Log::default();
            let gate = ScriptedGate::new(&log, Script::Hold(Arc::clone(&entered)));
            let supervisor =
                supervisor_over(hub.home.path(), Some(lease), RunnerMode::Rust, EXIT_AT_ONCE)
                    .without_child()
                    .with_gate(gate.clone());
            let control = supervisor.stop_control();
            let (stop, stopped) = watch::channel(false);
            let mut supervisor = recording(supervisor, &log, None);

            let observe = async {
                assert!(
                    timeout(Duration::from_secs(5), entered.notified())
                        .await
                        .is_ok(),
                    "the gate entered"
                );
                if committed {
                    commit_gate_stop(&control);
                } else {
                    stop.send_replace(true);
                }
            };
            let (exit, ()) = tokio::join!(
                timeout(Duration::from_secs(5), supervisor.run(stopped)),
                observe
            );
            assert!(exit.is_ok(), "a stop must cancel the blocked startup gate");
            let exit = exit.expect("gate ended");

            assert_eq!(
                log.entries(),
                entries(&["gate"]),
                "a stop during the gate admits nothing"
            );
            assert_eq!(describe(&exit), "Stopped");
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn gate_failure_exits_one() -> anyhow::Result<()> {
        hub_case(async |hub| {
            let (lease, _) = held_lease(hub).await?;
            let log = Log::default();
            let reason = "Predecessor fence deadline expired (fixture)";
            let gate = ScriptedGate::new(&log, Script::Fail(GateError::Failed(reason.to_owned())));
            let supervisor = supervisor_over(
                hub.home.path(),
                Some(Arc::clone(&lease)),
                RunnerMode::Rust,
                EXIT_AT_ONCE,
            )
            .without_child()
            .with_gate(gate.clone());
            let (stop, stopped) = watch::channel(false);
            let mut supervisor = recording(supervisor, &log, Some(stop));

            let exit = run_beside(&mut supervisor, stopped, async {}).await;

            assert_eq!(
                describe(&exit),
                format!("Err({reason})"),
                "a gate failure is the lifetime's error, which ends serve with status 1"
            );
            assert_eq!(log.entries(), entries(&["gate"]), "nothing is admitted");
            assert!(
                claim_pid_file(&hub.home.path().join("gobby.pid"), Role::Daemon)?.is_some(),
                "the PID claim was taken and released"
            );
            assert!(
                lease.lock_as("test").await.fence().is_none(),
                "the lease was released"
            );
            let mut next = hub.lease()?;
            assert!(
                next.try_acquire().await?,
                "another start can take the lease"
            );
            next.release().await?;
            Ok(())
        })
        .await
    }

    /// Runs `supervisor`'s lifetime with an admission that records `services` and keeps the
    /// write fence it was handed.
    async fn run_logging_admission(
        supervisor: &mut BackendSupervisor,
        stop: watch::Receiver<bool>,
        log: &Log,
    ) -> (Result<SupervisorExit>, Option<Option<WriteFence>>) {
        let mut admitted = None;
        let exit = timeout(
            Duration::from_secs(60),
            supervisor.run_admitting(stop, async |fence| {
                log.push("services");
                admitted = Some(fence);
                Ok(())
            }),
        )
        .await
        .unwrap_or_else(|_| Err(anyhow::anyhow!("the lifetime did not end within 60 s")));
        (exit, admitted)
    }

    /// The lease's services start only once the gate has committed and the lease is rechecked,
    /// bound to the epoch the lease holds.
    #[tokio::test]
    async fn services_start_after_the_gate_under_the_lease_fence() -> anyhow::Result<()> {
        hub_case(async |hub| {
            let (lease, _) = held_lease(hub).await?;
            let epoch = lease
                .lock_as("test")
                .await
                .fence()
                .map(|fence| fence.epoch)
                .context("a held lease has a fence")?;
            let log = Log::default();
            let gate = ScriptedGate::new(&log, Script::Pass);
            let supervisor =
                supervisor_over(hub.home.path(), Some(lease), RunnerMode::Rust, EXIT_AT_ONCE)
                    .without_child()
                    .with_gate(gate.clone());
            let (stop, stopped) = watch::channel(false);
            let mut supervisor = recording(supervisor, &log, Some(stop));

            let (exit, admitted) = run_logging_admission(&mut supervisor, stopped, &log).await;

            assert_eq!(
                log.entries(),
                entries(&["gate", "services", "admit"]),
                "no service starts before the gate returns"
            );
            assert_eq!(
                admitted,
                Some(Some(WriteFence::new(&hub.token, epoch))),
                "the services are bound to the held lease's epoch"
            );
            assert_eq!(describe(&exit), "Stopped");
            Ok(())
        })
        .await
    }

    /// A failed gate activates nothing, and the lease is released.
    #[tokio::test]
    async fn gate_failure_activates_no_service() -> anyhow::Result<()> {
        hub_case(async |hub| {
            let (lease, _) = held_lease(hub).await?;
            let log = Log::default();
            let reason = "Predecessor fence deadline expired (fixture)";
            let gate = ScriptedGate::new(&log, Script::Fail(GateError::Failed(reason.to_owned())));
            let supervisor = supervisor_over(
                hub.home.path(),
                Some(Arc::clone(&lease)),
                RunnerMode::Rust,
                EXIT_AT_ONCE,
            )
            .without_child()
            .with_gate(gate.clone());
            let (stop, stopped) = watch::channel(false);
            let mut supervisor = recording(supervisor, &log, Some(stop));

            let (exit, admitted) = run_logging_admission(&mut supervisor, stopped, &log).await;

            assert_eq!(describe(&exit), format!("Err({reason})"));
            assert_eq!(log.entries(), entries(&["gate"]), "nothing is activated");
            assert_eq!(admitted, None, "the admission never ran");
            assert!(
                lease.lock_as("test").await.fence().is_none(),
                "the lease was released"
            );
            Ok(())
        })
        .await
    }

    /// An admission that fails ends the lifetime with its error, starts no lease work, and
    /// releases the lease.
    #[tokio::test]
    async fn failed_admission_releases_the_lease() -> anyhow::Result<()> {
        hub_case(async |hub| {
            let (lease, _) = held_lease(hub).await?;
            let log = Log::default();
            let gate = ScriptedGate::new(&log, Script::Pass);
            let supervisor = supervisor_over(
                hub.home.path(),
                Some(Arc::clone(&lease)),
                RunnerMode::Rust,
                EXIT_AT_ONCE,
            )
            .without_child()
            .with_gate(gate.clone());
            let (stop, stopped) = watch::channel(false);
            let mut supervisor = recording(supervisor, &log, Some(stop));

            let exit = timeout(
                Duration::from_secs(60),
                supervisor.run_admitting(stopped, async |_| {
                    log.push("services");
                    anyhow::bail!("family fixture failed to activate")
                }),
            )
            .await?;

            assert_eq!(describe(&exit), "Err(family fixture failed to activate)");
            assert_eq!(log.entries(), entries(&["gate", "services"]));
            assert!(
                lease.lock_as("test").await.fence().is_none(),
                "the lease was released"
            );
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn granted_pid_claim_with_denied_hub_lease_leaves_predecessor_connected()
    -> anyhow::Result<()> {
        hub_case(async |hub| {
            // A stand-in active daemon holds the hub lease.
            let mut active = hub.lease()?;
            assert!(
                active.try_acquire().await?,
                "the stand-in active daemon holds it"
            );
            let predecessor = hub.predecessor("active-daemon").await?;
            let mut ours = hub.lease()?;
            assert!(!ours.try_acquire().await?, "this start's lease is denied");
            let log = Log::default();
            let gate = ScriptedGate::new(
                &log,
                Script::Real {
                    token: hub.token.clone(),
                    pause: None,
                    answered: Arc::default(),
                },
            );
            let supervisor = supervisor_over(
                hub.home.path(),
                Some(Arc::new(NamedLock::new(ours))),
                RunnerMode::Rust,
                EXIT_AT_ONCE,
            )
            .with_gate(gate.clone());
            let (stop, stopped) = watch::channel(false);
            let mut supervisor = recording(supervisor, &log, Some(stop));

            let exit = run_beside(&mut supervisor, stopped, async {}).await;

            assert_eq!(describe(&exit), "Standby", "a denied lease goes Standby");
            assert_eq!(gate.runs(), 0, "a Standby start never fences");
            assert!(
                hub.alive(predecessor.pid).await?,
                "the active daemon's backend stays connected"
            );
            active.release().await
        })
        .await
    }

    #[tokio::test]
    async fn real_takeover_severs_predecessor_backends() -> anyhow::Result<()> {
        hub_case(async |hub| {
            let predecessor = hub.predecessor("predecessor").await?;
            let (lease, _) = held_lease(hub).await?;
            let log = Log::default();
            let answered = Arc::new(StdMutex::new(None));
            let gate = ScriptedGate::new(
                &log,
                Script::Real {
                    token: hub.token.clone(),
                    pause: None,
                    answered: Arc::clone(&answered),
                },
            );
            let supervisor =
                supervisor_over(hub.home.path(), Some(lease), RunnerMode::Rust, EXIT_AT_ONCE)
                    .without_child()
                    .with_gate(gate.clone());
            let (stop, stopped) = watch::channel(false);
            let mut supervisor = recording(supervisor, &log, Some(stop));

            let exit = run_beside(&mut supervisor, stopped, async {}).await;

            assert_eq!(
                log.entries(),
                entries(&["gate", "admit"]),
                "the takeover fences before it admits"
            );
            assert_eq!(
                *answered
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
                Some(Ok(())),
                "the gate committed"
            );
            assert!(
                hub.gone_within(predecessor.pid).await?,
                "the predecessor's backend is severed"
            );
            assert_eq!(describe(&exit), "Stopped");
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn lease_session_killed_between_fence_and_sever_terminates_nothing() -> anyhow::Result<()>
    {
        hub_case(async |hub| {
            let predecessor = hub.predecessor("predecessor").await?;
            let (lease, lease_name) = held_lease(hub).await?;
            let pause = Arc::new(GatePause::at(PausePoint::Start));
            let answered = Arc::new(StdMutex::new(None));
            let log = Log::default();
            let gate = ScriptedGate::new(
                &log,
                Script::Real {
                    token: hub.token.clone(),
                    pause: Some(Arc::clone(&pause)),
                    answered: Arc::clone(&answered),
                },
            );
            let supervisor =
                supervisor_over(hub.home.path(), Some(lease), RunnerMode::Rust, EXIT_AT_ONCE)
                    .without_child()
                    .with_gate(gate.clone());
            let (stop, stopped) = watch::channel(false);
            let mut supervisor = recording(supervisor, &log, Some(stop));
            let contender = StdMutex::new(None::<ActiveDaemonLease>);
            let took = AtomicUsize::new(0);

            let exit = run_beside(&mut supervisor, stopped, async {
                if timeout(Duration::from_secs(10), pause.reached())
                    .await
                    .is_err()
                {
                    return;
                }
                // The gate holds the fence on the lease session; that session dies.
                if hub.terminate_own_lease_session(&lease_name).await.is_err() {
                    return;
                }
                // The server has confirmed termination, so the contender can take the lease.
                // Successful acquisition upserts deployment_runtime.
                if let Ok(mut next) = hub.lease()
                    && next.try_acquire().await.is_ok_and(|acquired| acquired)
                {
                    took.fetch_add(1, Ordering::SeqCst);
                    *contender
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(next);
                }
                pause.resume();
            })
            .await;

            assert_eq!(
                took.load(Ordering::SeqCst),
                1,
                "the contender took the lease"
            );
            assert!(
                matches!(
                    *answered
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner),
                    Some(Err(GateError::LeaseLost(_)))
                ),
                "the old gate's next statement fails and it answers LeaseLost"
            );
            assert!(
                hub.alive(predecessor.pid).await?,
                "the old gate terminated nothing once its session died"
            );
            assert_eq!(describe(&exit), "Standby", "the old start goes Standby");
            assert_eq!(log.entries(), entries(&["gate"]), "nothing is admitted");
            let next = contender
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            if let Some(mut next) = next {
                next.release().await?;
            }
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn stop_during_gate_drops_the_lease_with_the_transaction() -> anyhow::Result<()> {
        hub_case(async |hub| {
            let exit = stop_gate_and_check_cleanup(hub, false).await?;
            assert_eq!(exit, SupervisorExit::Stopped);
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn stop_request_during_gate_admits_nothing() -> anyhow::Result<()> {
        hub_case(async |hub| {
            let exit = stop_gate_and_check_cleanup(hub, true).await?;
            assert_eq!(exit, SupervisorExit::Stopped);
            Ok(())
        })
        .await
    }

    async fn stop_gate_and_check_cleanup(hub: &Hub, committed: bool) -> Result<SupervisorExit> {
        let predecessor = hub.predecessor("predecessor").await?;
        let (lease, _) = held_lease(hub).await?;
        let states = lease.lock_as("test").await.subscribe();
        let pause = Arc::new(GatePause::at(PausePoint::Start));
        let log = Log::default();
        let gate = ScriptedGate::new(
            &log,
            Script::Real {
                token: hub.token.clone(),
                pause: Some(Arc::clone(&pause)),
                answered: Arc::default(),
            },
        );
        let supervisor =
            supervisor_over(hub.home.path(), Some(lease), RunnerMode::Rust, EXIT_AT_ONCE)
                .without_child()
                .with_gate(gate.clone());
        let control = supervisor.stop_control();
        let (stop, stopped) = watch::channel(false);
        let mut supervisor = recording(supervisor, &log, None);
        let reached = AtomicUsize::new(0);

        let observe = async {
            assert!(
                timeout(Duration::from_secs(10), pause.reached())
                    .await
                    .is_ok(),
                "the gate reached its pause"
            );
            reached.fetch_add(1, Ordering::SeqCst);
            if committed {
                commit_gate_stop(&control);
            } else {
                stop.send_replace(true);
            }
        };
        let (exit, ()) = tokio::join!(
            timeout(Duration::from_secs(12), supervisor.run(stopped)),
            observe
        );
        assert!(exit.is_ok(), "the stop cancelled the held gate transaction");
        let exit = exit.expect("gate ended");

        assert_eq!(
            reached.load(Ordering::SeqCst),
            1,
            "the gate reached its pause"
        );
        assert_eq!(log.entries(), entries(&["gate"]), "nothing is admitted");
        let key = terminal_fence_key(&hub.token);
        let until = Instant::now() + Duration::from_secs(5);
        let (mut fence, mut held) = (hub.fence_holders(key).await?, hub.lease_holders().await?);
        while (!fence.is_empty() || !held.is_empty()) && Instant::now() < until {
            tokio::time::sleep(Duration::from_millis(20)).await;
            (fence, held) = (hub.fence_holders(key).await?, hub.lease_holders().await?);
        }
        assert_eq!(
            fence,
            Vec::<i32>::new(),
            "the fence lock ended with the transaction"
        );
        assert_eq!(
            held,
            Vec::<i32>::new(),
            "the lease lock ended with its session"
        );
        assert_ne!(
            *states.borrow(),
            LeaseState::Active,
            "the lease no longer reads Active"
        );
        assert!(
            hub.alive(predecessor.pid).await?,
            "nothing was severed by the dropped gate"
        );
        exit
    }
}

#[test]
fn a_drain_kill_ends_the_leader_only_when_the_leader_dies_of_it() {
    use super::child::drain_killed_leader;
    use std::os::unix::process::ExitStatusExt as _;
    use std::process::ExitStatus;

    let killed = ExitStatus::from_raw(libc::SIGKILL);
    let exited = ExitStatus::from_raw(0);
    assert!(drain_killed_leader(true, true, killed));
    // The deadline edge: the leader exited on its own as the grace ended, and the kill was
    // delivered to the descendant it left, so the leader keeps its own status.
    assert!(!drain_killed_leader(true, true, exited));
    assert!(
        !drain_killed_leader(false, true, killed),
        "no group took the kill"
    );
    assert!(
        !drain_killed_leader(true, false, killed),
        "a leader reaped inside the grace was not running at the kill"
    );
}
