//! Runner reaping against Python's `srt_process_cleanup.py`: a runner is a process whose
//! argv names `runner.mjs` and a settings or violation-log path under exactly one run root
//! (`_run_id_from_cmdline`, :45-68); its tree is sent SIGTERM, waited on for 3 seconds,
//! and any survivor is sent SIGKILL (`_reap_roots`, :104-143). Every runner here is a
//! synthetic `/bin/sh` this test spawned, naming paths under its own temporary home.

use std::collections::BTreeSet;
use std::io;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command};
use std::thread::sleep;
use std::time::{Duration, Instant};

use gobby_core::process_identity::table;
use gobby_daemon::nodes::agents::sandbox::runner_reap::{
    RunnerWaits, discover_runners, reap_orphaned_runner_trees, reap_runner_tree,
};
use tempfile::TempDir;

use super::TestResult;

const RUN: &str = "6c1d0e2f-3a4b-4c5d-8e9f-0a1b2c3d4e5f";
const OTHER: &str = "7d2e1f30-4b5c-4d6e-9fa0-1b2c3d4e5f60";
const EXITS_ON_TERM: &str = "sleep 60 & wait";
const IGNORES_TERM: &str = "trap '' TERM; sleep 60 & wait";

/// A spawned synthetic runner leading its own process group, with its one child in that
/// group. The runner's exit is only observed (`WNOWAIT`), never reaped, until `drop`: an
/// unreaped leader keeps its pid, and so the group id, this test's, so the cleanup signal
/// to the group cannot reach any other process. Signals go to the group, never to a pid.
struct Runner {
    child: Child,
    grandchild: u32,
}

impl Runner {
    fn spawn(program: &str, script: &str, args: &[String]) -> TestResult<Self> {
        let child = Command::new("/bin/sh")
            .arg("-c")
            .arg(script)
            .arg(program)
            .args(args)
            .process_group(0)
            .spawn()?;
        let mut runner = Self {
            child,
            grandchild: 0,
        };
        let leader = runner.child.id();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let named =
                table::cmdline(leader).is_some_and(|argv| argv.iter().any(|arg| arg == program));
            let children = table::children_recursive(leader).unwrap_or_default();
            if let (true, Some(&grandchild)) = (named, children.first()) {
                runner.grandchild = grandchild;
                return Ok(runner);
            }
            if Instant::now() > deadline {
                return Err("synthetic runner did not start its child".into());
            }
            sleep(Duration::from_millis(20));
        }
    }

    /// The runner's exit as `waitid` reports it, `(si_code, si_status)`, leaving it
    /// unreaped; `None` while it runs.
    fn leader_exit(&self) -> TestResult<Option<(i32, i32)>> {
        // SAFETY: an all-zero siginfo_t is a valid out-parameter for waitid.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: `info` is a valid out-parameter; WNOWAIT leaves the child unreaped.
        let waited = unsafe {
            libc::waitid(
                libc::P_PID,
                self.child.id() as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if waited != 0 {
            return Err(io::Error::last_os_error().into());
        }
        // SAFETY: waitid filled `info`; a zero pid means the child has not exited.
        let (pid, status) = unsafe { (info.si_pid(), info.si_status()) };
        Ok((pid != 0).then_some((info.si_code, status)))
    }

    fn srt(script: &str, args: &[String]) -> TestResult<Self> {
        Self::spawn("runner.mjs", script, args)
    }

    /// Whether the runner and its child have both ended, leaving the runner unreaped.
    fn ended(&mut self) -> TestResult<bool> {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let runner_ended = self.leader_exit()?.is_some();
            if runner_ended && !table::is_alive(self.grandchild) {
                return Ok(true);
            }
            if Instant::now() > deadline {
                return Ok(false);
            }
            sleep(Duration::from_millis(20));
        }
    }

    fn running(&mut self) -> TestResult<bool> {
        Ok(self.leader_exit()?.is_none() && table::is_alive(self.grandchild))
    }
}

impl Drop for Runner {
    fn drop(&mut self) {
        // SAFETY: the leader is not yet reaped, so the group id it leads is still this
        // test's; killpg signals only that group.
        unsafe { libc::killpg(self.child.id() as libc::pid_t, libc::SIGKILL) };
        let _ = self.child.wait();
    }
}

fn settings(home: &Path, run: &str) -> String {
    home.join("run/sandbox")
        .join(run)
        .join("assets/settings.json")
        .to_string_lossy()
        .into_owned()
}

fn managed_log(home: &Path, run: &str) -> String {
    home.join("runtime/managed-executions")
        .join(run)
        .join("logs/violations.jsonl")
        .to_string_lossy()
        .into_owned()
}

#[test]
fn runner_tree_is_terminated_and_non_runners_kept() -> TestResult {
    let home = TempDir::new()?;
    let mut runner = Runner::srt(
        EXITS_ON_TERM,
        &[format!("--settings={}", settings(home.path(), RUN))],
    )?;
    let mut bystander = Runner::spawn("other.mjs", EXITS_ON_TERM, &[settings(home.path(), RUN)])?;

    let started = Instant::now();
    let signalled = reap_runner_tree(home.path(), RUN, RunnerWaits::default());

    assert_eq!(signalled, 2);
    assert!(runner.ended()?);
    assert!(started.elapsed() < Duration::from_secs(3));
    assert!(bystander.running()?);
    Ok(())
}

#[test]
fn runner_ignoring_terminate_is_killed_after_the_wait() -> TestResult {
    let home = TempDir::new()?;
    let mut runner = Runner::srt(IGNORES_TERM, &[managed_log(home.path(), RUN)])?;

    let started = Instant::now();
    let signalled = reap_runner_tree(home.path(), RUN, RunnerWaits::default());

    assert_eq!(signalled, 2);
    assert!(started.elapsed() >= Duration::from_secs(3));
    assert!(runner.ended()?);
    assert_eq!(
        runner.leader_exit()?,
        Some((libc::CLD_KILLED, libc::SIGKILL))
    );
    Ok(())
}

#[test]
fn other_and_ambiguous_runners_are_untouched() -> TestResult {
    let home = TempDir::new()?;
    let mut target = Runner::srt(EXITS_ON_TERM, &[settings(home.path(), RUN)])?;
    let mut other = Runner::srt(EXITS_ON_TERM, &[settings(home.path(), OTHER)])?;
    let mut ambiguous = Runner::srt(
        EXITS_ON_TERM,
        &[settings(home.path(), RUN), managed_log(home.path(), OTHER)],
    )?;

    let signalled = reap_runner_tree(home.path(), RUN, RunnerWaits::default());

    assert_eq!(signalled, 2);
    assert!(target.ended()?);
    assert!(other.running()?);
    assert!(ambiguous.running()?);
    Ok(())
}

#[test]
fn runner_under_another_home_is_untouched() -> TestResult {
    let home = TempDir::new()?;
    let elsewhere = TempDir::new()?;
    let mut target = Runner::srt(EXITS_ON_TERM, &[settings(home.path(), RUN)])?;
    let mut foreign = Runner::srt(EXITS_ON_TERM, &[settings(elsewhere.path(), RUN)])?;

    let signalled = reap_runner_tree(home.path(), RUN, RunnerWaits::default());

    assert_eq!(signalled, 2);
    assert!(target.ended()?);
    assert!(foreign.running()?);
    Ok(())
}

#[test]
fn orphaned_runners_are_reaped_and_active_ones_kept() -> TestResult {
    let home = TempDir::new()?;
    let mut active = Runner::srt(EXITS_ON_TERM, &[settings(home.path(), RUN)])?;
    let mut orphan = Runner::srt(EXITS_ON_TERM, &[managed_log(home.path(), OTHER)])?;

    let signalled = reap_orphaned_runner_trees(
        discover_runners(home.path()),
        &BTreeSet::from([RUN.parse()?]),
        RunnerWaits::default(),
    );

    assert_eq!(signalled, 2);
    assert!(orphan.ended()?);
    assert!(active.running()?);
    Ok(())
}

/// The caller holds the deployment fence during the reap, so all orphans share one wait.
#[test]
fn orphaned_runners_share_one_wait() -> TestResult {
    let home = TempDir::new()?;
    let mut first = Runner::srt(IGNORES_TERM, &[managed_log(home.path(), RUN)])?;
    let mut second = Runner::srt(IGNORES_TERM, &[managed_log(home.path(), OTHER)])?;
    let runners = discover_runners(home.path());

    let started = Instant::now();
    let signalled = reap_orphaned_runner_trees(runners, &BTreeSet::new(), RunnerWaits::default());
    let elapsed = started.elapsed();

    assert_eq!(signalled, 4);
    assert!(first.ended()?);
    assert!(second.ended()?);
    assert!(elapsed < Duration::from_secs(5), "took {elapsed:?}");
    Ok(())
}
