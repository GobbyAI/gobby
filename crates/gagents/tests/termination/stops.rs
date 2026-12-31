//! Stopping a run on another machine through its node, as `src/gobby/hub/remote_cancel.py`
//! and the recorded cases in `remote_cancel.json` and `remote_cancel_edges.json`.

use gobby_agents::node_cancel::{CallerUser, NodeAnswer, NodeCancel, NodeSignal, NodeStop};

use super::*;

/// The hub's own machine. The seeded run is on [`MACHINE`].
pub(super) const HUB: Uuid = Uuid::from_u128(7);
/// The user who owns [`MACHINE`].
pub(super) const OWNER: Uuid = Uuid::from_u128(0x5000_0000_0000_0000_0000_0000_0000_0001);
pub(super) const OUTSIDER: Uuid = Uuid::from_u128(0x5000_0000_0000_0000_0000_0000_0000_0002);
/// Fails while another transaction holds the run or its terminal.
pub(super) const LOCK_PROBE: &str = "SELECT 1 FROM agent_runs LEFT JOIN terminals
    ON terminals.id = agent_runs.terminal_id FOR UPDATE OF agent_runs NOWAIT;
    SELECT 1 FROM terminals FOR UPDATE NOWAIT;";

/// A node that records what it is sent.
pub(super) struct FakeNode {
    url: String,
    answer: NodeAnswer,
    /// What it answers every command after the first, when that differs.
    then: Option<NodeAnswer>,
    /// What another connection does while the node works.
    meanwhile: String,
    sent: Mutex<Vec<NodeStop>>,
}

impl FakeNode {
    pub(super) fn new(fixture: &Fixture, answer: NodeAnswer) -> Self {
        Self {
            url: fixture.database.url().to_owned(),
            answer,
            then: None,
            meanwhile: String::new(),
            sent: Mutex::new(Vec::new()),
        }
    }

    pub(super) fn then(self, answer: NodeAnswer) -> Self {
        Self {
            then: Some(answer),
            ..self
        }
    }

    pub(super) fn meanwhile(self, statement: String) -> Self {
        Self {
            meanwhile: statement,
            ..self
        }
    }

    pub(super) fn sent(&self) -> Vec<NodeStop> {
        self.sent.lock().expect("node recorder").clone()
    }

    /// A call from the hub by a caller bound to `user`, or to nobody.
    fn call<'a>(&'a self, terminal: &'a FakeTerminal, tool: Tool, user: Option<Uuid>) -> Call<'a> {
        let user = user.map_or(CallerUser::Unbound, |user| CallerUser::Bound(Some(user)));
        Call {
            machine_id: HUB,
            reach: Some(Reach { nodes: self, user }),
            ..Call::new(terminal, tool)
        }
    }
}

impl NodeCancel for FakeNode {
    fn cancel(&self, stop: NodeStop) -> BoxFut<'_, NodeAnswer> {
        Box::pin(async move {
            self.sent.lock().expect("node recorder").push(stop);
            // The blocking client cannot run on a runtime thread.
            std::thread::scope(|scope| {
                scope
                    .spawn(|| {
                        connect_readwrite_without_grant(&self.url)
                            .expect("node connection")
                            .batch_execute(&format!("{LOCK_PROBE}{}", self.meanwhile))
                            .expect("no transaction is open while the node works");
                    })
                    .join()
                    .expect("node work");
            });
            match &self.then {
                Some(later) if self.sent().len() > 1 => later.clone(),
                _ => self.answer.clone(),
            }
        })
    }
}

pub(super) fn command(signal: NodeSignal, close_terminal: bool) -> NodeStop {
    NodeStop {
        machine_id: MACHINE,
        run_id: RUN,
        terminal_id: terminal_for(RUN),
        signal,
        close_terminal,
    }
}

fn stored_terminal(fixture: &Fixture) -> Value {
    fixture.stored(TERMINAL_ROW, terminal_for(RUN))
}

/// The call answers `expected`, and the run, its terminal and its waiters saw nothing.
#[track_caller]
fn assert_answer(fixture: &Fixture, call: &Call<'_>, run: &AgentRunRow, expected: &Value) {
    let before = stored_run(fixture, RUN);
    let terminal = run.terminal_id.as_ref().map(|_| stored_terminal(fixture));
    let (outcome, deliveries) = call.on(fixture, run);
    match outcome {
        Ok(Err(refusal)) => assert_eq!(refusal.answer(RUN), *expected, "{:?}", call.tool),
        other => panic!("{:?}: {other:?}", call.tool),
    }
    assert_eq!(call.terminal.calls(), []);
    assert_eq!(stored_run(fixture, RUN), before);
    let after = run.terminal_id.as_ref().map(|_| stored_terminal(fixture));
    assert_eq!(after, terminal);
    assert_eq!(deliveries, []);
}

fn coded(error: &str, code: &str) -> Value {
    json!({"success": false, "error": error, "error_code": code})
}

#[test]
fn a_run_its_node_stopped_is_cancelled_once_and_delivered() {
    for state in ["pending", "live", "orphaned", "exited"] {
        for tool in [Tool::Stop, CANCEL] {
            let (fixture, run) = seeded("running", state);
            let terminal = FakeTerminal::live();
            let node = FakeNode::new(&fixture, NodeAnswer::Stopped);
            let (outcome, deliveries) = node.call(&terminal, tool, Some(OWNER)).on(&fixture, &run);
            assert_ended(&outcome, ended(RunStatus::Cancelled, StopEffect::Killed));
            assert_eq!(node.sent(), [command(NodeSignal::Term, true)]);
            assert_eq!(terminal.calls(), []);
            let row = stored_run(&fixture, RUN);
            assert_eq!(row["status"], "cancelled");
            assert_eq!(row["terminal_reason"], "user_cancelled");
            assert_eq!(row["result"], STORED_RESULT);
            assert_eq!(stored_terminal(&fixture)["state"], "exited", "{state}");
            assert_eq!(deliveries, existing("cancelled", None), "{tool:?}");
            fixture.teardown();
        }
    }
}

#[test]
fn a_node_that_no_longer_has_the_run_counts_as_stopped() {
    let (fixture, run) = seeded("running", "live");
    let terminal = FakeTerminal::live();
    let node = FakeNode::new(&fixture, NodeAnswer::Failed("not_found".into()));
    let (outcome, deliveries) = node.call(&terminal, CANCEL, Some(OWNER)).on(&fixture, &run);
    let effect = StopEffect::AlreadyAbsent;
    assert_ended(&outcome, ended(RunStatus::Cancelled, effect));
    assert_eq!(node.sent().len(), 1);
    assert_eq!(stored_terminal(&fixture)["state"], "exited");
    assert_eq!(deliveries, existing("cancelled", None));
    fixture.teardown();
}

#[test]
fn a_remote_kill_reported_as_an_error_fails_the_run() {
    let (fixture, run) = seeded("running", "live");
    let terminal = FakeTerminal::live();
    let node = FakeNode::new(&fixture, NodeAnswer::Stopped);
    let (outcome, deliveries) = node.call(&terminal, FAIL, Some(OWNER)).on(&fixture, &run);
    assert_ended(&outcome, ended(RunStatus::Error, StopEffect::Killed));
    let row = stored_run(&fixture, RUN);
    assert_eq!(row["status"], "error");
    assert_eq!(row["error"], SELF_REPORTED);
    let message = format!("Agent {RUN} failed");
    assert_eq!(deliveries, existing("error", Some(&message)));
    fixture.teardown();
}

#[test]
fn a_remote_debug_kill_ends_the_run_and_leaves_its_terminal() {
    let (fixture, run) = seeded("running", "live");
    let before = stored_terminal(&fixture);
    let terminal = FakeTerminal::live();
    let node = FakeNode::new(&fixture, NodeAnswer::Stopped);
    // An unbound caller has no user to check against the machine.
    let (outcome, deliveries) = node.call(&terminal, Tool::Debug, None).on(&fixture, &run);
    assert_ended(&outcome, ended(RunStatus::Cancelled, StopEffect::Killed));
    assert_eq!(node.sent(), [command(NodeSignal::Term, false)]);
    assert_eq!(stored_run(&fixture, RUN)["status"], "cancelled");
    assert_eq!(stored_terminal(&fixture), before);
    assert_eq!(deliveries, existing("cancelled", None));
    fixture.teardown();
}

#[test]
fn a_remote_kill_without_a_stop_stores_no_ending() {
    for (tool, close_terminal) in [(CANCEL, true), (FAIL, true), (Tool::Debug, false)] {
        let (fixture, run) = seeded("running", "live");
        let before = stored_run(&fixture, RUN);
        let terminal = FakeTerminal::live();
        let node = FakeNode::new(&fixture, NodeAnswer::Stopped);
        let call = Call {
            stop: false,
            ..node.call(&terminal, tool, Some(OWNER))
        };
        let (outcome, deliveries) = call.on(&fixture, &run);
        assert_eq!(stored_run(&fixture, RUN), before, "{tool:?}");
        let kept = EndedRun {
            status: RunStatus::Running,
            ended_here: false,
            effect: StopEffect::Killed,
        };
        assert!(
            matches!(&outcome, Ok(Ok(ended)) if *ended == kept),
            "{tool:?}: {outcome:?}"
        );
        assert_eq!(node.sent(), [command(NodeSignal::Term, close_terminal)]);
        let state = if close_terminal { "exited" } else { "live" };
        assert_eq!(stored_terminal(&fixture)["state"], state, "{tool:?}");
        assert_eq!(deliveries, []);
        fixture.teardown();
    }
}

#[test]
fn a_node_is_sent_only_the_signals_it_accepts() {
    let (fixture, run) = seeded("running", "live");
    let terminal = FakeTerminal::live();
    let node = FakeNode::new(&fixture, NodeAnswer::Stopped);
    let refused = coded(
        "An agent on another machine can only be stopped with TERM or KILL",
        "unsupported_signal",
    );
    for signal in [KillSignal::Int, KillSignal::Hup, KillSignal::Quit] {
        let call = node.call(&terminal, Tool::Signal(signal), Some(OWNER));
        assert_answer(&fixture, &call, &run, &refused);
    }
    assert_eq!(node.sent(), []);
    let call = node.call(&terminal, Tool::Signal(KillSignal::Kill), Some(OWNER));
    let (outcome, _) = call.on(&fixture, &run);
    assert_ended(&outcome, ended(RunStatus::Cancelled, StopEffect::Killed));
    assert_eq!(node.sent(), [command(NodeSignal::Kill, true)]);
    fixture.teardown();
}

#[test]
fn a_stop_the_node_does_not_prove_changes_nothing() {
    let (fixture, run) = seeded("running", "live");
    let terminal = FakeTerminal::live();
    for (answer, expected) in [
        (
            NodeAnswer::StillRunning,
            coded(
                &format!("Node machine {MACHINE} did not stop run {RUN}"),
                "not_stopped",
            ),
        ),
        (
            NodeAnswer::Unreadable,
            coded(
                &format!("Node machine {MACHINE} sent an unreadable cancel reply"),
                "node_reply_lost",
            ),
        ),
        (
            NodeAnswer::Failed("node_offline".into()),
            coded("node_offline", "node_offline"),
        ),
    ] {
        for tool in [Tool::Stop, CANCEL, FAIL] {
            let node = FakeNode::new(&fixture, answer.clone());
            let call = node.call(&terminal, tool, Some(OWNER));
            assert_answer(&fixture, &call, &run, &expected);
            assert_eq!(node.sent(), [command(NodeSignal::Term, true)]);
        }
    }
    fixture.teardown();
}

#[test]
fn a_caller_who_does_not_own_the_machine_is_refused_before_anything_else() {
    let refused = coded("machine_not_owned", "machine_not_owned");
    let terminal = FakeTerminal::live();
    let (fixture, run) = seeded("running", "live");
    let node = FakeNode::new(&fixture, NodeAnswer::Stopped);
    for tool in [Tool::Stop, CANCEL, FAIL, Tool::Signal(KillSignal::Hup)] {
        let remote = node.call(&terminal, tool, Some(OUTSIDER));
        assert_answer(&fixture, &remote, &run, &refused);
        // The run's own machine is checked the same way.
        let local = Call {
            machine_id: MACHINE,
            ..node.call(&terminal, tool, Some(OUTSIDER))
        };
        assert_answer(&fixture, &local, &run, &refused);
    }
    fixture.teardown();

    let fixture = Fixture::new();
    fixture.seed_run(RUN, "running", None);
    let run = admitted(&fixture, RUN);
    let foreign = node.call(&terminal, CANCEL, Some(OUTSIDER));
    assert_answer(&fixture, &foreign, &run, &refused);
    assert_eq!(node.sent(), []);
    fixture.teardown();
}

#[test]
fn a_caller_whose_binding_names_no_user_owns_no_machine() {
    let refused = coded("machine_not_owned", "machine_not_owned");
    let terminal = FakeTerminal::live();
    for machine_id in [HUB, MACHINE] {
        let (fixture, run) = seeded("running", "live");
        let node = FakeNode::new(&fixture, NodeAnswer::Stopped);
        for tool in [Tool::Stop, CANCEL] {
            let call = Call {
                machine_id,
                reach: Some(Reach {
                    nodes: &node,
                    user: CallerUser::Bound(None),
                }),
                ..Call::new(&terminal, tool)
            };
            assert_answer(&fixture, &call, &run, &refused);
        }
        assert_eq!(node.sent(), []);
        fixture.teardown();
    }
}

#[test]
fn a_kill_of_a_parked_run_on_another_machine_requests_its_reap() {
    for (state, asked) in [("exited", 0), ("live", 1)] {
        let (fixture, _) = seeded("cancelled", state);
        fixture.change_binding(&update_run("terminal_reason = 'daemon_stop'"));
        let run = admitted(&fixture, RUN);
        let terminal = FakeTerminal::live();
        let node = FakeNode::new(&fixture, NodeAnswer::Stopped);
        let (outcome, deliveries) = node.call(&terminal, CANCEL, Some(OWNER)).on(&fixture, &run);
        assert!(
            matches!(&outcome, Ok(Ok(ended)) if ended.status == RunStatus::Cancelled
                && !ended.ended_here),
            "{state}: {outcome:?}"
        );
        assert_eq!(node.sent().len(), asked, "{state}");
        let row = stored_run(&fixture, RUN);
        assert_eq!(row["terminal_reason"], "daemon_stop");
        let metadata = &row["resume_metadata_json"];
        assert!(
            metadata["daemon_stop_orphan_reap_requested_at"].is_string(),
            "{state}: {metadata}"
        );
        assert_eq!(deliveries, []);
        fixture.teardown();
    }

    // A node that did not stop the run leaves its recovery window open.
    let (fixture, _) = seeded("cancelled", "live");
    fixture.change_binding(&update_run("terminal_reason = 'daemon_stop'"));
    let run = admitted(&fixture, RUN);
    let terminal = FakeTerminal::live();
    let node = FakeNode::new(&fixture, NodeAnswer::StillRunning);
    let expected = coded(
        &format!("Node machine {MACHINE} did not stop run {RUN}"),
        "not_stopped",
    );
    let call = node.call(&terminal, CANCEL, Some(OWNER));
    assert_answer(&fixture, &call, &run, &expected);
    fixture.teardown();
}

#[test]
fn a_caller_that_reaches_no_node_is_refused_a_run_on_another_machine() {
    let (fixture, run) = seeded("running", "live");
    let terminal = FakeTerminal::live();
    let refused = coded("machine_not_owned", "machine_not_owned");
    for tool in [Tool::Stop, CANCEL, FAIL, Tool::Debug] {
        let call = Call {
            machine_id: HUB,
            ..Call::new(&terminal, tool)
        };
        assert_answer(&fixture, &call, &run, &refused);
    }
    fixture.teardown();
}

#[test]
fn a_remote_run_without_a_terminal_is_refused_before_the_node_is_asked() {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "running", None);
    let run = admitted(&fixture, RUN);
    let terminal = FakeTerminal::live();
    let node = FakeNode::new(&fixture, NodeAnswer::Stopped);
    for tool in [Tool::Stop, CANCEL] {
        let call = node.call(&terminal, tool, Some(OWNER));
        let refused = coded("agent run has no terminal", "no_terminal");
        assert_answer(&fixture, &call, &run, &refused);
    }
    assert_eq!(node.sent(), []);
    fixture.teardown();
}

#[test]
fn a_caller_without_authority_over_a_remote_run_learns_only_that() {
    let (fixture, run) = seeded("running", "live");
    seed_seat(&fixture);
    let terminal = FakeTerminal::live();
    let node = FakeNode::new(&fixture, NodeAnswer::Stopped);
    for user in [OWNER, OUTSIDER] {
        let call = Call {
            caller: Some(SEAT),
            ..node.call(&terminal, CANCEL, Some(user))
        };
        let refused = not_owned_refusal(&RUN.to_string());
        assert_answer(&fixture, &call, &run, &refused);
    }
    assert_eq!(node.sent(), []);
    fixture.teardown();
}

#[test]
fn a_remote_run_that_ended_while_the_node_worked_keeps_its_ending() {
    let (fixture, run) = seeded("running", "live");
    let terminal = FakeTerminal::live();
    let node = FakeNode::new(&fixture, NodeAnswer::Stopped).meanwhile(update_run(
        "status = 'success', completed_at = to_timestamp(43)",
    ));
    let (outcome, deliveries) = node.call(&terminal, CANCEL, Some(OWNER)).on(&fixture, &run);
    assert_ended(
        &outcome,
        EndedRun {
            status: RunStatus::Success,
            ended_here: false,
            effect: StopEffect::Killed,
        },
    );
    let row = stored_run(&fixture, RUN);
    assert_eq!(row["status"], "success");
    assert_eq!(row["terminal_reason"], Value::Null);
    assert_eq!(row["pending_terminal_action"], Value::Null);
    assert_eq!(stored_terminal(&fixture)["state"], "exited");
    assert_eq!(deliveries, existing("success", None));
    fixture.teardown();
}

#[test]
fn a_remote_terminal_that_was_replaced_while_the_node_worked_is_left_alone() {
    for change in [
        "attempt_generation = attempt_generation + 1",
        "host_epoch = 'synthetic-next-epoch'",
    ] {
        let (fixture, run) = seeded("running", "live");
        let before = stored_run(&fixture, RUN);
        let terminal = FakeTerminal::live();
        let node = FakeNode::new(&fixture, NodeAnswer::Stopped)
            .meanwhile(format!("UPDATE terminals SET {change}"));
        let (outcome, deliveries) = node.call(&terminal, CANCEL, Some(OWNER)).on(&fixture, &run);
        assert!(
            matches!(outcome, Err(StopFailure::CaptureConflict)),
            "{change}: {outcome:?}"
        );
        assert_eq!(node.sent().len(), 1);
        assert_eq!(stored_run(&fixture, RUN), before);
        assert_eq!(stored_terminal(&fixture)["state"], "live");
        assert_eq!(deliveries, []);
        fixture.teardown();
    }
}

#[test]
fn a_finished_remote_run_whose_terminal_exited_answers_its_stored_ending() {
    let (fixture, run) = seeded("success", "exited");
    let before = stored_run(&fixture, RUN);
    let terminal = FakeTerminal::live();
    let node = FakeNode::new(&fixture, NodeAnswer::Stopped);
    let (outcome, deliveries) = node.call(&terminal, CANCEL, Some(OWNER)).on(&fixture, &run);
    assert_ended(
        &outcome,
        EndedRun {
            status: RunStatus::Success,
            ended_here: false,
            effect: StopEffect::AlreadyAbsent,
        },
    );
    assert_eq!(node.sent(), []);
    assert_eq!(stored_run(&fixture, RUN), before);
    assert_eq!(deliveries, existing("success", None));
    fixture.teardown();
}
