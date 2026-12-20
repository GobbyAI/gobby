//! Rows 13, 14, 15, 18 and 19 of RED 5113: a recorded group is proven before it is
//! signalled.
//!
//! Real groups are only children these tests spawn into a new group of their own; a guard
//! SIGKILLs that group and reaps its leader on every exit path, and every wait is bounded.
//! `EPERM`, the caller's lineage and a start time that changes before `killpg` are shown
//! through a fake process table, so no test signals a group it did not create.

use std::collections::VecDeque;
use std::io;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use super::group::{
    GroupSignal, GroupState, GroupSystem, Signal, recorded_group, recorded_group_with,
    signal_recorded_group, signal_recorded_group_with,
};
use super::table;

const WAIT: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(10);

/// A group this test spawned: its pgid is its leader's pid.
struct OwnGroup {
    leader: Child,
    reaped: bool,
    /// A member outlives the leader and holds the pgid after the reap.
    member: bool,
}

impl OwnGroup {
    fn spawn(script: &str) -> Self {
        let leader = Command::new("/bin/sh")
            .arg("-c")
            .arg(script)
            .process_group(0)
            .spawn()
            .expect("spawn a test group");
        Self {
            leader,
            reaped: false,
            member: false,
        }
    }

    fn with_member(mut self) -> Self {
        self.member = true;
        self
    }

    fn pid(&self) -> u32 {
        self.leader.id()
    }

    fn pgid(&self) -> i64 {
        i64::from(self.leader.id())
    }

    /// The leader's start time, read while it runs.
    fn born(&self) -> f64 {
        wait_for(|| table::start_time(self.pid())).expect("the leader's start time")
    }

    fn reap_leader(&mut self) {
        let deadline = Instant::now() + WAIT;
        while Instant::now() < deadline {
            if self
                .leader
                .try_wait()
                .expect("wait for the leader")
                .is_some()
            {
                self.reaped = true;
                return;
            }
            std::thread::sleep(POLL);
        }
        panic!("the leader did not exit within {WAIT:?}");
    }
}

impl Drop for OwnGroup {
    fn drop(&mut self) {
        // A reaped group with no member left has freed its pgid: signal nothing.
        if (!self.reaped || self.member)
            && let Ok(pgid) = libc::pid_t::try_from(self.leader.id())
        {
            // SAFETY: killpg takes plain integers; the group is one this test created.
            unsafe { libc::killpg(pgid, libc::SIGKILL) };
        }
        if !self.reaped {
            let _ = self.leader.kill();
            let _ = self.leader.wait();
        }
    }
}

/// The first `Some` `probe` answers within [`WAIT`].
fn wait_for<T>(mut probe: impl FnMut() -> Option<T>) -> Option<T> {
    let deadline = Instant::now() + WAIT;
    while Instant::now() < deadline {
        if let Some(found) = probe() {
            return Some(found);
        }
        std::thread::sleep(POLL);
    }
    None
}

/// Whether any process is in `pgid`, asked of the kernel directly.
fn member_alive(pgid: i64) -> bool {
    let pgid = libc::pid_t::try_from(pgid).expect("a pid_t pgid");
    // SAFETY: signal 0 delivers nothing.
    let found = unsafe { libc::killpg(pgid, 0) } == 0;
    found || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Whether this test's child `pid` has exited, asked with `WNOWAIT` so it stays unreaped.
/// The proof reads no process table.
fn exited_unreaped(pid: u32) -> bool {
    // id_t is u32 on Linux and macOS, the only cfgs this module builds for.
    let id: libc::id_t = pid;
    // SAFETY: an all-zero siginfo_t is a valid value for waitid to fill.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // SAFETY: waitid on this test's own child; WNOWAIT leaves it unreaped and WNOHANG
    // returns at once.
    let answered = unsafe {
        libc::waitid(
            libc::P_PID,
            id,
            &mut info,
            libc::WEXITED | libc::WNOWAIT | libc::WNOHANG,
        )
    } == 0;
    answered && info.si_signo == libc::SIGCHLD
}

/// How the fake's `killpg` answers.
#[derive(Clone, Copy)]
enum Answer {
    Delivered,
    NotPermitted,
}

impl Answer {
    fn result(self) -> io::Result<()> {
        match self {
            Self::Delivered => Ok(()),
            Self::NotPermitted => Err(io::Error::from_raw_os_error(libc::EPERM)),
        }
    }
}

/// A process table whose start times are queued: once the queue holds one value, every
/// later read answers it.
struct Fake {
    starts: Mutex<VecDeque<Option<f64>>>,
    probe: Answer,
    deliver: Answer,
    lineage: Vec<u32>,
    sent: Mutex<Vec<(u32, Signal)>>,
}

impl Fake {
    fn new(starts: &[Option<f64>], probe: Answer, deliver: Answer) -> Self {
        Self {
            starts: Mutex::new(starts.iter().copied().collect()),
            probe,
            deliver,
            lineage: vec![700, 701, 702],
            sent: Mutex::new(Vec::new()),
        }
    }

    /// Every SIGTERM or SIGKILL the code asked for; probes are left out.
    fn signals(&self) -> Vec<(u32, Signal)> {
        self.sent
            .lock()
            .expect("sent")
            .iter()
            .copied()
            .filter(|(_, signal)| *signal != Signal::Probe)
            .collect()
    }
}

impl GroupSystem for Fake {
    fn start_time(&self, _pid: u32) -> Option<f64> {
        let mut starts = self.starts.lock().expect("starts");
        if starts.len() > 1 {
            starts.pop_front().flatten()
        } else {
            starts.front().copied().flatten()
        }
    }

    fn killpg(&self, pgid: u32, signal: Signal) -> io::Result<()> {
        self.sent.lock().expect("sent").push((pgid, signal));
        match signal {
            Signal::Probe => self.probe.result(),
            Signal::Term | Signal::Kill => self.deliver.result(),
        }
    }

    fn own_lineage(&self) -> Vec<u32> {
        self.lineage.clone()
    }
}

const RECORDED: f64 = 1_700_000_000.25;

fn recorded(start: f64) -> bool {
    start == RECORDED
}

/// Row 13: an emptied group is dead.
#[test]
fn a_group_whose_every_process_exited_is_dead() {
    let mut group = OwnGroup::spawn("exit 0");
    let pgid = group.pgid();
    group.reap_leader();
    assert_eq!(recorded_group(pgid, &|_| true, &[]), GroupState::Dead);
}

/// Row 13: a running group whose leader reads its recorded start time is alive.
#[test]
fn a_running_group_with_its_recorded_leader_is_alive() {
    let group = OwnGroup::spawn("exec sleep 30");
    let born = group.born();
    assert_eq!(
        recorded_group(group.pgid(), &|start| start == born, &[]),
        GroupState::Alive
    );
}

/// Row 13: `EPERM` on the probe proves a member exists, and `EPERM` on the signal is
/// answered as denied, never escalated to SIGKILL.
#[test]
fn eperm_proves_a_member_and_a_denied_signal_is_not_escalated() {
    let fake = Fake::new(
        &[Some(RECORDED)],
        Answer::NotPermitted,
        Answer::NotPermitted,
    );
    assert_eq!(
        recorded_group_with(&fake, 4242, &recorded, &[]),
        GroupState::Alive
    );
    assert_eq!(
        signal_recorded_group_with(&fake, 4242, &recorded, &[], false),
        GroupSignal::Denied
    );
    assert_eq!(fake.signals(), vec![(4242, Signal::Term)]);
}

/// Row 13: a pgid that is not an integer above 1, or the caller's own group, is
/// unprovable and never signalled.
#[test]
fn unusable_pgids_and_the_callers_group_are_unprovable_and_never_signalled() {
    let fake = Fake::new(&[Some(RECORDED)], Answer::Delivered, Answer::Delivered);
    for pgid in [0, 1, -4242, i64::from(u32::MAX) + 1, 700] {
        assert_eq!(
            recorded_group_with(&fake, pgid, &recorded, &[]),
            GroupState::Unprovable,
            "pgid {pgid}"
        );
        assert_eq!(
            signal_recorded_group_with(&fake, pgid, &recorded, &[], true),
            GroupSignal::NotProven,
            "pgid {pgid}"
        );
    }
    assert_eq!(fake.signals(), Vec::new());
    // SAFETY: getpgrp reads the caller's own group and cannot fail.
    let own = i64::from(unsafe { libc::getpgrp() });
    assert_eq!(recorded_group(own, &|_| true, &[]), GroupState::Unprovable);
}

/// Row 14: a group lives after its leader, and with the leader gone there is no identity
/// to check, so nothing is sent.
#[test]
fn a_group_whose_leader_exited_lives_on_and_is_not_signalled() {
    let mut group = OwnGroup::spawn("sleep 30 & sleep 0.5; exit 0").with_member();
    let born = group.born();
    let pgid = group.pgid();
    group.reap_leader();
    assert!(
        member_alive(pgid),
        "fixture: the member outlives its leader"
    );
    assert_eq!(
        recorded_group(pgid, &|start| start == born, &[]),
        GroupState::Alive
    );
    assert_eq!(
        signal_recorded_group(pgid, &|start| start == born, &[], false),
        GroupSignal::LeaderGone
    );
    assert!(member_alive(pgid), "no signal reached the member");
}

/// Row 15: the leader's start time is read again immediately before `killpg`; a change
/// since the first read sends nothing.
#[test]
fn a_start_time_that_changes_before_killpg_sends_nothing() {
    let fake = Fake::new(
        &[Some(RECORDED), Some(RECORDED + 1.0)],
        Answer::Delivered,
        Answer::Delivered,
    );
    assert_eq!(
        signal_recorded_group_with(&fake, 4242, &recorded, &[], false),
        GroupSignal::NotProven
    );
    assert_eq!(fake.signals(), Vec::new());
}

/// Row 18: a group holding only its unreaped zombie leader. The table reads the zombie's
/// birth equal to the record (Linux, and macOS after GREEN 5148), so the leader matches and
/// SIGTERM is attempted; the group stays alive until the reap. Linux delivers `killpg` to a
/// zombie-only group (`Sent`). macOS answers `EPERM` for it, as it does for the signal-0
/// probe, so the result is `Denied`, which
/// `eperm_proves_a_member_and_a_denied_signal_is_not_escalated` pins as not escalated.
#[test]
fn a_group_holding_only_its_zombie_leader() {
    let mut group = OwnGroup::spawn("sleep 0.5; exit 0");
    let born = group.born();
    let pgid = group.pgid();
    let pid = group.pid();
    assert!(
        wait_for(|| exited_unreaped(pid).then_some(())).is_some(),
        "fixture: the leader exits and stays unreaped"
    );
    let matches = move |start: f64| start == born;
    assert_eq!(recorded_group(pgid, &matches, &[]), GroupState::Alive);
    #[cfg(target_os = "linux")]
    let expected = GroupSignal::Sent;
    #[cfg(target_os = "macos")]
    let expected = GroupSignal::Denied;
    assert_eq!(signal_recorded_group(pgid, &matches, &[], false), expected);
    assert_eq!(recorded_group(pgid, &matches, &[]), GroupState::Alive);
    group.reap_leader();
    assert_eq!(recorded_group(pgid, &matches, &[]), GroupState::Dead);
}

/// Row 19: a group led by the caller, one of its ancestors, or a pid the caller names (the
/// terminal host) is unprovable and never signalled.
#[test]
fn groups_led_by_the_caller_its_ancestors_or_the_host_are_refused() {
    let fake = Fake::new(&[Some(RECORDED)], Answer::Delivered, Answer::Delivered);
    for pgid in [701, 702] {
        assert_eq!(
            recorded_group_with(&fake, pgid, &recorded, &[]),
            GroupState::Unprovable,
            "lineage pgid {pgid}"
        );
        assert_eq!(
            signal_recorded_group_with(&fake, pgid, &recorded, &[], true),
            GroupSignal::NotProven,
            "lineage pgid {pgid}"
        );
    }
    assert_eq!(fake.signals(), Vec::new());

    let own = i64::from(std::process::id());
    assert_eq!(recorded_group(own, &|_| true, &[]), GroupState::Unprovable);
    // SAFETY: getppid reads the caller's parent and cannot fail.
    let parent = i64::from(unsafe { libc::getppid() });
    assert_eq!(
        recorded_group(parent, &|_| true, &[]),
        GroupState::Unprovable
    );

    let host = OwnGroup::spawn("exec sleep 30");
    let born = host.born();
    let matches = move |start: f64| start == born;
    assert_eq!(
        recorded_group(host.pgid(), &matches, &[host.pid()]),
        GroupState::Unprovable
    );
    assert_eq!(
        signal_recorded_group(host.pgid(), &matches, &[host.pid()], false),
        GroupSignal::NotProven
    );
    assert!(
        member_alive(host.pgid()),
        "the host's group was not signalled"
    );
}
