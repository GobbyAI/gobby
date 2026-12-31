//! Cancelling a run for the HTTP route: what it answers, and that only a stop it can prove ends
//! the run. The answers are those of `kill_agent` in `src/gobby/agents/kill.py` and of
//! `src/gobby/hub/remote_cancel.py`.

use gobby_agents::node_cancel::{CallerUser, NodeAnswer, NodeSignal};
use gobby_agents::termination_execution::{HttpCancel, cancel_over_http};

use super::super::stops::{FakeNode, HUB, OUTSIDER, OWNER, command};
use super::*;

/// One request of `user` to the daemon on `machine_id`.
struct Request<'a> {
    machine_id: Uuid,
    user: Uuid,
    node: &'a FakeNode,
    processes: Processes<'a>,
}

impl Request<'_> {
    fn cancel(&self, fixture: &Fixture, run: &AgentRunRow) -> (HttpCancel, Vec<Delivery>) {
        let pool = fixture.armed_pool("gobby-gdaemon-http-cancel");
        let recorder = Recorder::new(fixture, run.id, false);
        let sessions = ignore_transitions();
        let terminal = FakeTerminal::live();
        let execution = Execution {
            pool: &pool,
            definitions: &Definitions::Plain,
            terminal: &terminal,
            delivery: &recorder,
            sessions: &sessions,
            machine_id: self.machine_id,
            held_terminals: &[],
        };
        let reach = Reach {
            nodes: self.node,
            user: CallerUser::Bound(Some(self.user)),
        };
        let answer = runtime()
            .block_on(cancel_over_http(execution, reach, self.processes, run))
            .expect("the cancel settles");
        assert_eq!(terminal.calls(), [], "the terminal host is not asked");
        (answer, recorder.finish())
    }
}

fn using(processes: &FakeProcesses) -> Processes<'_> {
    Processes {
        table: processes,
        grace: Duration::from_millis(50),
    }
}

fn confirmed(result: Value) -> HttpCancel {
    HttpCancel {
        confirmed: true,
        result,
    }
}

fn assert_cancelled(fixture: &Fixture, deliveries: &[Delivery]) {
    let row = stored_run(fixture, RUN);
    assert_eq!(row["status"], "cancelled");
    assert_eq!(row["terminal_reason"], "user_cancelled");
    assert_eq!(deliveries, existing("cancelled", None));
}

#[test]
fn a_proven_process_is_stopped_and_its_terminal_stays_open() {
    let (fixture, run) = seeded("running", "live");
    let before = fixture.stored(TERMINAL_ROW, terminal_for(RUN));
    let node = FakeNode::new(&fixture, NodeAnswer::Stopped);
    let processes = FakeProcesses::new(&fixture, &[(PID, Fake::reads_as(OWN))]);
    let request = Request {
        machine_id: MACHINE,
        user: OWNER,
        node: &node,
        processes: using(&processes),
    };
    let (answer, deliveries) = request.cancel(&fixture, &run);
    let result = json!({"success": true, "message": "Sent SIGTERM to PID 4242", "pid": PID,
                        "signal": "TERM", "found_via": "db"});
    assert_eq!(answer, confirmed(result));
    assert_eq!(processes.sent(), [(PID, KillSignal::Term)]);
    assert_eq!(node.sent(), []);
    assert_eq!(fixture.stored(TERMINAL_ROW, terminal_for(RUN)), before);
    assert_cancelled(&fixture, &deliveries);
    fixture.teardown();
}

#[test]
fn a_run_without_a_process_is_cancelled_although_nothing_was_signalled() {
    let (fixture, run) = without_terminal("running", &update_run("pid = NULL"));
    let node = FakeNode::new(&fixture, NodeAnswer::Stopped);
    let processes = FakeProcesses::new(&fixture, &[]);
    let request = Request {
        machine_id: MACHINE,
        user: OWNER,
        node: &node,
        processes: using(&processes),
    };
    let (answer, deliveries) = request.cancel(&fixture, &run);
    let result =
        json!({"success": false, "error": "No target PID found", "error_code": "no_target_pid"});
    assert_eq!(answer, confirmed(result));
    assert_eq!(processes.sent(), []);
    assert_cancelled(&fixture, &deliveries);
    fixture.teardown();
}

#[test]
fn a_run_its_node_stopped_is_cancelled_and_its_terminal_stays_open() {
    // A node that no longer has the run counts as having stopped it.
    for answer in [NodeAnswer::Stopped, NodeAnswer::Failed("not_found".into())] {
        let (fixture, run) = seeded("running", "live");
        let before = fixture.stored(TERMINAL_ROW, terminal_for(RUN));
        let node = FakeNode::new(&fixture, answer);
        let request = Request {
            machine_id: HUB,
            user: OWNER,
            node: &node,
            processes: NO_PROCESSES,
        };
        let (answer, deliveries) = request.cancel(&fixture, &run);
        let message = format!("Stopped run {RUN} on machine {MACHINE}");
        let result = json!({"success": true, "method": "node_command", "message": message});
        assert_eq!(answer, confirmed(result));
        assert_eq!(node.sent(), [command(NodeSignal::Term, false)]);
        assert_eq!(fixture.stored(TERMINAL_ROW, terminal_for(RUN)), before);
        assert_cancelled(&fixture, &deliveries);
        fixture.teardown();
    }
}

#[test]
fn a_stop_that_is_not_proven_leaves_the_run_open() {
    let (fixture, run) = seeded("running", "live");
    let before = stored_run(&fixture, RUN);
    let foreign = Fake::reads_as(ProcessIdentity::Mismatched);
    let processes = FakeProcesses::new(&fixture, &[(PID, foreign)]);
    let mismatch = Refusal::ProcessMismatch {
        pid: PID,
        found_via: FoundVia::Run,
        after_term: false,
    };
    let failed = |code: &str| NodeAnswer::Failed(code.into());
    for (machine_id, user, answer, refusal) in [
        (MACHINE, OWNER, NodeAnswer::Stopped, mismatch),
        (
            MACHINE,
            OUTSIDER,
            NodeAnswer::Stopped,
            Refusal::MachineNotOwned,
        ),
        (HUB, OUTSIDER, NodeAnswer::Stopped, Refusal::MachineNotOwned),
        (
            HUB,
            OWNER,
            failed("node_offline"),
            Refusal::NodeFailed {
                code: "node_offline".into(),
            },
        ),
    ] {
        let node = FakeNode::new(&fixture, answer);
        let request = Request {
            machine_id,
            user,
            node: &node,
            processes: using(&processes),
        };
        let (answer, deliveries) = request.cancel(&fixture, &run);
        let expected = HttpCancel {
            confirmed: false,
            result: refusal.answer(RUN),
        };
        assert_eq!(answer, expected);
        assert_eq!(stored_run(&fixture, RUN), before);
        assert_eq!(deliveries, []);
    }
    assert_eq!(processes.sent(), []);
    fixture.teardown();
}

#[test]
fn a_run_that_ended_meanwhile_answers_that_and_keeps_its_ending() {
    // A run of this machine is asked about its process even then, as Python does.
    for (machine_id, message) in [
        (MACHINE, format!("Process {PID} already dead")),
        (HUB, format!("Agent run {RUN} already ended")),
    ] {
        let (fixture, run) = seeded("success", "exited");
        let before = stored_run(&fixture, RUN);
        let node = FakeNode::new(&fixture, NodeAnswer::Stopped);
        let processes = FakeProcesses::new(&fixture, &[]);
        let request = Request {
            machine_id,
            user: OWNER,
            node: &node,
            processes: using(&processes),
        };
        let (answer, deliveries) = request.cancel(&fixture, &run);
        let result = json!({"success": true, "message": message, "already_dead": true});
        assert_eq!(answer, confirmed(result));
        assert_eq!(processes.sent(), []);
        assert_eq!(node.sent(), []);
        assert_eq!(stored_run(&fixture, RUN), before);
        assert_eq!(deliveries, existing("success", None));
        fixture.teardown();
    }
}
