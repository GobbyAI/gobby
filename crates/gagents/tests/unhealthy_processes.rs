//! The health sweep's process checks against real children of this test. No database.
#![cfg(unix)]

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use gobby_agents::run_process::{RunProcesses, SignalOutcome};
use gobby_agents::termination_requests::KillSignal;
use gobby_agents::unhealthy::process::{
    AgentProcess, ProcessIdentity, ProcessTable, SystemProcesses,
};
use uuid::Uuid;

const PROVIDER: &str = "synthetic-provider";
const SESSION: Uuid = Uuid::from_u128(501);
const OTHER_SESSION: Uuid = Uuid::from_u128(502);
/// Stays until it is signalled or its stdin closes.
const WAITS: &str = "echo ready; read -r line";
const IGNORES_SIGTERM: &str = "trap '' TERM; echo ready; read -r line";

/// A child that is killed and reaped even when its test fails.
struct Fixture(Child);

impl Fixture {
    /// Start a shell whose arguments carry the provider and [`SESSION`], and wait until its
    /// script runs.
    fn start(script: &str) -> Self {
        Self::spawn(script, None)
    }

    /// As [`Self::start`], in the process group `group`, or in a new one for zero.
    fn start_in(script: &str, group: i32) -> Self {
        Self::spawn(script, Some(group))
    }

    fn spawn(script: &str, group: Option<i32>) -> Self {
        use std::os::unix::process::CommandExt as _;

        let mut command = Command::new("/bin/sh");
        if let Some(group) = group {
            command.process_group(group);
        }
        let mut child = command
            .args(["-c", script, PROVIDER, "--session-id", &SESSION.to_string()])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("start the child");
        let mut line = String::new();
        BufReader::new(child.stdout.take().expect("child stdout"))
            .read_line(&mut line)
            .expect("the child's first line");
        assert_eq!(line.trim_end(), "ready");
        Self(child)
    }

    fn pid(&self) -> i32 {
        i32::try_from(self.0.id()).expect("a pid")
    }

    fn started(&self) -> f64 {
        match SystemProcesses.inspect(&agent(self.pid())) {
            ProcessIdentity::Matched { started } => started,
            other => panic!("the child reads as {other:?}"),
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        // Both fail only for a child that is already gone.
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn agent(pid: i32) -> AgentProcess<'static> {
    AgentProcess {
        pid,
        provider: PROVIDER,
        session: Some(SESSION),
    }
}

/// Whether the process is gone within five seconds, without its parent reaping it.
fn gone(pid: i32, started: f64) -> bool {
    let until = Instant::now() + Duration::from_secs(5);
    while SystemProcesses.running(pid, started) {
        if Instant::now() > until {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    true
}

#[test]
fn a_process_matches_only_its_own_provider_and_session() {
    let child = Fixture::start(WAITS);
    let own = agent(child.pid());
    let other_provider = AgentProcess {
        provider: "another-provider",
        ..own
    };
    let other_session = AgentProcess {
        session: Some(OTHER_SESSION),
        ..own
    };
    let no_session = AgentProcess {
        session: None,
        ..own
    };

    let started = child.started();

    assert!(SystemProcesses.running(own.pid, started));
    assert!(!SystemProcesses.running(own.pid, started - 60.0));
    assert_eq!(
        SystemProcesses.inspect(&other_provider),
        ProcessIdentity::Mismatched
    );
    // Its environment decides this one, and macOS withholds a system program's.
    assert!(matches!(
        SystemProcesses.inspect(&other_session),
        ProcessIdentity::Mismatched | ProcessIdentity::Unverifiable
    ));
    assert_eq!(
        SystemProcesses.inspect(&no_session),
        ProcessIdentity::Unverifiable
    );
}

#[test]
fn a_process_that_is_not_the_runs_own_is_never_signalled() {
    let mut child = Fixture::start(WAITS);
    let own = agent(child.pid());
    let started = child.started();
    let other_session = AgentProcess {
        session: Some(OTHER_SESSION),
        ..own
    };
    let no_session = AgentProcess {
        session: None,
        ..own
    };

    let sent = [
        SystemProcesses.signal(&own, started - 60.0, false),
        SystemProcesses.signal(&own, started - 60.0, true),
        SystemProcesses.signal(&other_session, started, false),
        SystemProcesses.signal(&no_session, started, true),
    ];

    assert_eq!(sent, [false; 4]);
    assert!(child.0.try_wait().expect("child status").is_none());
    assert!(SystemProcesses.running(own.pid, started));
}

/// These pids name a process group, init and this daemon to `kill`.
#[test]
fn reserved_pids_and_our_own_are_never_matched_or_signalled() {
    let child = Fixture::start(WAITS);
    assert!(SystemProcesses.running(child.pid(), child.started()));
    let own = i32::try_from(std::process::id()).expect("a pid");
    // This test binary's own name is in its arguments.
    let provider = "unhealthy_processes";

    for pid in [-1, 0, 1, own] {
        let process = AgentProcess {
            pid,
            provider,
            session: Some(SESSION),
        };
        assert!(
            !matches!(
                SystemProcesses.inspect(&process),
                ProcessIdentity::Matched { .. }
            ),
            "{pid}"
        );
        assert!(!SystemProcesses.signal(&process, 0.0, false), "{pid}");
    }
}

#[test]
fn a_process_that_exited_reads_as_exited_before_and_after_it_is_reaped() {
    let mut child = Fixture::start(WAITS);
    let process = agent(child.pid());
    let started = child.started();

    drop(child.0.stdin.take());
    assert!(gone(process.pid, started));
    let unreaped = SystemProcesses.inspect(&process);
    child.0.wait().expect("reap the child");
    let reaped = SystemProcesses.inspect(&process);

    assert_eq!(
        (unreaped, reaped),
        (ProcessIdentity::Exited, ProcessIdentity::Exited)
    );
}

#[test]
fn sigterm_ends_a_process_that_accepts_it() {
    let child = Fixture::start(WAITS);
    let process = agent(child.pid());
    let started = child.started();

    assert!(SystemProcesses.signal(&process, started, false));
    assert!(gone(process.pid, started));
}

#[test]
fn a_process_that_ignores_sigterm_ends_only_when_forced() {
    use std::os::unix::process::ExitStatusExt as _;

    let mut child = Fixture::start(IGNORES_SIGTERM);
    let process = agent(child.pid());
    let started = child.started();

    assert!(SystemProcesses.signal(&process, started, false));
    assert!(SystemProcesses.signal(&process, started, true));
    let status = child.0.wait().expect("reap the child");

    // SIGKILL, so the earlier SIGTERM did not end it.
    assert_eq!(status.signal(), Some(9));
}

/// Nothing about these pids is read, so nothing about them is known. Read, this process would
/// be [`ProcessIdentity::Mismatched`], which ends a run behind a live terminal.
#[test]
fn reserved_pids_and_our_own_are_not_even_read() {
    let own = i32::try_from(std::process::id()).expect("a pid");

    for pid in [-1, 0, 1, own] {
        let process = AgentProcess {
            pid,
            provider: "a-provider-in-no-arguments",
            session: Some(SESSION),
        };
        assert_eq!(
            SystemProcesses.inspect(&process),
            ProcessIdentity::Unverifiable,
            "{pid}"
        );
        assert_eq!(
            SystemProcesses.signal_group(&process, 0.0, KillSignal::Kill),
            SignalOutcome::Unproven,
            "{pid}"
        );
    }
}

#[test]
fn a_group_signal_reaches_the_whole_group_of_a_process_that_does_not_lead_it() {
    let leader = Fixture::start_in(WAITS, 0);
    let member = Fixture::start_in(WAITS, leader.pid());
    let (led, started) = (leader.started(), member.started());
    for pid in [leader.pid(), member.pid()] {
        assert_eq!(SystemProcesses.group(pid), Some(leader.pid()));
    }

    let sent = SystemProcesses.signal_group(&agent(member.pid()), started, KillSignal::Term);

    assert_eq!(sent, SignalOutcome::Sent);
    assert!(gone(member.pid(), started));
    assert!(gone(leader.pid(), led));
}

/// A signal to the whole group would end this test too.
#[test]
fn a_process_in_our_own_group_is_signalled_alone() {
    let neighbour = Fixture::start(WAITS);
    let child = Fixture::start(WAITS);
    let started = child.started();

    let sent = SystemProcesses.signal_group(&agent(child.pid()), started, KillSignal::Term);

    assert_eq!(sent, SignalOutcome::Sent);
    assert!(gone(child.pid(), started));
    assert!(SystemProcesses.running(neighbour.pid(), neighbour.started()));
}

#[test]
fn a_group_signal_is_the_one_that_was_asked_for() {
    use std::os::unix::process::ExitStatusExt as _;

    for (signal, number) in [
        (KillSignal::Hup, 1),
        (KillSignal::Int, 2),
        (KillSignal::Quit, 3),
        (KillSignal::Kill, 9),
        (KillSignal::Term, 15),
    ] {
        let mut child = Fixture::start_in(WAITS, 0);
        let sent = SystemProcesses.signal_group(&agent(child.pid()), child.started(), signal);
        assert_eq!(sent, SignalOutcome::Sent, "{signal:?}");
        let status = child.0.wait().expect("reap the child");
        assert_eq!(status.signal(), Some(number), "{signal:?}");
    }
}

#[test]
fn a_group_signal_goes_only_to_the_proven_process() {
    let mut child = Fixture::start_in(WAITS, 0);
    let own = agent(child.pid());
    let started = child.started();
    let other_session = AgentProcess {
        session: Some(OTHER_SESSION),
        ..own
    };
    for (process, started) in [(own, started - 60.0), (other_session, started)] {
        assert_eq!(
            SystemProcesses.signal_group(&process, started, KillSignal::Kill),
            SignalOutcome::Unproven,
            "{process:?}"
        );
    }
    assert!(SystemProcesses.running(own.pid, started));

    child.0.kill().expect("end the child");
    child.0.wait().expect("reap the child");
    assert_eq!(
        SystemProcesses.signal_group(&own, started, KillSignal::Kill),
        SignalOutcome::Gone
    );
}

#[test]
fn a_search_finds_the_processes_whose_arguments_name_the_session() {
    let child = Fixture::start(WAITS);

    assert!(SystemProcesses.naming(SESSION).contains(&child.pid()));
    assert_eq!(SystemProcesses.naming(OTHER_SESSION), Vec::<i32>::new());
}
