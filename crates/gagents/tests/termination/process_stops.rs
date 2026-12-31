//! Stopping a run through its own process, as `kill_agent` in `src/gobby/agents/kill.py` does
//! when no terminal host can stop it.

use std::collections::BTreeMap;

use gobby_agents::run_process::{FoundVia, ProcessStop, Processes, RunProcesses, SignalOutcome};
use gobby_agents::termination_execution::StoppedRun;
use gobby_agents::unhealthy::process::{AgentProcess, ProcessIdentity, ProcessTable};

use super::stops::LOCK_PROBE;
use super::*;

#[path = "http_cancels.rs"]
mod http_cancels;
#[path = "parked_kills.rs"]
mod parked_kills;
#[path = "self_completions.rs"]
mod self_completions;

/// The pid every seeded run recorded.
const PID: i32 = 4242;
const STARTED: f64 = 100.0;
const OWN: ProcessIdentity = ProcessIdentity::Matched { started: STARTED };
const EVERY: [KillSignal; 5] = [
    KillSignal::Term,
    KillSignal::Kill,
    KillSignal::Int,
    KillSignal::Hup,
    KillSignal::Quit,
];

/// A table that no stop may touch.
pub(crate) struct Untouched;

pub(super) const NO_PROCESSES: Processes<'static> = Processes {
    table: &Untouched,
    grace: Duration::ZERO,
};

impl ProcessTable for Untouched {
    fn inspect(&self, process: &AgentProcess<'_>) -> ProcessIdentity {
        panic!("inspected {process:?}")
    }

    fn running(&self, pid: i32, _started: f64) -> bool {
        panic!("looked at {pid}")
    }

    fn signal(&self, process: &AgentProcess<'_>, _started: f64, _force: bool) -> bool {
        panic!("signalled {process:?}")
    }
}

impl RunProcesses for Untouched {
    fn naming(&self, session: Uuid) -> Vec<i32> {
        panic!("searched for {session}")
    }

    fn group(&self, pid: i32) -> Option<i32> {
        panic!("read the group of {pid}")
    }

    fn signal_group(
        &self,
        process: &AgentProcess<'_>,
        _started: f64,
        signal: KillSignal,
    ) -> SignalOutcome {
        panic!("sent {signal:?} to {process:?}")
    }
}

/// One process of the fake table.
#[derive(Clone)]
struct Fake {
    identity: ProcessIdentity,
    /// The signals that end it.
    ends_on: Vec<KillSignal>,
    /// What a signal that does not end it leaves behind.
    after: ProcessIdentity,
    outcome: SignalOutcome,
    /// The process that leads its group; `None` when it leads its own.
    leader: Option<i32>,
}

impl Fake {
    fn reads_as(identity: ProcessIdentity) -> Self {
        Self {
            identity,
            ends_on: EVERY.to_vec(),
            after: identity,
            outcome: SignalOutcome::Sent,
            leader: None,
        }
    }

    fn ending_on(ends_on: &[KillSignal]) -> Self {
        Self {
            ends_on: ends_on.to_vec(),
            ..Self::reads_as(OWN)
        }
    }
}

struct FakeProcesses {
    url: String,
    table: Mutex<BTreeMap<i32, Fake>>,
    /// The pids whose arguments name the run's session.
    naming: Vec<i32>,
    /// What another connection does at the first signal.
    meanwhile: String,
    sent: Mutex<Vec<(i32, KillSignal)>>,
}

impl FakeProcesses {
    fn new(fixture: &Fixture, table: &[(i32, Fake)]) -> Self {
        Self {
            url: fixture.database.url().to_owned(),
            table: Mutex::new(table.iter().cloned().collect()),
            naming: Vec::new(),
            meanwhile: String::new(),
            sent: Mutex::new(Vec::new()),
        }
    }

    fn sent(&self) -> Vec<(i32, KillSignal)> {
        self.sent.lock().expect("signal recorder").clone()
    }

    /// A call that waits 50 ms between SIGTERM and SIGKILL.
    fn call<'a>(&'a self, terminal: &'a FakeTerminal, tool: Tool) -> Call<'a> {
        Call {
            processes: Processes {
                table: self,
                grace: Duration::from_millis(50),
            },
            ..Call::new(terminal, tool)
        }
    }
}

impl ProcessTable for FakeProcesses {
    fn inspect(&self, process: &AgentProcess<'_>) -> ProcessIdentity {
        assert_eq!(process.provider, "fixture");
        let table = self.table.lock().expect("process table");
        let found = table
            .get(&process.pid)
            .map_or(ProcessIdentity::Exited, |found| found.identity);
        match process.session {
            _ if found == ProcessIdentity::Exited => found,
            None => ProcessIdentity::Unverifiable,
            Some(session) => {
                assert_eq!(session, session_for(RUN));
                found
            }
        }
    }

    fn running(&self, pid: i32, started: f64) -> bool {
        let table = self.table.lock().expect("process table");
        table.get(&pid).is_some_and(|found| match found.identity {
            ProcessIdentity::Exited => false,
            ProcessIdentity::Matched { started: holding } => holding == started,
            ProcessIdentity::Mismatched | ProcessIdentity::Unverifiable => true,
        })
    }

    fn signal(&self, process: &AgentProcess<'_>, _started: f64, _force: bool) -> bool {
        panic!("a stop signals the group of {process:?}")
    }
}

impl RunProcesses for FakeProcesses {
    fn naming(&self, session: Uuid) -> Vec<i32> {
        assert_eq!(session, session_for(RUN));
        self.naming.clone()
    }

    fn group(&self, pid: i32) -> Option<i32> {
        let table = self.table.lock().expect("process table");
        table.get(&pid).map(|found| found.leader.unwrap_or(pid))
    }

    fn signal_group(
        &self,
        process: &AgentProcess<'_>,
        started: f64,
        signal: KillSignal,
    ) -> SignalOutcome {
        assert_eq!(self.inspect(process), ProcessIdentity::Matched { started });
        let first = {
            let mut sent = self.sent.lock().expect("signal recorder");
            sent.push((process.pid, signal));
            sent.len() == 1
        };
        let meanwhile = if first { self.meanwhile.as_str() } else { "" };
        // The blocking client cannot run on a runtime thread.
        std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    connect_readwrite_without_grant(&self.url)
                        .expect("process connection")
                        .batch_execute(&format!("{LOCK_PROBE}{meanwhile}"))
                        .expect("no transaction is open while a process is signalled");
                })
                .join()
                .expect("process work");
        });
        let mut table = self.table.lock().expect("process table");
        let target = &table[&process.pid];
        let outcome = target.outcome;
        let group = target.leader.unwrap_or(process.pid);
        if outcome == SignalOutcome::Sent {
            for (pid, member) in table.iter_mut() {
                if member.leader.unwrap_or(*pid) == group {
                    member.identity = if member.ends_on.contains(&signal) {
                        ProcessIdentity::Exited
                    } else {
                        member.after
                    };
                }
            }
        }
        // The system calls a process gone only once it no longer exists.
        if outcome == SignalOutcome::Gone
            && let Some(target) = table.get_mut(&process.pid)
        {
            target.identity = ProcessIdentity::Exited;
        }
        outcome
    }
}

/// A run without a terminal, after `change` to its rows.
fn without_terminal(status: &str, change: &str) -> (Fixture, AgentRunRow) {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, status, None);
    if !change.is_empty() {
        fixture.change_binding(change);
    }
    let run = admitted(&fixture, RUN);
    (fixture, run)
}

/// Leaves the session's terminal context as the only record of the pid.
fn only_in_context(parent_pid: &Value) -> String {
    format!(
        "WITH unrecorded AS ({}) {}",
        update_run("pid = NULL"),
        in_context(parent_pid)
    )
}

/// Records `parent_pid` in the session's terminal context.
fn in_context(parent_pid: &Value) -> String {
    let session = session_for(RUN);
    let context = json!({"parent_pid": parent_pid});
    format!("UPDATE sessions SET terminal_context = '{context}' WHERE id = '{session}'")
}

fn signalled(pid: i32, signal: KillSignal, found_via: FoundVia) -> ProcessStop {
    ProcessStop::Signalled {
        pid,
        signal,
        found_via,
    }
}

/// The run ended here, and `process` became of its process.
#[track_caller]
fn assert_stopped(outcome: &Stopped, status: RunStatus, process: ProcessStop) {
    let effect = match process {
        ProcessStop::Signalled { .. } => StopEffect::Killed,
        _ => StopEffect::AlreadyAbsent,
    };
    let expected = StoppedRun {
        ended: ended(status, effect),
        process: Some(process),
    };
    assert!(
        matches!(outcome, Ok(Ok(stopped)) if *stopped == expected),
        "{outcome:?}"
    );
}

#[test]
fn a_debug_kill_signals_the_recorded_process_and_leaves_the_terminal() {
    let (fixture, run) = seeded("running", "live");
    let before = fixture.stored(TERMINAL_ROW, terminal_for(RUN));
    let terminal = FakeTerminal::live();
    let processes = FakeProcesses::new(&fixture, &[(PID, Fake::reads_as(OWN))]);
    let (outcome, deliveries) = processes
        .call(&terminal, Tool::Debug)
        .stopped(&fixture, &run);
    let process = signalled(PID, KillSignal::Term, FoundVia::Run);
    assert_stopped(&outcome, RunStatus::Cancelled, process);
    assert_eq!(processes.sent(), [(PID, KillSignal::Term)]);
    assert_eq!(terminal.calls(), []);
    assert_eq!(fixture.stored(TERMINAL_ROW, terminal_for(RUN)), before);
    let row = stored_run(&fixture, RUN);
    assert_eq!(row["status"], "cancelled");
    assert_eq!(row["terminal_reason"], "user_cancelled");
    assert_eq!(row["result"], STORED_RESULT);
    assert_eq!(deliveries, existing("cancelled", None));
    fixture.teardown();
}

#[test]
fn a_run_no_host_can_stop_is_stopped_through_its_process() {
    let failed = format!("Agent {RUN} failed");
    for orphaned in [false, true] {
        for (tool, status, stored, message) in [
            (Tool::Stop, RunStatus::Cancelled, "cancelled", None),
            (CANCEL, RunStatus::Cancelled, "cancelled", None),
            (FAIL, RunStatus::Error, "error", Some(failed.as_str())),
        ] {
            let (fixture, run) = if orphaned {
                seeded("running", "orphaned")
            } else {
                without_terminal("running", "")
            };
            let terminal = FakeTerminal::live();
            let processes = FakeProcesses::new(&fixture, &[(PID, Fake::reads_as(OWN))]);
            let (outcome, deliveries) = processes.call(&terminal, tool).stopped(&fixture, &run);
            let process = signalled(PID, KillSignal::Term, FoundVia::Run);
            assert_stopped(&outcome, status, process);
            assert_eq!(processes.sent(), [(PID, KillSignal::Term)]);
            assert_eq!(terminal.calls(), []);
            assert_eq!(stored_run(&fixture, RUN)["status"], stored);
            assert_eq!(deliveries, existing(stored, message), "{tool:?}");
            fixture.teardown();
        }
    }
}

#[test]
fn a_finished_run_that_still_has_a_process_keeps_its_ending() {
    let (fixture, run) = seeded("success", "live");
    let before = stored_run(&fixture, RUN);
    let terminal = FakeTerminal::live();
    let processes = FakeProcesses::new(&fixture, &[(PID, Fake::reads_as(OWN))]);
    let (outcome, deliveries) = processes.call(&terminal, CANCEL).stopped(&fixture, &run);
    let expected = StoppedRun {
        ended: EndedRun {
            status: RunStatus::Success,
            ended_here: false,
            effect: StopEffect::Killed,
        },
        process: Some(signalled(PID, KillSignal::Term, FoundVia::Run)),
    };
    assert!(
        matches!(&outcome, Ok(Ok(stopped)) if *stopped == expected),
        "{outcome:?}"
    );
    assert_eq!(processes.sent(), [(PID, KillSignal::Term)]);
    assert_eq!(stored_run(&fixture, RUN), before);
    assert_eq!(deliveries, existing("success", None));
    fixture.teardown();
}

#[test]
fn only_sigterm_is_followed_by_sigkill() {
    for signal in [
        KillSignal::Kill,
        KillSignal::Int,
        KillSignal::Hup,
        KillSignal::Quit,
    ] {
        let (fixture, run) = without_terminal("running", "");
        let terminal = FakeTerminal::live();
        let processes = FakeProcesses::new(&fixture, &[(PID, Fake::ending_on(&[]))]);
        let call = processes.call(&terminal, Tool::Signal(signal));
        let (outcome, _) = call.stopped(&fixture, &run);
        let process = signalled(PID, signal, FoundVia::Run);
        assert_stopped(&outcome, RunStatus::Cancelled, process);
        assert_eq!(processes.sent(), [(PID, signal)]);
        fixture.teardown();
    }

    let (fixture, run) = without_terminal("running", "");
    let terminal = FakeTerminal::live();
    let stubborn = Fake::ending_on(&[KillSignal::Kill]);
    let processes = FakeProcesses::new(&fixture, &[(PID, stubborn)]);
    let (outcome, _) = processes.call(&terminal, CANCEL).stopped(&fixture, &run);
    let process = signalled(PID, KillSignal::Term, FoundVia::Run);
    assert_stopped(&outcome, RunStatus::Cancelled, process);
    let both = [(PID, KillSignal::Term), (PID, KillSignal::Kill)];
    assert_eq!(processes.sent(), both);
    fixture.teardown();
}

#[test]
fn a_run_whose_process_cannot_be_ended_stays_as_it_was() {
    let found_via = FoundVia::Run;
    let mismatch = |after_term| Refusal::ProcessMismatch {
        pid: PID,
        found_via,
        after_term,
    };
    let replaced = Fake {
        after: ProcessIdentity::Mismatched,
        ..Fake::ending_on(&[])
    };
    let answering = |outcome| Fake {
        outcome,
        ..Fake::reads_as(OWN)
    };
    let term = (PID, KillSignal::Term);
    for (process, expected, sent) in [
        (
            Fake::reads_as(ProcessIdentity::Mismatched),
            mismatch(false),
            vec![],
        ),
        (
            Fake::reads_as(ProcessIdentity::Unverifiable),
            mismatch(false),
            vec![],
        ),
        (
            answering(SignalOutcome::Unproven),
            mismatch(false),
            vec![term],
        ),
        (
            answering(SignalOutcome::Denied),
            Refusal::ProcessDenied { pid: PID },
            vec![term],
        ),
        (replaced, mismatch(true), vec![term]),
        (
            Fake::ending_on(&[]),
            Refusal::ProcessAlive {
                pid: PID,
                found_via,
            },
            vec![term, (PID, KillSignal::Kill)],
        ),
    ] {
        let (fixture, run) = without_terminal("running", "");
        let terminal = FakeTerminal::live();
        let processes = FakeProcesses::new(&fixture, &[(PID, process)]);
        let call = processes.call(&terminal, CANCEL);
        assert_eq!(refusal_without_effects(&fixture, &call, &run), expected);
        assert_eq!(processes.sent(), sent);
        fixture.teardown();
    }
}

#[test]
fn a_process_that_is_already_gone_ends_the_run() {
    let dying = Fake {
        outcome: SignalOutcome::Gone,
        ..Fake::reads_as(OWN)
    };
    for (table, process, sent) in [
        (vec![], ProcessStop::AlreadyDead { pid: PID }, vec![]),
        (
            vec![(PID, dying)],
            ProcessStop::DiedDuringSignal,
            vec![(PID, KillSignal::Term)],
        ),
    ] {
        let (fixture, run) = without_terminal("running", "");
        let terminal = FakeTerminal::live();
        let processes = FakeProcesses::new(&fixture, &table);
        let (outcome, deliveries) = processes.call(&terminal, CANCEL).stopped(&fixture, &run);
        assert_stopped(&outcome, RunStatus::Cancelled, process);
        assert_eq!(processes.sent(), sent);
        assert_eq!(deliveries, existing("cancelled", None));
        fixture.teardown();
    }
}

#[test]
fn a_run_without_a_recorded_pid_uses_its_sessions_process() {
    for parent_pid in [json!(777), json!("777")] {
        let (fixture, run) = without_terminal("running", &only_in_context(&parent_pid));
        let terminal = FakeTerminal::live();
        let processes = FakeProcesses::new(&fixture, &[(777, Fake::reads_as(OWN))]);
        let (outcome, _) = processes
            .call(&terminal, Tool::Stop)
            .stopped(&fixture, &run);
        let process = signalled(777, KillSignal::Term, FoundVia::TerminalContext);
        assert_stopped(&outcome, RunStatus::Cancelled, process);
        fixture.teardown();
    }
}

#[test]
fn a_proven_session_process_is_stopped_before_the_run_ends() {
    const SESSION: i32 = 777;
    let own = || Fake::reads_as(OWN);
    let stubborn = Fake::ending_on(&[KillSignal::Kill]);
    let grouped = Fake {
        leader: Some(PID),
        ..own()
    };
    let other = Fake::reads_as(ProcessIdentity::Mismatched);
    let [term, kill, int] = [KillSignal::Term, KillSignal::Kill, KillSignal::Int];
    let by_int = signalled(PID, int, FoundVia::Run);
    let by_run = signalled(PID, term, FoundVia::Run);
    let by_session = signalled(SESSION, term, FoundVia::TerminalContext);
    for (tool, table, process, sent) in [
        // The recorded process is gone, and the session's is the agent.
        (
            CANCEL,
            vec![(SESSION, own())],
            by_session,
            vec![(SESSION, term)],
        ),
        // Two groups.
        (
            CANCEL,
            vec![(PID, own()), (SESSION, stubborn.clone())],
            by_run,
            vec![(PID, term), (SESSION, term), (SESSION, kill)],
        ),
        // One group gets one signal.
        (
            CANCEL,
            vec![(PID, own()), (SESSION, grouped.clone())],
            by_run,
            vec![(PID, term)],
        ),
        // The session's process gets SIGTERM whatever was asked, and only its group is killed.
        (
            Tool::Signal(int),
            vec![(PID, Fake::ending_on(&[])), (SESSION, stubborn.clone())],
            by_int,
            vec![(PID, int), (SESSION, term), (SESSION, kill)],
        ),
        (
            Tool::Signal(int),
            vec![(PID, own()), (SESSION, grouped)],
            by_int,
            vec![(PID, term)],
        ),
        // A process that is not the run's is left alone.
        (
            CANCEL,
            vec![(PID, own()), (SESSION, other)],
            by_run,
            vec![(PID, term)],
        ),
        (
            CANCEL,
            vec![(SESSION, Fake::reads_as(ProcessIdentity::Mismatched))],
            ProcessStop::AlreadyDead { pid: PID },
            vec![],
        ),
        // A debug kill keeps to the recorded process.
        (
            Tool::Debug,
            vec![(PID, own()), (SESSION, own())],
            by_run,
            vec![(PID, term)],
        ),
    ] {
        let (fixture, run) = without_terminal("running", &in_context(&json!(SESSION)));
        let terminal = FakeTerminal::live();
        let processes = FakeProcesses::new(&fixture, &table);
        let (outcome, _) = processes.call(&terminal, tool).stopped(&fixture, &run);
        assert_stopped(&outcome, RunStatus::Cancelled, process);
        assert_eq!(processes.sent(), sent);
        fixture.teardown();
    }

    // The recorded pid is another process now: the session's is stopped, and the run stays.
    let (fixture, run) = without_terminal("running", &in_context(&json!(SESSION)));
    let terminal = FakeTerminal::live();
    let reused = Fake::reads_as(ProcessIdentity::Mismatched);
    let processes = FakeProcesses::new(&fixture, &[(PID, reused), (SESSION, stubborn)]);
    let expected = Refusal::ProcessMismatch {
        pid: PID,
        found_via: FoundVia::Run,
        after_term: false,
    };
    assert_eq!(
        refusal_without_effects(&fixture, &processes.call(&terminal, CANCEL), &run),
        expected
    );
    assert_eq!(processes.sent(), [(SESSION, term), (SESSION, kill)]);
    fixture.teardown();

    // A session process that outlives SIGKILL keeps the run as it was.
    let (fixture, run) = without_terminal("running", &in_context(&json!(SESSION)));
    let terminal = FakeTerminal::live();
    let table = [(PID, own()), (SESSION, Fake::ending_on(&[]))];
    let processes = FakeProcesses::new(&fixture, &table);
    let expected = Refusal::ProcessAlive {
        pid: SESSION,
        found_via: FoundVia::TerminalContext,
    };
    assert_eq!(
        refusal_without_effects(&fixture, &processes.call(&terminal, CANCEL), &run),
        expected
    );
    fixture.teardown();
}

#[test]
fn a_search_signals_only_a_process_proven_to_be_the_runs() {
    let own = || Fake::reads_as(OWN);
    let other = || Fake::reads_as(ProcessIdentity::Mismatched);
    let term = KillSignal::Term;
    for (table, expected) in [
        (vec![(20, own())], signalled(20, term, FoundVia::Search)),
        (
            vec![(20, own()), (30, own()), (40, other())],
            signalled(30, term, FoundVia::SearchOfSeveral),
        ),
        (vec![(20, other()), (30, other())], ProcessStop::NoTarget),
        (vec![], ProcessStop::NoTarget),
    ] {
        let (fixture, run) = without_terminal("running", &update_run("pid = NULL"));
        let terminal = FakeTerminal::live();
        let processes = FakeProcesses {
            naming: table.iter().map(|(pid, _)| *pid).collect(),
            ..FakeProcesses::new(&fixture, &table)
        };
        let (outcome, _) = processes.call(&terminal, CANCEL).stopped(&fixture, &run);
        assert_stopped(&outcome, RunStatus::Cancelled, expected);
        let sent = match expected {
            ProcessStop::Signalled { pid, .. } => vec![(pid, term)],
            _ => vec![],
        };
        assert_eq!(processes.sent(), sent);
        fixture.teardown();
    }

    // The only hit is not the run's: that is a refusal, and the run stays.
    let (fixture, run) = without_terminal("running", &update_run("pid = NULL"));
    let terminal = FakeTerminal::live();
    let processes = FakeProcesses {
        naming: vec![20],
        ..FakeProcesses::new(&fixture, &[(20, other())])
    };
    let expected = Refusal::ProcessMismatch {
        pid: 20,
        found_via: FoundVia::Search,
        after_term: false,
    };
    assert_eq!(
        refusal_without_effects(&fixture, &processes.call(&terminal, CANCEL), &run),
        expected
    );
    assert_eq!(processes.sent(), []);
    fixture.teardown();
}

#[test]
fn a_run_without_a_session_never_has_its_pid_signalled() {
    let gone = update_run("child_session_id = NULL");
    let (fixture, run) = without_terminal("running", &gone);
    let terminal = FakeTerminal::live();
    let processes = FakeProcesses::new(&fixture, &[(PID, Fake::reads_as(OWN))]);
    let expected = Refusal::ProcessMismatch {
        pid: PID,
        found_via: FoundVia::Run,
        after_term: false,
    };
    assert_eq!(
        refusal_without_effects(&fixture, &processes.call(&terminal, CANCEL), &run),
        expected
    );
    fixture.change_binding(&update_run("pid = NULL"));
    let run = admitted(&fixture, RUN);
    let (outcome, _) = processes.call(&terminal, CANCEL).stopped(&fixture, &run);
    assert_stopped(&outcome, RunStatus::Cancelled, ProcessStop::NoTarget);
    assert_eq!(processes.sent(), []);
    fixture.teardown();

    // A dead pid needs no proof.
    let (fixture, run) = without_terminal("running", &gone);
    let processes = FakeProcesses::new(&fixture, &[]);
    let (outcome, _) = processes.call(&terminal, CANCEL).stopped(&fixture, &run);
    let dead = ProcessStop::AlreadyDead { pid: PID };
    assert_stopped(&outcome, RunStatus::Cancelled, dead);
    fixture.teardown();
}

#[test]
fn a_run_that_changed_while_its_process_was_signalled_is_not_ended() {
    for change in [
        "started_at = to_timestamp(99)",
        "child_session_id = NULL",
        "termination_requested_at = to_timestamp(99)",
    ] {
        let (fixture, run) = without_terminal("running", "");
        let terminal = FakeTerminal::live();
        let processes = FakeProcesses {
            meanwhile: update_run(change),
            ..FakeProcesses::new(&fixture, &[(PID, Fake::reads_as(OWN))])
        };
        let (outcome, deliveries) = processes.call(&terminal, CANCEL).stopped(&fixture, &run);
        assert!(
            matches!(outcome, Err(StopFailure::CaptureConflict)),
            "{change}: {outcome:?}"
        );
        assert_eq!(processes.sent().len(), 1);
        let row = stored_run(&fixture, RUN);
        assert_eq!(row["status"], "running", "{change}");
        assert_eq!(row["pending_terminal_action"], Value::Null, "{change}");
        assert_eq!(deliveries, []);
        fixture.teardown();
    }
}

#[test]
fn a_run_that_ended_while_its_process_was_signalled_keeps_its_ending() {
    let (fixture, run) = without_terminal("running", "");
    let terminal = FakeTerminal::live();
    let processes = FakeProcesses {
        meanwhile: update_run("status = 'success', completed_at = to_timestamp(43)"),
        ..FakeProcesses::new(&fixture, &[(PID, Fake::reads_as(OWN))])
    };
    let (outcome, deliveries) = processes.call(&terminal, CANCEL).on(&fixture, &run);
    let expected = EndedRun {
        status: RunStatus::Success,
        ended_here: false,
        effect: StopEffect::Killed,
    };
    assert_ended(&outcome, expected);
    assert_eq!(stored_run(&fixture, RUN)["status"], "success");
    assert_eq!(deliveries, existing("success", None));
    fixture.teardown();
}

#[test]
fn process_answers_are_in_the_tools_words() {
    let found = |found_via, name: &str| {
        assert_eq!(
            signalled(PID, KillSignal::Hup, found_via).answer(),
            json!({"success": true, "message": "Sent SIGHUP to PID 4242", "pid": PID,
                   "signal": "HUP", "found_via": name})
        );
    };
    found(FoundVia::Run, "db");
    found(FoundVia::TerminalContext, "terminal_context");
    found(FoundVia::Search, "pgrep");
    found(FoundVia::SearchOfSeveral, "pgrep_disambiguated");
    assert_eq!(
        ProcessStop::AlreadyDead { pid: PID }.answer(),
        json!({"success": true, "message": "Process 4242 already dead", "already_dead": true})
    );
    assert_eq!(
        ProcessStop::DiedDuringSignal.answer(),
        json!({"success": true, "message": "Process died during signal", "already_dead": true})
    );
    assert_eq!(
        ProcessStop::NoTarget.answer(),
        json!({"success": false, "error": "No target PID found", "error_code": "no_target_pid"})
    );

    let found_via = FoundVia::Run;
    let mismatch = |after_term| Refusal::ProcessMismatch {
        pid: PID,
        found_via,
        after_term,
    };
    let alive = Refusal::ProcessAlive {
        pid: PID,
        found_via,
    };
    for (refusal, error) in [
        (mismatch(false), "PID 4242 does not match agent identity"),
        (mismatch(true), "PID 4242 no longer matches agent identity"),
        (alive, "PID 4242 still alive after SIGKILL"),
    ] {
        assert_eq!(
            refusal.answer(RUN),
            json!({"success": false, "error": error, "pid": PID, "found_via": "db"})
        );
    }
    assert_eq!(
        Refusal::ProcessDenied { pid: PID }.answer(RUN),
        json!({"success": false, "error": "No permission to signal PID 4242"})
    );
}
