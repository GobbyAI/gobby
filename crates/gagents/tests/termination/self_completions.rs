//! An agent ending its own run as a success, as `_complete_self_terminated_run` in
//! `src/gobby/mcp_proxy/tools/agents_termination.py` does: through the kill tool, without a
//! managed terminal, and on another machine.

use gobby_agents::node_cancel::{CallerUser, NodeAnswer, NodeCancel, NodeSignal, NodeStop};
use gobby_agents::self_end::{
    Caller, EndFacts, OwnStops, SelfEnd, SelfEndJobs, end_agent_run, kill_own_run,
};
use gobby_agents::termination::{RunAttempt, settle_ended_session_attempt_in};

use super::super::stops::{FakeNode, HUB, OUTSIDER, OWNER, command};
use super::*;
use crate::self_end::{handoff, handoff_rows, own_session};

#[path = "self_results.rs"]
mod self_results;

/// The tool that ends the run.
enum Tool<'a> {
    Kill {
        run: &'a AgentRunRow,
        caller: Option<Uuid>,
        debug: bool,
    },
    EndRun(Caller),
}

/// A daemon that takes the call.
struct Daemon<'a, N> {
    machine_id: Uuid,
    user: CallerUser,
    node: &'a Arc<N>,
    processes: &'a Arc<FakeProcesses>,
}

/// The pool of a call that ends its own run.
const CALL: &str = "gobby-gdaemon-self-completion";

/// A node that stops the run and reports its dead terminal before it replies.
struct ReportingNode {
    pool: Pool,
    attempt: RunAttempt,
    settled: Mutex<Vec<EndedRunOutcome>>,
}

impl NodeCancel for ReportingNode {
    fn cancel(&self, stop: NodeStop) -> BoxFut<'_, NodeAnswer> {
        Box::pin(async move {
            let died = EndedSessionRun {
                action: EndedRunAction::Fail {
                    reason: "terminal session died unexpectedly",
                },
                ..complete_request(stop.run_id)
            };
            let settled = self
                .pool
                .fenced_transaction(None, async |tx| {
                    settle_ended_session_attempt_in(tx, ignore_transitions(), &died, self.attempt)
                        .await
                })
                .await
                .expect("the node's report");
            self.settled.lock().expect("node recorder").push(settled);
            NodeAnswer::Stopped
        })
    }
}

fn exit_facts() -> EndFacts<'static> {
    let (exit, _) = clean_exit(RUN);
    EndFacts {
        exit,
        close_details: None,
        counters: [7, 3],
        sandbox_violations: None,
    }
}

fn success_kill(run: &AgentRunRow) -> AdmittedKill {
    AdmittedKill {
        run: run.clone(),
        signal: KillSignal::Term,
        status: KillStatus::Success,
    }
}

fn recorder(fixture: &Fixture) -> Arc<Tail> {
    Arc::new(Tail {
        observer: fixture.pool("gobby-gdaemon-self-completion-observer"),
        run_id: RUN,
        steps: Mutex::new(Vec::new()),
        release_fails: false,
        admission_closed: false,
    })
}

impl<N: NodeCancel + 'static> Daemon<'_, N> {
    fn execution(
        &self,
        fixture: &Fixture,
        terminal: &Arc<FakeTerminal>,
        tail: &Arc<Tail>,
        grace: Duration,
    ) -> SelfEnd {
        SelfEnd {
            pool: Arc::new(fixture.armed_pool(CALL)),
            terminal: terminal.clone(),
            delivery: tail.clone(),
            claims: tail.clone(),
            sessions: ignore_transitions(),
            machine_id: self.machine_id,
            held_terminals: Vec::new(),
            stops: OwnStops {
                nodes: self.node.clone(),
                user: self.user,
                processes: self.processes.clone(),
                grace,
            },
        }
    }

    /// What the tool answers and what the waiters see. The local host is asked only when the
    /// run is on this machine.
    fn takes(&self, fixture: &Fixture, tool: &Tool<'_>) -> (Value, Vec<TailStep>) {
        let terminal = Arc::new(FakeTerminal::live());
        let facts = exit_facts();
        let jobs = SelfEndJobs::default();
        let taken = runtime().block_on(async {
            let tail = recorder(fixture);
            let execution = self.execution(fixture, &terminal, &tail, Duration::from_millis(50));
            let answer = match tool {
                Tool::Kill { run, caller, debug } => {
                    let kill = success_kill(run);
                    kill_own_run(&jobs, execution, *caller, kill, *debug, &facts).await
                }
                Tool::EndRun(caller) => {
                    end_agent_run(&jobs, execution, *caller, &handoff(), &facts).await
                }
            };
            let steps = std::mem::take(&mut *tail.steps.lock().expect("tail recorder"));
            (answer, steps)
        });
        if self.machine_id != MACHINE {
            assert_eq!(terminal.calls(), [], "the host of another machine is asked");
        }
        taken
    }

    /// Takes an own kill whose caller goes away once `left` is ready, runs `then`, lets the
    /// work finish and returns what the waiters saw.
    fn abandons(
        &self,
        fixture: &Fixture,
        run: &AgentRunRow,
        left: impl Future<Output = ()>,
        then: impl FnOnce(),
    ) -> Vec<TailStep> {
        let terminal = Arc::new(FakeTerminal::live());
        let facts = exit_facts();
        let jobs = SelfEndJobs::default();
        let runtime = runtime();
        let tail = runtime.block_on(async {
            let tail = recorder(fixture);
            // Long enough for the caller to leave before a second signal.
            let execution = self.execution(fixture, &terminal, &tail, Duration::from_millis(500));
            let caller = Some(session_for(RUN));
            tokio::select! {
                () = left => {},
                answer = kill_own_run(&jobs, execution, caller, success_kill(run), false, &facts) => {
                    panic!("answered before the caller left: {answer}")
                },
            }
            tail
        });
        then();
        runtime.block_on(async {
            jobs.drain_until(tokio::time::Instant::now() + Duration::from_secs(5))
                .await;
        });
        std::mem::take(&mut *tail.steps.lock().expect("tail recorder"))
    }
}

#[test]
fn an_own_kill_whose_caller_leaves_during_the_process_stop_ends_the_run_once() {
    let (fixture, run) = own_run("running", false);
    let node = Arc::new(FakeNode::new(&fixture, NodeAnswer::Stopped));
    let outlives_term = Fake::ending_on(&[KillSignal::Kill]);
    let processes = Arc::new(FakeProcesses::new(&fixture, &[(PID, outlives_term)]));
    let daemon = Daemon {
        machine_id: MACHINE,
        user: CallerUser::Unbound,
        node: &node,
        processes: &processes,
    };
    let signalled = async {
        while processes.sent().is_empty() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    let steps = daemon.abandons(&fixture, &run, signalled, || {
        assert_eq!(processes.sent(), [(PID, KillSignal::Term)]);
    });
    assert_eq!(
        processes.sent(),
        [(PID, KillSignal::Term), (PID, KillSignal::Kill)]
    );
    assert_completed(&fixture, &steps);
    fixture.teardown();
}

#[test]
fn an_own_kill_whose_caller_leaves_before_the_run_is_locked_does_nothing() {
    let (fixture, run) = own_run("running", false);
    let before = stored_run(&fixture, RUN);
    let node = Arc::new(FakeNode::new(&fixture, NodeAnswer::Stopped));
    let processes = Arc::new(FakeProcesses::new(&fixture, &[(PID, Fake::reads_as(OWN))]));
    let daemon = Daemon {
        machine_id: MACHINE,
        user: CallerUser::Unbound,
        node: &node,
        processes: &processes,
    };
    let url = fixture.database.url().to_owned();
    let mut holder = connect_readwrite_without_grant(&url).expect("holder connection");
    let mut lock = holder.transaction().expect("holder transaction");
    lock.execute("SELECT 1 FROM agent_runs WHERE id = $1 FOR UPDATE", &[&RUN])
        .expect("hold the run row");
    let waiting = async {
        let waited = tokio::task::spawn_blocking(move || waits_on_a_lock(&url, CALL));
        assert!(waited.await.expect("observer"), "the kill never waited");
    };
    let steps = daemon.abandons(&fixture, &run, waiting, || {
        lock.rollback().expect("release the run row");
    });
    assert_eq!(steps, []);
    assert_eq!(processes.sent(), []);
    assert_eq!(stored_run(&fixture, RUN), before);
    fixture.teardown();
}

/// A run with a task, and a live terminal if `managed`.
fn own_run(status: &str, managed: bool) -> (Fixture, AgentRunRow) {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, status, None);
    if managed {
        fixture.seed_terminal(RUN, "live");
    }
    fixture.seed_task(RUN, TASK);
    let run = admitted(&fixture, RUN);
    (fixture, run)
}

fn own_kill(run: &AgentRunRow, debug: bool) -> Tool<'_> {
    Tool::Kill {
        run,
        caller: Some(session_for(RUN)),
        debug,
    }
}

/// `answer` with what the tool adds to it about a run that ended as a success.
fn succeeded(mut answer: Value) -> Value {
    answer["success"] = json!(true);
    answer["run_id"] = json!(RUN);
    answer["status"] = json!("success");
    answer
}

fn terminal_row(fixture: &Fixture) -> Value {
    fixture.stored(TERMINAL_ROW, terminal_for(RUN))
}

/// The run is a success, its claim was released and its waiters heard of it once.
#[track_caller]
fn assert_completed(fixture: &Fixture, steps: &[TailStep]) {
    let run = stored_run(fixture, RUN);
    assert_eq!(run["status"], "success");
    assert_eq!(run["tool_calls_count"], 7);
    assert_eq!(run["turns_used"], 3);
    let (_, result) = clean_exit(RUN);
    let delivered = handed_off(result, clean_message(RUN), "success");
    assert_eq!(steps, [released(RUN, TASK), delivered]);
}

#[test]
fn an_own_kill_ends_the_run_as_a_success_without_a_handoff() {
    let (fixture, run) = own_run("running", true);
    let node = Arc::new(FakeNode::new(&fixture, NodeAnswer::Stopped));
    let processes = Arc::new(FakeProcesses::new(&fixture, &[]));
    let daemon = Daemon {
        machine_id: MACHINE,
        user: CallerUser::Unbound,
        node: &node,
        processes: &processes,
    };
    let (answer, steps) = daemon.takes(&fixture, &own_kill(&run, false));
    assert_eq!(answer, succeeded(json!({"terminal_killed": true})));
    assert_completed(&fixture, &steps);
    assert_eq!(terminal_row(&fixture)["state"], "exited");
    assert_eq!(handoff_rows(&fixture), [0, 0]);
    assert_eq!(node.sent(), []);
    fixture.teardown();
}

#[test]
fn an_own_debug_kill_signals_the_process_and_leaves_the_terminal() {
    let (fixture, run) = own_run("running", true);
    let before = terminal_row(&fixture);
    let node = Arc::new(FakeNode::new(&fixture, NodeAnswer::Stopped));
    let processes = Arc::new(FakeProcesses::new(&fixture, &[(PID, Fake::reads_as(OWN))]));
    let daemon = Daemon {
        machine_id: MACHINE,
        user: CallerUser::Unbound,
        node: &node,
        processes: &processes,
    };
    let (answer, steps) = daemon.takes(&fixture, &own_kill(&run, true));
    let stopped = signalled(PID, KillSignal::Term, FoundVia::Run);
    assert_eq!(answer, succeeded(stopped.answer()));
    assert_eq!(processes.sent(), [(PID, KillSignal::Term)]);
    assert_completed(&fixture, &steps);
    assert_eq!(terminal_row(&fixture), before);
    fixture.teardown();
}

#[test]
fn an_own_run_without_a_terminal_succeeds_when_its_process_is_gone() {
    for (change, stopped) in [
        ("pid = 4242", ProcessStop::AlreadyDead { pid: PID }),
        // Not a cleanup error: the tool answers it as it is, next to the success.
        ("pid = NULL", ProcessStop::NoTarget),
    ] {
        let (fixture, _) = own_run("running", false);
        fixture.change_binding(&update_run(change));
        let run = admitted(&fixture, RUN);
        let node = Arc::new(FakeNode::new(&fixture, NodeAnswer::Stopped));
        let processes = Arc::new(FakeProcesses::new(&fixture, &[]));
        let daemon = Daemon {
            machine_id: MACHINE,
            user: CallerUser::Unbound,
            node: &node,
            processes: &processes,
        };
        let (answer, steps) = daemon.takes(&fixture, &own_kill(&run, false));
        assert_eq!(answer, succeeded(stopped.answer()), "{change}");
        assert_completed(&fixture, &steps);
        fixture.teardown();
    }
}

#[test]
fn a_process_that_is_not_the_runs_is_reported_and_never_signalled() {
    let (fixture, run) = own_run("running", false);
    let node = Arc::new(FakeNode::new(&fixture, NodeAnswer::Stopped));
    let other = Fake::reads_as(ProcessIdentity::Mismatched);
    let processes = Arc::new(FakeProcesses::new(&fixture, &[(PID, other)]));
    let daemon = Daemon {
        machine_id: MACHINE,
        user: CallerUser::Unbound,
        node: &node,
        processes: &processes,
    };
    let (answer, steps) = daemon.takes(&fixture, &own_kill(&run, false));
    let error = json!({"terminal_cleanup_error": "PID 4242 does not match agent identity"});
    assert_eq!(answer, succeeded(error));
    assert_eq!(processes.sent(), []);
    assert_completed(&fixture, &steps);
    fixture.teardown();
}

/// Python hands the stored ending off again (`src/gobby/agents/run_completion.py:378-417`).
#[test]
fn an_own_run_that_already_ended_keeps_its_ending() {
    let (fixture, run) = own_run("error", false);
    let before = stored_run(&fixture, RUN);
    let node = Arc::new(FakeNode::new(&fixture, NodeAnswer::Stopped));
    let processes = Arc::new(FakeProcesses::new(&fixture, &[]));
    let daemon = Daemon {
        machine_id: MACHINE,
        user: CallerUser::Unbound,
        node: &node,
        processes: &processes,
    };
    let stored = ComposedResult {
        status: "error".to_owned(),
        error: Some("prior synthetic error".to_owned()),
        ..clean_exit(RUN).1
    };
    let handed = [handed_off(stored, clean_message(RUN), "error")];
    let mut expected = succeeded(ProcessStop::AlreadyDead { pid: PID }.answer());
    expected["noop"] = json!(true);
    expected["status"] = json!("error");
    expected["error"] = json!("prior synthetic error");
    let (answer, steps) = daemon.takes(&fixture, &own_kill(&run, false));
    assert_eq!(answer, expected);
    assert_eq!(steps, handed);
    let (answer, steps) = daemon.takes(&fixture, &Tool::EndRun(own_session()));
    assert_eq!(
        answer,
        json!({
            "success": false,
            "run_id": RUN,
            "status": "error",
            "error": "Self-termination did not complete with success status",
        })
    );
    assert_eq!(steps, handed);
    assert_eq!(stored_run(&fixture, RUN), before);
    fixture.teardown();
}

#[test]
fn an_own_run_on_another_machine_ends_once_its_node_stopped_it() {
    let term = command(NodeSignal::Term, true);
    let kill = command(NodeSignal::Kill, true);
    let gone = NodeAnswer::Failed("not_found".to_owned());
    // Python asks for no owner when the calling session ends its own managed terminal.
    // `a_caller_whose_binding_names_no_user_owns_no_machine` has the same caller refused
    // for another run.
    for (first, later, sent, user) in [
        (NodeAnswer::Stopped, None, vec![term], Some(OWNER)),
        (gone, None, vec![term], Some(OUTSIDER)),
        (
            NodeAnswer::StillRunning,
            Some(NodeAnswer::Stopped),
            vec![term, kill],
            None,
        ),
    ] {
        let (fixture, run) = own_run("running", true);
        let mut node = FakeNode::new(&fixture, first);
        if let Some(later) = later {
            node = node.then(later);
        }
        let node = Arc::new(node);
        let processes = Arc::new(FakeProcesses::new(&fixture, &[]));
        let daemon = Daemon {
            machine_id: HUB,
            user: CallerUser::Bound(user),
            node: &node,
            processes: &processes,
        };
        let (answer, steps) = daemon.takes(&fixture, &own_kill(&run, false));
        assert_eq!(answer, succeeded(json!({"terminal_killed": true})));
        assert_eq!(node.sent(), sent, "{user:?}");
        assert_completed(&fixture, &steps);
        assert_eq!(terminal_row(&fixture)["state"], "exited");
        fixture.teardown();
    }
}

#[test]
fn a_nodes_report_during_an_own_remote_stop_leaves_the_success() {
    let (fixture, run) = own_run("running", true);
    let node = Arc::new(ReportingNode {
        pool: fixture.armed_pool("gobby-gdaemon-self-completion-node"),
        attempt: RunAttempt {
            terminal_id: Some(terminal_for(RUN)),
            started_at: run.started_at,
        },
        settled: Mutex::new(Vec::new()),
    });
    let processes = Arc::new(FakeProcesses::new(&fixture, &[]));
    let daemon = Daemon {
        machine_id: HUB,
        user: CallerUser::Bound(Some(OWNER)),
        node: &node,
        processes: &processes,
    };
    let (answer, steps) = daemon.takes(&fixture, &own_kill(&run, false));
    assert_eq!(answer, succeeded(json!({"terminal_killed": true})));
    let settled = node.settled.lock().expect("node recorder");
    assert_eq!(*settled, [EndedRunOutcome::OwnedByTerminator]);
    assert_completed(&fixture, &steps);
    assert_eq!(terminal_row(&fixture)["state"], "exited");
    fixture.teardown();
}

/// The run is as `before`, except that it now asks to be completed, for the attempt `terminal`
/// was on.
#[track_caller]
fn assert_only_asked(fixture: &Fixture, [before, terminal]: &[Value; 2]) {
    let mut run = stored_run(fixture, RUN);
    assert_eq!(run["pending_terminal_action"], "complete");
    assert!(run["termination_requested_at"].is_string(), "{run}");
    let metadata = &run["resume_metadata_json"];
    let named = &metadata["terminal_intent_attempt"];
    assert_eq!(metadata, &json!({"terminal_intent_attempt": named}));
    assert_eq!(named["terminal_id"], terminal["id"]);
    assert_eq!(named["attempt_generation"], terminal["attempt_generation"]);
    for column in [
        "pending_terminal_action",
        "termination_requested_at",
        "resume_metadata_json",
        "updated_at",
    ] {
        run[column] = before[column].clone();
    }
    assert_eq!(&run, before);
}

#[test]
fn an_own_run_its_node_does_not_stop_stays_active_and_can_ask_again() {
    let term = command(NodeSignal::Term, true);
    let kill = command(NodeSignal::Kill, true);
    for (answered, sent) in [
        (NodeAnswer::StillRunning, vec![term, kill]),
        (NodeAnswer::Unreadable, vec![term]),
        (NodeAnswer::Failed("node_offline".to_owned()), vec![term]),
    ] {
        let (fixture, run) = own_run("running", true);
        let before = [stored_run(&fixture, RUN), terminal_row(&fixture)];
        let node = Arc::new(FakeNode::new(&fixture, answered));
        let processes = Arc::new(FakeProcesses::new(&fixture, &[]));
        let daemon = Daemon {
            machine_id: HUB,
            user: CallerUser::Bound(Some(OWNER)),
            node: &node,
            processes: &processes,
        };
        let (answer, steps) = daemon.takes(&fixture, &own_kill(&run, false));
        assert_eq!(
            answer,
            json!({
                "success": false,
                "run_id": RUN,
                "error": "kill callback left terminal alive",
                "error_code": "kill_failed",
            })
        );
        assert_eq!(node.sent(), sent);
        assert_only_asked(&fixture, &before);
        assert_eq!(terminal_row(&fixture), before[1]);
        assert_eq!(steps, []);
        let node = Arc::new(FakeNode::new(&fixture, NodeAnswer::Stopped));
        let again = Daemon {
            node: &node,
            ..daemon
        };
        let (answer, steps) = again.takes(&fixture, &own_kill(&run, false));
        assert_eq!(answer, succeeded(json!({"terminal_killed": true})));
        assert_completed(&fixture, &steps);
        fixture.teardown();
    }
}

#[test]
fn a_replaced_remote_terminal_gets_no_second_signal() {
    let (fixture, run) = own_run("running", true);
    let before = [stored_run(&fixture, RUN), terminal_row(&fixture)];
    let respawn = "UPDATE terminals SET attempt_generation = attempt_generation + 1";
    let node = FakeNode::new(&fixture, NodeAnswer::StillRunning)
        .then(NodeAnswer::Stopped)
        .meanwhile(respawn.to_owned());
    let node = Arc::new(node);
    let processes = Arc::new(FakeProcesses::new(&fixture, &[]));
    let daemon = Daemon {
        machine_id: HUB,
        user: CallerUser::Bound(Some(OWNER)),
        node: &node,
        processes: &processes,
    };
    let (answer, steps) = daemon.takes(&fixture, &own_kill(&run, false));
    assert_eq!(answer["error_code"], "capture_conflict", "{answer}");
    assert_eq!(node.sent(), [command(NodeSignal::Term, true)]);
    assert_only_asked(&fixture, &before);
    assert_eq!(terminal_row(&fixture)["state"], "live");
    assert_eq!(steps, []);
    fixture.teardown();
}

#[test]
fn only_the_runs_own_session_ends_it_as_a_success() {
    let (fixture, run) = own_run("running", true);
    let before = stored_run(&fixture, RUN);
    let node = Arc::new(FakeNode::new(&fixture, NodeAnswer::Stopped));
    let processes = Arc::new(FakeProcesses::new(&fixture, &[]));
    let daemon = |machine_id| Daemon {
        machine_id,
        user: CallerUser::Bound(None),
        node: &node,
        processes: &processes,
    };
    for machine_id in [MACHINE, HUB] {
        for caller in [None, Some(PARENT)] {
            let tool = Tool::Kill {
                run: &run,
                caller,
                debug: false,
            };
            let (answer, steps) = daemon(machine_id).takes(&fixture, &tool);
            assert_eq!(answer, Refusal::SuccessOfAnother.answer(RUN), "{caller:?}");
            assert_eq!(steps, []);
        }
    }
    // A trusted run id does not help a session of another run.
    let contradicted = Tool::EndRun(Caller {
        run_id: Some(RUN),
        session_id: Some(PARENT),
    });
    let (answer, steps) = daemon(HUB).takes(&fixture, &contradicted);
    let error = "Trusted agent run does not match the active session context";
    assert_eq!(answer, json!({"success": false, "error": error}));
    assert_eq!(steps, []);
    assert_eq!(handoff_rows(&fixture), [0, 0]);
    assert_eq!(stored_run(&fixture, RUN), before);

    // The session is compared with the locked row, not with the admitted one.
    fixture.change_binding(&update_run(&format!("child_session_id = '{PARENT}'")));
    let before = stored_run(&fixture, RUN);
    let (answer, steps) = daemon(HUB).takes(&fixture, &own_kill(&run, false));
    assert_eq!(answer["error_code"], "capture_conflict", "{answer}");
    assert_eq!(steps, []);
    assert_eq!(stored_run(&fixture, RUN), before);
    assert_eq!(terminal_row(&fixture)["state"], "live");
    assert_eq!(node.sent(), []);
    fixture.teardown();

    // The run id the server trusts is enough when no session contradicts it.
    let (fixture, _) = own_run("running", true);
    let node = Arc::new(FakeNode::new(&fixture, NodeAnswer::Stopped));
    let processes = Arc::new(FakeProcesses::new(&fixture, &[]));
    let daemon = Daemon {
        machine_id: HUB,
        user: CallerUser::Bound(None),
        node: &node,
        processes: &processes,
    };
    let trusted = Tool::EndRun(Caller {
        run_id: Some(RUN),
        session_id: None,
    });
    let (answer, steps) = daemon.takes(&fixture, &trusted);
    let handoff_id = answer["handoff_id"].clone();
    assert!(handoff_id.is_string(), "{answer}");
    assert_eq!(answer, succeeded(json!({"handoff_id": handoff_id})));
    assert_eq!(node.sent(), [command(NodeSignal::Term, true)]);
    assert_eq!(handoff_rows(&fixture), [1, 1]);
    assert_completed(&fixture, &steps);
    fixture.teardown();
}

#[test]
fn a_refused_remote_debug_stop_is_reported_and_the_run_still_succeeds() {
    let not_stopped = format!("Node machine {MACHINE} did not stop run {RUN}");
    for (managed, user, error, sent) in [
        (
            true,
            CallerUser::Bound(Some(OWNER)),
            not_stopped.as_str(),
            vec![command(NodeSignal::Term, false)],
        ),
        (true, CallerUser::Bound(None), "machine_not_owned", vec![]),
        (
            false,
            CallerUser::Bound(Some(OWNER)),
            "agent run has no terminal",
            vec![],
        ),
    ] {
        let (fixture, run) = own_run("running", managed);
        let node = Arc::new(FakeNode::new(&fixture, NodeAnswer::StillRunning));
        let processes = Arc::new(FakeProcesses::new(&fixture, &[]));
        let daemon = Daemon {
            machine_id: HUB,
            user,
            node: &node,
            processes: &processes,
        };
        let (answer, steps) = daemon.takes(&fixture, &own_kill(&run, managed));
        assert_eq!(answer, succeeded(json!({"terminal_cleanup_error": error})));
        assert_eq!(node.sent(), sent, "{error}");
        assert_completed(&fixture, &steps);
        if managed {
            assert_eq!(terminal_row(&fixture)["state"], "live");
        }
        fixture.teardown();
    }
}

#[test]
fn a_handoff_is_staged_without_a_terminal_and_on_another_machine() {
    for (machine_id, managed, stops) in [
        (MACHINE, false, true),
        (HUB, true, true),
        // As in Python, the handoff is stored before the stop, so a failed stop keeps it.
        (HUB, true, false),
    ] {
        let (fixture, _) = own_run("running", managed);
        let answer = if stops {
            NodeAnswer::Stopped
        } else {
            NodeAnswer::Unreadable
        };
        let node = Arc::new(FakeNode::new(&fixture, answer));
        let processes = Arc::new(FakeProcesses::new(&fixture, &[]));
        let daemon = Daemon {
            machine_id,
            user: CallerUser::Unbound,
            node: &node,
            processes: &processes,
        };
        let (answer, steps) = daemon.takes(&fixture, &Tool::EndRun(own_session()));
        assert_eq!(handoff_rows(&fixture), [1, 1], "{answer}");
        if stops {
            assert!(answer["handoff_id"].is_string(), "{answer}");
            let handoff_id = answer["handoff_id"].clone();
            assert_eq!(answer, succeeded(json!({"handoff_id": handoff_id})));
            assert_completed(&fixture, &steps);
        } else {
            assert_eq!(answer["error_code"], "kill_failed", "{answer}");
            assert_eq!(stored_run(&fixture, RUN)["status"], "running");
            assert_eq!(steps, []);
        }
        fixture.teardown();
    }
}
