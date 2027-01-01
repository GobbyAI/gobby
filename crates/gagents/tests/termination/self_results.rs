//! What an agent's own ending stores, and what its claim and its waiters get, as
//! `_complete_self_terminated_run` in `src/gobby/mcp_proxy/tools/agents_termination.py` and
//! `complete_and_notify_agent_run` in `src/gobby/agents/run_completion.py` do.

use super::*;

/// `kill_own_run` with `facts` for a run on this machine. `refused` is whether the release fails
/// and whether delivery admission is closed. A run without a terminal has no process left.
fn own_end(
    fixture: &Fixture,
    run_id: Uuid,
    terminal: FakeTerminal,
    facts: &EndFacts<'_>,
    [release_fails, admission_closed]: [bool; 2],
) -> (Value, Vec<TailStep>) {
    let kill = AdmittedKill {
        run: admitted(fixture, run_id),
        signal: KillSignal::Term,
        status: KillStatus::Success,
    };
    let node = Arc::new(FakeNode::new(fixture, NodeAnswer::Stopped));
    let processes = Arc::new(FakeProcesses::new(fixture, &[]));
    let daemon = Daemon {
        machine_id: MACHINE,
        user: CallerUser::Unbound,
        node: &node,
        processes: &processes,
    };
    let caller = Some(session_for(run_id));
    let jobs = SelfEndJobs::default();
    let ended = runtime().block_on(async {
        let tail = Arc::new(Tail {
            observer: fixture.pool("gobby-gdaemon-self-result-observer"),
            run_id,
            steps: Mutex::new(Vec::new()),
            release_fails,
            admission_closed,
        });
        let execution = daemon.execution(fixture, &Arc::new(terminal), &tail, Duration::ZERO);
        let answer = kill_own_run(&jobs, execution, caller, kill, false, facts).await;
        let steps = std::mem::take(&mut *tail.steps.lock().expect("tail recorder"));
        (answer, steps)
    });
    assert_eq!(node.sent(), []);
    ended
}

fn facts(exit: ExitFacts<'_>) -> EndFacts<'_> {
    EndFacts {
        exit,
        ..exit_facts()
    }
}

/// The answer for a run with a managed terminal.
fn killed(run_id: Uuid, status: &str) -> Value {
    json!({"success": true, "terminal_killed": true, "run_id": run_id, "status": status})
}

/// The answer for `RUN` without a managed terminal, whose process is gone.
fn process_gone() -> Value {
    succeeded(ProcessStop::AlreadyDead { pid: PID }.answer())
}

fn seed_own(fixture: &Fixture, run_id: Uuid, task_id: Uuid) {
    fixture.seed_run(run_id, "running", None);
    fixture.seed_terminal(run_id, "live");
    fixture.seed_task(run_id, task_id);
}

/// What another writer that ends a run leaves in every field of its ending and its intent.
fn rival_ending(run_id: Uuid, status: &str, reason_and_error: &str) -> String {
    format!(
        "UPDATE agent_runs SET status = '{status}', terminal_reason = {reason_and_error},
             pending_terminal_action = NULL, pending_terminal_reason = NULL,
             termination_requested_at = NULL, pid = NULL, completed_at = to_timestamp(42)
         WHERE id = '{run_id}'"
    )
}

/// `src/gobby/agents/run_completion.py:378-398`: the stored ending decides the status, the error
/// and the claim, and every composed field stays. The answer names the stored status and is no
/// noop (`src/gobby/mcp_proxy/tools/agents_termination.py:198-222`).
#[test]
fn an_ending_stored_during_an_own_stop_is_still_handed_off() {
    let [second, third] = [402, 403].map(Uuid::from_u128);
    let signed = |run_id| ComposedResult {
        signoff_message: Some("approved".to_owned()),
        ..clean_exit(run_id).1
    };
    let failed = ComposedResult {
        status: "timeout".to_owned(),
        error: Some("rival synthetic error".to_owned()),
        ..signed(third)
    };
    let mut reasoned = killed(second, "success");
    reasoned["terminal_reason"] = json!("task_completed");
    let mut timed_out = killed(third, "timeout");
    timed_out["error"] = json!("rival synthetic error");
    let rivals = [
        (
            RUN,
            "success",
            "NULL, error = NULL",
            killed(RUN, "success"),
            vec![
                released(RUN, TASK),
                handed_off(signed(RUN), clean_message(RUN), "success"),
            ],
        ),
        (
            second,
            "success",
            "'task_completed', error = NULL",
            reasoned,
            vec![handed_off(signed(second), clean_message(second), "success")],
        ),
        (
            third,
            "timeout",
            "NULL, error = 'rival synthetic error'",
            timed_out,
            vec![handed_off(failed, clean_message(third), "timeout")],
        ),
    ];
    let fixture = Fixture::new();
    for (task, (run_id, status, change, answered, handed)) in (TASK.as_u128()..).zip(rivals) {
        seed_own(&fixture, run_id, Uuid::from_u128(task));
        let rival = rival_ending(run_id, status, change);
        let terminal = FakeTerminal::live().meanwhile(&fixture, "present", rival);
        let exit = ExitFacts {
            signoff: Some("approved"),
            ..clean_exit(run_id).0
        };
        let (answer, steps) = own_end(&fixture, run_id, terminal, &facts(exit), [false, false]);
        assert_eq!(answer, answered);
        assert_eq!(steps, handed);
        let run = stored_run(&fixture, run_id);
        assert_eq!(run["completed_at"], json!("1970-01-01T00:00:42+00:00"));
    }
    fixture.teardown();
}

/// The same when a node stops the run and another writer ends it before the node answers.
#[test]
fn an_ending_stored_during_an_own_remote_stop_is_still_handed_off() {
    let (fixture, run) = own_run("running", true);
    let rival = rival_ending(RUN, "timeout", "NULL, error = 'rival synthetic error'");
    let node = Arc::new(FakeNode::new(&fixture, NodeAnswer::Stopped).meanwhile(rival));
    let processes = Arc::new(FakeProcesses::new(&fixture, &[]));
    let daemon = Daemon {
        machine_id: HUB,
        user: CallerUser::Bound(Some(OWNER)),
        node: &node,
        processes: &processes,
    };
    let (answer, steps) = daemon.takes(&fixture, &own_kill(&run, false));
    let mut expected = killed(RUN, "timeout");
    expected["error"] = json!("rival synthetic error");
    assert_eq!(answer, expected);
    let failed = ComposedResult {
        status: "timeout".to_owned(),
        error: Some("rival synthetic error".to_owned()),
        ..clean_exit(RUN).1
    };
    assert_eq!(steps, [handed_off(failed, clean_message(RUN), "timeout")]);
    let run = stored_run(&fixture, RUN);
    assert_eq!(run["completed_at"], json!("1970-01-01T00:00:42+00:00"));
    fixture.teardown();
}

/// Python ends only a pending or running run (`src/gobby/agents/runner_queries.py:127`) and
/// hands off only an ended one (`src/gobby/agents/run_completion.py:379`).
#[test]
fn an_own_queued_run_is_neither_ended_nor_handed_off() {
    let (fixture, run) = own_run("queued", false);
    let before = stored_run(&fixture, RUN);
    let node = Arc::new(FakeNode::new(&fixture, NodeAnswer::Stopped));
    let processes = Arc::new(FakeProcesses::new(&fixture, &[]));
    let daemon = Daemon {
        machine_id: MACHINE,
        user: CallerUser::Unbound,
        node: &node,
        processes: &processes,
    };
    let (answer, steps) = daemon.takes(&fixture, &own_kill(&run, false));
    assert_eq!(answer["noop"], json!(true), "{answer}");
    assert_eq!(answer["status"], json!("queued"), "{answer}");
    assert_eq!(steps, []);
    assert_eq!(stored_run(&fixture, RUN), before);
    fixture.teardown();
}

/// `src/gobby/agents/run_completion.py:391-417`: the commit, then the claim release, then the
/// hand-off. Refusing the hand-off undoes nothing. Python delivers nothing when the release
/// raises; here the waiters still hear of the ended run.
#[test]
fn a_refused_release_or_handoff_leaves_the_own_ending() {
    for refused in [[true, false], [false, true]] {
        let fixture = Fixture::new();
        seed_own(&fixture, RUN, TASK);
        let (answer, steps) = own_end(&fixture, RUN, FakeTerminal::live(), &exit_facts(), refused);
        assert_eq!(answer, killed(RUN, "success"), "{refused:?}");
        assert_completed(&fixture, &steps);
        fixture.teardown();
    }
}

/// `_complete_self_terminated_run` in `src/gobby/mcp_proxy/tools/agents_termination.py:84-233`.
/// The two runs carry every field between them.
#[test]
fn an_own_ending_delivers_the_full_result() {
    let fixture = Fixture::new();
    let dirty = paths(&["src/left.py"]);
    let second = Uuid::from_u128(402);
    let signoff = Some("approved with notes");
    let early = ExitFacts {
        early_exit_step: Some("review"),
        dirty_paths: Some(&dirty),
        signoff,
        ..ExitFacts::default()
    };
    let unfinished = ExitFacts {
        early_exit_step: None,
        ..early
    };
    let mut actual = Vec::new();
    for (run_id, exit) in [(RUN, early), (second, unfinished)] {
        fixture.seed_run(run_id, "running", None);
        fixture.seed_terminal(run_id, "live");
        let ended = own_end(
            &fixture,
            run_id,
            FakeTerminal::live(),
            &facts(exit),
            [false, false],
        );
        let states = [
            fixture.stored(TERMINAL_ROW, terminal_for(run_id))["state"].take(),
            fixture.stored(SESSION_ROW, session_for(run_id))["status"].take(),
        ];
        actual.push((ended, stored_run(&fixture, run_id), states));
    }
    fixture.teardown();
    let results = [
        (
            ComposedResult {
                dirty_paths: Some(dirty.clone()),
                terminal_reason: Some("early_exit".to_owned()),
                incomplete_step: Some("review".to_owned()),
                signoff_message: signoff.map(str::to_owned),
                ..composed(RUN, "incomplete")
            },
            format!("Agent {RUN} completed; dirty_paths=[\"src/left.py\"]"),
        ),
        (
            ComposedResult {
                dirty_paths: Some(dirty.clone()),
                remediation: Some(REMEDIATION.to_owned()),
                signoff_message: signoff.map(str::to_owned),
                ..composed(second, "incomplete")
            },
            format!(
                "Agent {second} left attributed dirty paths; {REMEDIATION} \
                 dirty_paths=[\"src/left.py\"]"
            ),
        ),
    ];
    for (((answer, steps), run, states), (result, message)) in actual.into_iter().zip(results) {
        let mut expected = killed(result.run_id, "success");
        if let Some(reason) = &result.terminal_reason {
            expected["terminal_reason"] = json!(reason);
        }
        assert_eq!(answer, expected);
        assert_eq!(steps, [handed_off(result, message, "success")]);
        assert_eq!(run["status"], json!("success"));
        assert_eq!(run["error"], Value::Null);
        assert_eq!(run["result"], json!(STORED_RESULT));
        assert_eq!(
            [&run["tool_calls_count"], &run["turns_used"]],
            [&json!(7), &json!(3)]
        );
        assert_eq!(states, [json!("exited"), json!("expired")]);
    }
}

/// `src/gobby/mcp_proxy/tools/agents_termination.py:123-133` stores the composed reason.
#[test]
fn an_own_ending_stores_the_composed_reason() {
    let fixture = Fixture::new();
    let dirty = paths(&["src/left.py"]);
    let exits = [
        (
            ExitFacts {
                blocker_handed_off: true,
                ..ExitFacts::default()
            },
            json!("task_blocker"),
        ),
        (
            ExitFacts {
                early_exit_step: Some("review"),
                ..ExitFacts::default()
            },
            json!("early_exit"),
        ),
        (
            ExitFacts {
                dirty_paths: Some(&dirty),
                ..ExitFacts::default()
            },
            Value::Null,
        ),
        (clean_exit(RUN).0, Value::Null),
    ];
    let mut actual = Vec::new();
    for (run_id, (exit, reason)) in (RUN.as_u128()..).map(Uuid::from_u128).zip(exits) {
        fixture.seed_run(run_id, "running", None);
        fixture.seed_terminal(run_id, "live");
        fixture.change_binding(&format!(
            "UPDATE agent_runs SET terminal_reason = 'early_exit' WHERE id = '{run_id}'"
        ));
        let (answer, _) = own_end(
            &fixture,
            run_id,
            FakeTerminal::live(),
            &facts(exit),
            [false, false],
        );
        actual.push((reason, answer, stored_run(&fixture, run_id)));
    }
    fixture.teardown();
    for (reason, answer, run) in actual {
        assert_eq!(answer["status"], json!("success"));
        assert_eq!(run["terminal_reason"], reason);
    }
}

/// `src/gobby/agents/run_completion.py:391-398`.
#[test]
fn only_a_clean_own_success_with_a_task_releases_the_claim() {
    let fixture = Fixture::new();
    let dirty = paths(&["src/left.py"]);
    let clean = clean_exit(RUN).0;
    let cases = [
        ("clean", clean, None, true),
        (
            "blocked",
            ExitFacts {
                blocker_handed_off: true,
                ..clean
            },
            None,
            false,
        ),
        (
            "early exit",
            ExitFacts {
                early_exit_step: Some("review"),
                ..clean
            },
            None,
            false,
        ),
        (
            "dirty paths",
            ExitFacts {
                dirty_paths: Some(&dirty),
                ..clean
            },
            None,
            false,
        ),
        ("no task", clean, Some("task_id = NULL"), false),
    ];
    let mut actual = Vec::new();
    for (offset, (name, exit, change, releases)) in (0_u128..).zip(cases) {
        let run_id = Uuid::from_u128(RUN.as_u128() + offset);
        let task_id = Uuid::from_u128(TASK.as_u128() + offset);
        fixture.seed_run(run_id, "running", None);
        fixture.seed_terminal(run_id, "live");
        fixture.seed_task(run_id, task_id);
        if let Some(change) = change {
            fixture.change_binding(&format!(
                "UPDATE agent_runs SET {change} WHERE id = '{run_id}'"
            ));
        }
        let (answer, steps) = own_end(
            &fixture,
            run_id,
            FakeTerminal::live(),
            &facts(exit),
            [false, false],
        );
        let expected = releases.then(|| released(run_id, task_id));
        actual.push((name, answer, steps, expected));
    }
    fixture.teardown();
    for (name, answer, mut steps, release) in actual {
        assert_eq!(answer["status"], json!("success"), "{name}");
        assert!(matches!(steps.pop(), Some(TailStep::HandOff(_))), "{name}");
        assert_eq!(steps, Vec::from_iter(release), "{name}");
    }
}

/// `src/gobby/mcp_proxy/tools/agents_termination.py:198-212`: the same ending with no intent and
/// no capture.
#[test]
fn an_own_ending_without_a_terminal_stores_the_close_details_and_no_capture() {
    let (fixture, _) = own_run("running", false);
    fixture.change_binding(&update_run("result = NULL"));
    let ending = EndFacts {
        close_details: Some(CLOSE_DETAILS),
        ..exit_facts()
    };
    let (answer, steps) = own_end(&fixture, RUN, FakeTerminal::live(), &ending, [false, false]);
    assert_eq!(answer, process_gone());
    assert_completed(&fixture, &steps);
    let run = stored_run(&fixture, RUN);
    assert_eq!(run["result"], json!(CLOSE_DETAILS));
    assert_eq!(run["capture_id"], Value::Null);
    fixture.teardown();
}

/// Python's waiters get `notify_result` (`src/gobby/agents/run_completion.py:184-199`). The row
/// keeps it, because the dirty paths are stored nowhere else.
#[test]
fn an_own_ending_stores_its_waiters_result() {
    let fixture = Fixture::new();
    let dirty = paths(&["src/left.py"]);
    let [second, third, fourth] = [402, 403, 404].map(Uuid::from_u128);
    let cases = [
        (
            RUN,
            ExitFacts {
                dirty_paths: Some(&dirty),
                signoff: Some("approved with notes"),
                ..ExitFacts::default()
            },
            "NULL",
            json!({"completion": {
                "status": "incomplete",
                "run_id": RUN.to_string(),
                "dirty_paths": ["src/left.py"],
                "remediation": REMEDIATION,
                "signoff_message": "approved with notes",
            }}),
        ),
        (
            second,
            ExitFacts {
                early_exit_step: Some("review"),
                dirty_paths: Some(&dirty),
                ..ExitFacts::default()
            },
            "'null'",
            json!({"completion": {
                "status": "incomplete",
                "run_id": second.to_string(),
                "dirty_paths": ["src/left.py"],
                "terminal_reason": "early_exit",
                "incomplete_step": "review",
            }}),
        ),
        (
            third,
            ExitFacts {
                blocker_handed_off: true,
                ..ExitFacts::default()
            },
            r#"'{"synthetic": true}'"#,
            json!({"synthetic": true, "completion": {
                "status": "blocked",
                "run_id": third.to_string(),
                "dirty_paths": null,
                "terminal_reason": "task_blocker",
            }}),
        ),
        (
            fourth,
            clean_exit(fourth).0,
            r#"'{"sandbox": {}}'"#,
            json!({
                "sandbox": {"violation_count": 0, "violation_count_truncated": false},
                "completion": {
                    "status": "success",
                    "run_id": fourth.to_string(),
                    "dirty_paths": [],
                },
            }),
        ),
    ];
    let mut actual = Vec::new();
    for (run_id, exit, metadata, expected) in cases {
        fixture.seed_run(run_id, "running", None);
        fixture.change_binding(&format!(
            "UPDATE agent_runs SET resume_metadata_json = {metadata} WHERE id = '{run_id}'"
        ));
        let (answer, _) = own_end(
            &fixture,
            run_id,
            FakeTerminal::live(),
            &facts(exit),
            [false, false],
        );
        actual.push((answer, stored_run(&fixture, run_id), expected));
    }
    fixture.teardown();
    for (answer, run, expected) in actual {
        assert_eq!(answer["status"], json!("success"));
        assert_eq!(run["resume_metadata_json"], expected);
    }
}

/// A wait that reads the row must not take unfinished work for a success.
#[test]
fn a_wait_gets_the_result_its_runs_ending_stored() {
    let fixture = Fixture::new();
    let dirty = paths(&["src/left.py"]);
    fixture.seed_run(RUN, "running", None);
    let exit = ExitFacts {
        dirty_paths: Some(&dirty),
        ..ExitFacts::default()
    };
    let (answer, _) = own_end(
        &fixture,
        RUN,
        FakeTerminal::live(),
        &facts(exit),
        [false, false],
    );
    let wait = || {
        runtime().block_on(async {
            let pool = fixture.pool("gobby-gdaemon-run-outcome-wait");
            CompletionWaiter::default()
                .wait(RUN, Some(Duration::from_secs(4)), &RunOutcomes(&pool))
                .await
        })
    };
    let ended = wait();
    fixture.change_binding(&format!(
        "UPDATE agent_runs SET status = 'timeout', error = 'later synthetic error'
         WHERE id = '{RUN}'"
    ));
    let replaced = wait();
    fixture.teardown();
    assert_eq!(answer, process_gone());
    let mut expected = json!({
        "status": "incomplete",
        "run_id": RUN.to_string(),
        "dirty_paths": ["src/left.py"],
        "remediation": REMEDIATION,
    });
    assert_eq!(ended, Ok(expected.clone()));
    expected["status"] = json!("timeout");
    expected["error"] = json!("later synthetic error");
    assert_eq!(replaced, Ok(expected));
}

/// Python merges its own keys into the same column after a run ends
/// (`src/gobby/storage/agents/_runtime.py:98-106`).
#[test]
fn a_later_metadata_merge_keeps_the_stored_result() {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "running", None);
    let (answer, _) = own_end(
        &fixture,
        RUN,
        FakeTerminal::live(),
        &exit_facts(),
        [false, false],
    );
    fixture.change_binding(&format!(
        "UPDATE agent_runs
         SET resume_metadata_json =
                 COALESCE(resume_metadata_json, '{{}}'::jsonb) || '{{\"synthetic\": 1}}'::jsonb
         WHERE id = '{RUN}'"
    ));
    let run = stored_run(&fixture, RUN);
    let outcomes = run_outcomes(&fixture, &[RUN]);
    fixture.teardown();
    assert_eq!(answer, process_gone());
    let result = json!({
        "status": "success",
        "run_id": RUN.to_string(),
        "dirty_paths": [],
    });
    assert_eq!(
        run["resume_metadata_json"],
        json!({"synthetic": 1, "completion": result})
    );
    assert_eq!(outcomes, [DurableCompletion::Settled(result)]);
}

#[test]
fn an_own_ending_replaces_metadata_python_cannot_read() {
    let result = json!({
        "status": "success",
        "run_id": RUN.to_string(),
        "dirty_paths": [],
    });
    for (stored, kept) in [
        ("'[1]'", json!({})),
        ("'7'", json!({})),
        ("to_jsonb('{\"kept\": 1}'::text)", json!({"kept": 1})),
        ("to_jsonb('{\"lost\": \"\\u0000\"}'::text)", json!({})),
    ] {
        let fixture = Fixture::new();
        fixture.seed_run(RUN, "running", None);
        fixture.change_binding(&format!(
            "UPDATE agent_runs SET resume_metadata_json = {stored}::jsonb WHERE id = '{RUN}'"
        ));
        let (answer, _) = own_end(
            &fixture,
            RUN,
            FakeTerminal::live(),
            &exit_facts(),
            [false, false],
        );
        let run = stored_run(&fixture, RUN);
        let outcomes = run_outcomes(&fixture, &[RUN]);
        fixture.teardown();
        assert_eq!(answer, process_gone());
        let mut expected = kept;
        expected["completion"] = result.clone();
        assert_eq!(run["resume_metadata_json"], expected, "{stored}");
        assert_eq!(
            outcomes,
            [DurableCompletion::Settled(result.clone())],
            "{stored}"
        );
    }
}

/// A run restarted before the stop is another attempt.
#[test]
fn an_own_run_restarted_before_the_stop_is_neither_stopped_nor_ended() {
    let fixture = Fixture::new();
    seed_own(&fixture, RUN, TASK);
    let restart = update_run("started_at = to_timestamp(99)");
    let terminal = FakeTerminal::live().meanwhile(&fixture, "present", restart);
    let (answer, steps) = own_end(&fixture, RUN, terminal, &exit_facts(), [false, false]);
    assert_eq!(answer["error_code"], json!("capture_conflict"), "{answer}");
    assert_eq!(steps, []);
    assert_eq!(stored_run(&fixture, RUN)["status"], json!("running"));
    assert_eq!(terminal_row(&fixture)["state"], json!("live"));
    fixture.teardown();
}
