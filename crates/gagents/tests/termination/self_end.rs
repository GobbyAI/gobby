//! An agent ending its own run, as `end_agent_run` in
//! `src/gobby/mcp_proxy/tools/agents_lifecycle_tools.py` does for a managed terminal on this
//! machine, with Python's answers.

use gobby_agents::self_end::{Caller, EndFacts, SelfEnd, SelfEndJobs, end_agent_run};
use serde_json::Map;

use super::*;

const MACHINE: Uuid = Uuid::from_u128(0x6000_0000_0000_0000_0000_0000_0000_0001);
const ELSEWHERE: Uuid = Uuid::from_u128(0x6000_0000_0000_0000_0000_0000_0000_0002);
const OTHER_PARENT: Uuid = Uuid::from_u128(303);
const ATTEMPT: i32 = 3;
const CANDIDATE: &str = "gobby-gdaemon-self-end-candidate";
const STATE: &str = "synthetic state";
const NEXT_STEP: &str = "synthetic next step";
const CHANGED: &str = "agent run changed before its termination was recorded";

/// The handoff an agent leaves.
fn handoff() -> Map<String, Value> {
    let Value::Object(arguments) = json!({"current_state": STATE, "next_steps": [NEXT_STEP]})
    else {
        unreachable!("a literal object")
    };
    arguments
}

/// The run's own session calling.
fn own_session() -> Caller {
    Caller {
        run_id: None,
        session_id: Some(session_for(RUN)),
    }
}

/// A running run with a live terminal and a task.
fn seeded() -> Fixture {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "running", None);
    fixture.seed_terminal(RUN, "live");
    fixture.seed_task(RUN, TASK);
    fixture
}

/// One call, on `machine_id`, with a clean exit.
fn end_on(
    fixture: &Fixture,
    terminal: &Arc<FakeTerminal>,
    machine_id: Uuid,
    caller: Caller,
    arguments: &Map<String, Value>,
) -> (Value, Vec<TailStep>) {
    let (exit, _) = clean_exit(RUN);
    let facts = EndFacts {
        exit,
        close_details: None,
        counters: [7, 3],
        sandbox_violations: None,
    };
    runtime().block_on(async {
        let pool = fixture.armed_pool(CANDIDATE);
        let tail = Arc::new(Tail {
            observer: fixture.pool("gobby-gdaemon-self-end-observer"),
            run_id: RUN,
            steps: Mutex::new(Vec::new()),
            release_fails: false,
            admission_closed: false,
        });
        let execution = SelfEnd {
            pool: Arc::new(pool),
            terminal: terminal.clone(),
            delivery: tail.clone(),
            claims: tail.clone(),
            sessions: ignore_transitions(),
            machine_id,
            held_terminals: Vec::new(),
        };
        let jobs = SelfEndJobs::default();
        let answer = end_agent_run(&jobs, execution, caller, arguments, &facts).await;
        let steps = std::mem::take(&mut *tail.steps.lock().expect("tail recorder"));
        (answer, steps)
    })
}

fn end(fixture: &Fixture, terminal: &Arc<FakeTerminal>, caller: Caller) -> (Value, Vec<TailStep>) {
    end_on(fixture, terminal, MACHINE, caller, &handoff())
}

/// Handoff records, then delivery receipts.
fn handoff_rows(fixture: &Fixture) -> [i64; 2] {
    let mut client = connect_readwrite_without_grant(fixture.database.url()).expect("count");
    ["session_handoffs", "session_handoff_deliveries"].map(|table| {
        client
            .query_one(&format!("SELECT count(*) FROM {table}"), &[])
            .expect("count rows")
            .get(0)
    })
}

/// The staged agent-end handoff, as Python reads it back.
fn staged(fixture: &Fixture) -> Value {
    let mut client = connect_readwrite_without_grant(fixture.database.url()).expect("staged");
    let text: String = client
        .query_one(
            "SELECT jsonb_build_object(
                 'handoff_id', h.id, 'session_id', h.session_id,
                 'current_state', h.current_state, 'next_steps', h.next_steps_json,
                 'attempt_id', d.attempt_id, 'boundary_kind', d.boundary_kind,
                 'continuation_session_id', d.continuation_session_id)::text
             FROM session_handoffs h JOIN session_handoff_deliveries d ON d.handoff_id = h.id",
            &[],
        )
        .expect("one staged handoff")
        .get(0);
    serde_json::from_str(&text).expect("staged handoff json")
}

fn the_staged_handoff() -> Value {
    json!({
        "session_id": session_for(RUN),
        "current_state": STATE,
        "next_steps": [NEXT_STEP],
        "attempt_id": RUN.simple().to_string(),
        "boundary_kind": "agent_end",
        "continuation_session_id": PARENT,
    })
}

fn without_id(mut staged: Value) -> Value {
    if let Some(row) = staged.as_object_mut() {
        row.remove("handoff_id");
    }
    staged
}

fn failure(error: &str, code: &str) -> Value {
    json!({"success": false, "run_id": RUN, "error": error, "error_code": code})
}

/// Nothing was written and nothing was asked of the host or the waiters.
#[track_caller]
fn assert_untouched(
    fixture: &Fixture,
    terminal: &FakeTerminal,
    before: &Value,
    steps: &[TailStep],
) {
    assert_eq!(handoff_rows(fixture), [0, 0]);
    assert_eq!(terminal.effects(), Vec::<&str>::new());
    assert_eq!(&stored_run(fixture, RUN), before);
    assert_eq!(steps, []);
}

/// The handoff was staged, and the run, its host and its waiters were left alone.
#[track_caller]
fn assert_staged_only(fixture: &Fixture, terminal: &FakeTerminal, steps: &[TailStep]) {
    assert_eq!(handoff_rows(fixture), [1, 1]);
    assert_eq!(without_id(staged(fixture)), the_staged_handoff());
    assert_eq!(terminal.effects(), Vec::<&str>::new());
    let run = stored_run(fixture, RUN);
    assert_eq!(run["status"], json!("running"));
    assert_eq!(run["pending_terminal_action"], Value::Null);
    assert_eq!(steps, []);
}

/// `build_handoff_payload` in `src/gobby/sessions/handoff_records.py`.
#[test]
fn an_invalid_handoff_is_refused_and_nothing_is_written() {
    let fixture = seeded();
    let cases = [
        (json!({}), "current_state must be a nonblank string"),
        (
            json!({"current_state": STATE}),
            "next_steps must contain at least one nonblank string",
        ),
        (
            json!({"current_state": STATE, "next_steps": NEXT_STEP}),
            "next_steps must be a list of nonblank strings",
        ),
        (
            json!({"current_state": STATE, "next_steps": [" "]}),
            "next_steps[0] must be a nonblank string",
        ),
    ];
    let before = stored_run(&fixture, RUN);
    for (arguments, error) in cases {
        let Value::Object(arguments) = arguments else {
            unreachable!("a literal object")
        };
        let terminal = Arc::new(FakeTerminal::live());
        let (answer, steps) = end_on(&fixture, &terminal, MACHINE, own_session(), &arguments);
        assert_eq!(
            answer,
            json!({"success": false, "error": error, "error_code": "invalid_handoff"})
        );
        assert_untouched(&fixture, &terminal, &before, &steps);
    }
    fixture.teardown();
}

#[test]
fn each_failed_run_lookup_answers_in_pythons_words() {
    let fixture = seeded();
    let gone = Uuid::from_u128(999);
    let cases = [
        (
            Caller::default(),
            json!({"success": false, "error": "No active session context available"}),
        ),
        (
            Caller {
                run_id: None,
                session_id: Some(PARENT),
            },
            json!({"success": false, "error": format!("No agent found for session {PARENT}")}),
        ),
        (
            Caller {
                run_id: Some(gone),
                session_id: None,
            },
            json!({"success": false, "error": format!("Agent run {gone} not found")}),
        ),
        (
            Caller {
                run_id: Some(RUN),
                session_id: Some(PARENT),
            },
            json!({
                "success": false,
                "error": "Trusted agent run does not match the active session context",
            }),
        ),
    ];
    let before = stored_run(&fixture, RUN);
    for (caller, expected) in cases {
        let terminal = Arc::new(FakeTerminal::live());
        let (answer, steps) = end(&fixture, &terminal, caller);
        assert_eq!(answer, expected, "{caller:?}");
        assert_untouched(&fixture, &terminal, &before, &steps);
    }
    fixture.teardown();
}

#[test]
fn a_run_without_its_child_session_is_refused() {
    let fixture = seeded();
    fixture.change_binding(&format!(
        "UPDATE agent_runs SET child_session_id = NULL WHERE id = '{RUN}'"
    ));
    let before = stored_run(&fixture, RUN);
    let terminal = Arc::new(FakeTerminal::live());
    let trusted = Caller {
        run_id: Some(RUN),
        session_id: None,
    };
    let (answer, steps) = end(&fixture, &terminal, trusted);
    assert_eq!(
        answer,
        json!({
            "success": false,
            "error": "Agent run is missing its child or parent session boundary",
            "error_code": "invalid_agent_boundary",
        })
    );
    assert_untouched(&fixture, &terminal, &before, &steps);
    fixture.teardown();
}

#[test]
fn a_run_on_another_machine_is_refused_as_not_ported() {
    let fixture = seeded();
    let before = stored_run(&fixture, RUN);
    let terminal = Arc::new(FakeTerminal::live());
    let (answer, steps) = end_on(&fixture, &terminal, ELSEWHERE, own_session(), &handoff());
    assert_eq!(
        answer,
        json!({
            "success": false,
            "error": "Ending an agent's own run on another machine is not ported yet",
            "error_code": "not_ported",
        })
    );
    assert_untouched(&fixture, &terminal, &before, &steps);
    fixture.teardown();
}

#[test]
fn a_run_without_a_managed_terminal_is_refused_as_not_ported() {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "running", None);
    let before = stored_run(&fixture, RUN);
    let terminal = Arc::new(FakeTerminal::live());
    let (answer, steps) = end(&fixture, &terminal, own_session());
    assert_eq!(
        answer,
        json!({
            "success": false,
            "error": "Ending an agent's own run without a managed terminal is not ported yet",
            "error_code": "not_ported",
        })
    );
    assert_untouched(&fixture, &terminal, &before, &steps);
    fixture.teardown();
}

#[test]
fn a_clean_end_stages_the_handoff_succeeds_and_releases_before_delivering() {
    let fixture = seeded();
    let terminal = Arc::new(FakeTerminal::live());
    let (answer, steps) = end(&fixture, &terminal, own_session());
    assert_eq!(answer["success"], json!(true), "{answer}");
    assert_eq!(handoff_rows(&fixture), [1, 1]);
    let staged = staged(&fixture);
    assert_eq!(
        answer,
        json!({
            "success": true,
            "run_id": RUN,
            "status": "success",
            "handoff_id": staged["handoff_id"],
        })
    );
    assert_eq!(without_id(staged), the_staged_handoff());
    let (_, result) = clean_exit(RUN);
    assert_eq!(
        steps,
        [
            released(RUN, TASK),
            handed_off(result, clean_message(RUN), "success"),
        ]
    );
    assert!(
        terminal.effects().contains(&"stop"),
        "{:?}",
        terminal.effects()
    );
    let run = stored_run(&fixture, RUN);
    assert_eq!(run["status"], json!("success"));
    assert_eq!(run["tool_calls_count"], json!(7));
    assert_eq!(run["turns_used"], json!(3));
    fixture.teardown();
}

#[test]
fn a_cancelled_call_still_ends_the_run() {
    let fixture = seeded();
    let terminal = Arc::new(FakeTerminal {
        stop_gate: Some((tokio::sync::Notify::new(), tokio::sync::Notify::new())),
        ..FakeTerminal::live()
    });
    runtime().block_on(async {
        let (entered, release) = terminal.stop_gate.as_ref().expect("test gate");
        let pool = fixture.armed_pool(CANDIDATE);
        let tail = Arc::new(Tail {
            observer: fixture.pool("gobby-gdaemon-self-end-observer"),
            run_id: RUN,
            steps: Mutex::new(Vec::new()),
            release_fails: false,
            admission_closed: false,
        });
        let execution = SelfEnd {
            pool: Arc::new(pool),
            terminal: terminal.clone(),
            delivery: tail.clone(),
            claims: tail.clone(),
            sessions: ignore_transitions(),
            machine_id: MACHINE,
            held_terminals: Vec::new(),
        };
        let (exit, _) = clean_exit(RUN);
        let facts = EndFacts {
            exit,
            close_details: None,
            counters: [7, 3],
            sandbox_violations: None,
        };
        let arguments = handoff();
        let jobs = SelfEndJobs::default();
        let mut request = Box::pin(end_agent_run(
            &jobs,
            execution,
            own_session(),
            &arguments,
            &facts,
        ));
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::select! {
                () = entered.notified() => {},
                result = &mut request => panic!("self-end returned before pane stop: {result}"),
            }
        })
        .await
        .expect("self-end reached pane stop");
        drop(request);
        release.notify_one();

        let committed = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let run = read_row(&tail.observer, RUN).await.expect("seeded run");
                if run["status"] == json!("success") {
                    break run;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("self-end must finish after the caller disconnects");
        jobs.drain_until(tokio::time::Instant::now() + Duration::from_secs(5))
            .await;
        assert_eq!(committed["tool_calls_count"], json!(7));
        assert!(!terminal.present.load(std::sync::atomic::Ordering::SeqCst));
    });
    assert_eq!(handoff_rows(&fixture), [1, 1]);
    assert_eq!(without_id(staged(&fixture)), the_staged_handoff());
    fixture.teardown();
}

/// The trusted run id alone names the run.
#[test]
fn a_trusted_run_ends_without_a_session() {
    let fixture = seeded();
    let terminal = Arc::new(FakeTerminal::live());
    let trusted = Caller {
        run_id: Some(RUN),
        session_id: None,
    };
    let (answer, _) = end(&fixture, &terminal, trusted);
    assert_eq!(answer["success"], json!(true), "{answer}");
    assert_eq!(stored_run(&fixture, RUN)["status"], json!("success"));
    fixture.teardown();
}

/// Python stages the handoff before it ends the run, so a retry reuses it, and an ended run
/// keeps the one staged for it.
#[test]
fn a_retry_reuses_the_handoff_and_answers_the_ended_run() {
    let fixture = seeded();
    let (first, _) = end(&fixture, &Arc::new(FakeTerminal::live()), own_session());
    let terminal = Arc::new(FakeTerminal::live());
    let (answer, steps) = end(&fixture, &terminal, own_session());
    assert_eq!(
        answer,
        failure(
            "agent run already terminal (status=success)",
            "already_terminal"
        )
    );
    assert_eq!(handoff_rows(&fixture), [1, 1]);
    assert_eq!(staged(&fixture)["handoff_id"], first["handoff_id"]);
    assert_eq!(terminal.effects(), Vec::<&str>::new());
    assert_eq!(steps, []);
    fixture.teardown();
}

#[test]
fn an_ended_run_keeps_its_staged_handoff_and_its_ending() {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "error", None);
    fixture.seed_terminal(RUN, "exited");
    let before = stored_run(&fixture, RUN);
    let terminal = Arc::new(FakeTerminal::live());
    let (answer, steps) = end(&fixture, &terminal, own_session());
    assert_eq!(
        answer,
        failure(
            "agent run already terminal (status=error)",
            "already_terminal"
        )
    );
    assert_eq!(without_id(staged(&fixture)), the_staged_handoff());
    assert_eq!(terminal.effects(), Vec::<&str>::new());
    assert_eq!(stored_run(&fixture, RUN), before);
    assert_eq!(steps, []);
    fixture.teardown();
}

/// `_validate_agent_end_target` in `src/gobby/sessions/handoff_records.py`.
#[test]
fn a_staged_handoff_for_another_parent_is_refused() {
    let fixture = seeded();
    fixture.change_binding(&format!(
        "UPDATE terminals SET agent_run_id = NULL WHERE id = '{}'",
        terminal_for(RUN)
    ));
    let (first, _) = end(&fixture, &Arc::new(FakeTerminal::live()), own_session());
    assert_eq!(first["success"], json!(false), "{first}");
    fixture.change_binding(&format!(
        "INSERT INTO sessions
           (id, external_id, machine_id, source, project_id, seq_num, status)
         VALUES ('{OTHER_PARENT}', 'self-end-other-parent', '{MACHINE}', 'codex',
                 '10000000-0000-0000-0000-000000000001', 3, 'active')"
    ));
    fixture.change_binding(&format!(
        "UPDATE agent_runs SET parent_session_id = '{OTHER_PARENT}' WHERE id = '{RUN}'"
    ));
    let before = stored_run(&fixture, RUN);
    let terminal = Arc::new(FakeTerminal::live());
    let (answer, steps) = end(&fixture, &terminal, own_session());
    assert_eq!(
        answer,
        failure(
            "agent-end handoff conflicts with the agent run boundary",
            "handoff_persistence_failed"
        )
    );
    assert_eq!(handoff_rows(&fixture), [1, 1]);
    assert_eq!(terminal.effects(), Vec::<&str>::new());
    assert_eq!(stored_run(&fixture, RUN), before);
    assert_eq!(steps, []);
    fixture.teardown();
}

/// `terminate_managed_runtime_async` in `src/gobby/agents/capture.py`: a kill the host fails
/// answers `kill_failed` with the host's failure, and the run is not ended.
#[test]
fn a_run_whose_host_fails_the_stop_is_not_ended() {
    let fixture = seeded();
    let terminal = Arc::new(FakeTerminal {
        stop: StopReply::Fails,
        ..FakeTerminal::live()
    });
    let (answer, steps) = end(&fixture, &terminal, own_session());
    assert_eq!(answer, failure(&host_failure().code, "kill_failed"));
    assert_eq!(handoff_rows(&fixture), [1, 1]);
    assert_eq!(without_id(staged(&fixture)), the_staged_handoff());
    assert!(
        terminal.effects().contains(&"stop"),
        "{:?}",
        terminal.effects()
    );
    let run = stored_run(&fixture, RUN);
    assert_eq!(run["status"], json!("running"));
    assert_eq!(steps, []);
    fixture.teardown();
}

/// A terminal that is not bound to the run is not stopped.
#[test]
fn a_terminal_of_another_run_is_not_stopped() {
    let fixture = seeded();
    fixture.change_binding(&format!(
        "UPDATE terminals SET agent_run_id = NULL WHERE id = '{}'",
        terminal_for(RUN)
    ));
    let terminal = Arc::new(FakeTerminal::live());
    let (answer, steps) = end(&fixture, &terminal, own_session());
    assert_eq!(answer, failure(CHANGED, "capture_conflict"));
    assert_staged_only(&fixture, &terminal, &steps);
    fixture.teardown();
}

fn waits_on_a_lock(url: &str, application: &str) -> bool {
    let mut client = connect_readwrite_without_grant(url).expect("observer connection");
    let started = std::time::Instant::now();
    while started.elapsed() < Duration::from_secs(3) {
        let waiting: i64 = client
            .query_one(
                "SELECT count(*) FROM pg_stat_activity
                 WHERE datname = current_database() AND application_name = $1
                   AND wait_event_type = 'Lock'",
                &[&application],
            )
            .expect("lock wait read")
            .get(0);
        if waiting > 0 {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

/// The run is read, then changed by a writer holding its row before the end locks it. The end
/// stages no handoff for the obsolete boundary, records no intent and asks nothing of the host
/// or the waiters.
#[test]
fn a_run_that_changes_before_it_is_locked_is_not_ended() {
    for change in [
        "started_at = to_timestamp(99)",
        "child_session_id = NULL",
        "terminal_id = NULL",
    ] {
        let fixture = seeded();
        let url = fixture.database.url().to_owned();
        let mut holder = connect_readwrite_without_grant(&url).expect("holder connection");
        let mut lock = holder.transaction().expect("holder transaction");
        lock.execute("SELECT 1 FROM agent_runs WHERE id = $1 FOR UPDATE", &[&RUN])
            .expect("hold the run row");
        let terminal = Arc::new(FakeTerminal::live());
        let (waited, (answer, steps)) = std::thread::scope(|scope| {
            let ending = scope.spawn(|| end(&fixture, &terminal, own_session()));
            let waited = waits_on_a_lock(&url, CANDIDATE);
            lock.execute(
                &format!("UPDATE agent_runs SET {change} WHERE id = $1"),
                &[&RUN],
            )
            .expect("change the run");
            lock.commit().expect("release the run row");
            (waited, ending.join().expect("end thread"))
        });
        assert!(waited, "{change}: the end never waited on the run row");
        assert_eq!(answer, failure(CHANGED, "capture_conflict"), "{change}");
        assert_eq!(handoff_rows(&fixture), [0, 0], "{change}");
        assert_eq!(terminal.effects(), Vec::<&str>::new(), "{change}");
        assert_eq!(
            stored_run(&fixture, RUN)["pending_terminal_action"],
            Value::Null,
            "{change}"
        );
        assert_eq!(steps, [], "{change}");
        fixture.teardown();
    }
}

fn set_attempt(fixture: &Fixture, attempt: i32) {
    fixture.change_binding(&format!(
        "UPDATE terminals SET attempt_generation = {attempt} WHERE id = '{}'",
        terminal_for(RUN)
    ));
}

#[test]
fn every_host_call_is_bound_to_the_locked_attempt() {
    let fixture = seeded();
    set_attempt(&fixture, ATTEMPT);
    let terminal = Arc::new(FakeTerminal::holding(ATTEMPT, None));
    let (answer, _) = end(&fixture, &terminal, own_session());
    assert_eq!(answer["success"], json!(true), "{answer}");
    let bound = Some(TerminalIncarnation {
        terminal_id: terminal_for(RUN),
        attempt_generation: ATTEMPT,
        host_epoch: Some("synthetic-epoch".into()),
    });
    let calls = terminal.calls();
    assert!(!calls.is_empty());
    assert!(calls.iter().all(|call| call.1 == bound), "{calls:?}");
    fixture.teardown();
}

/// The host already holds a newer attempt under the same terminal id, so the replacement is
/// neither captured nor stopped, and the run is neither ended nor delivered.
#[test]
fn a_replaced_attempt_is_neither_stopped_nor_ended() {
    let fixture = seeded();
    set_attempt(&fixture, ATTEMPT);
    let terminal = Arc::new(FakeTerminal::holding(ATTEMPT, Some(0)));
    let (answer, steps) = end(&fixture, &terminal, own_session());
    assert_eq!(answer, failure(CHANGED, "capture_conflict"));
    assert_eq!(terminal.effects(), Vec::<&str>::new());
    let run = stored_run(&fixture, RUN);
    assert_eq!(run["status"], json!("running"));
    assert_eq!(run["capture_id"], Value::Null);
    assert_eq!(steps, []);
    fixture.teardown();
}

/// Starts a new pending attempt on the run's terminal, as `bump_attempt_generation` in
/// `src/gobby/storage/terminal_settlement.py` does for a same-row retry.
fn retried_attempt() -> String {
    format!(
        "UPDATE terminals SET state = 'pending', attempt_generation = attempt_generation + 1,
             locator = NULL, locator_key = NULL, host_epoch = NULL
         WHERE id = '{}'",
        terminal_for(RUN)
    )
}

/// The run is still running, and its terminal is the pending replacement, not exited.
#[track_caller]
fn assert_replacement_kept(fixture: &Fixture, steps: &[TailStep]) {
    assert_eq!(stored_run(fixture, RUN)["status"], json!("running"));
    let terminal = fixture.stored(TERMINAL_ROW, terminal_for(RUN));
    assert_eq!(terminal["state"], json!("pending"));
    assert_eq!(terminal["attempt_generation"], json!(ATTEMPT + 1));
    assert_eq!(steps, []);
}

/// A retry that replaces the terminal's attempt after the host stopped the locked one is not
/// ended: the ending is bound to the locked incarnation, so the replacement is not exited.
#[test]
fn an_attempt_replaced_after_the_stop_is_not_ended() {
    let fixture = seeded();
    set_attempt(&fixture, ATTEMPT);
    let terminal = Arc::new(FakeTerminal::holding(ATTEMPT, None).meanwhile(
        &fixture,
        "stop",
        retried_attempt(),
    ));
    let (answer, steps) = end(&fixture, &terminal, own_session());
    assert_eq!(answer, failure(CHANGED, "capture_conflict"));
    assert_eq!(terminal.effects(), ["stop"]);
    assert_replacement_kept(&fixture, &steps);
    fixture.teardown();
}

/// With the terminal exited under the lock there is no host call, and an attempt that
/// replaces it before the ending is stored is still not exited by that ending.
#[test]
fn an_attempt_replaced_without_a_host_call_is_not_ended() {
    let fixture = seeded();
    set_attempt(&fixture, ATTEMPT);
    fixture.change_binding(&format!(
        "UPDATE terminals SET state = 'exited' WHERE id = '{}'",
        terminal_for(RUN)
    ));
    // The retry lands once the intent is stored, after the terminal was read under the lock.
    connect_readwrite_without_grant(fixture.database.url())
        .expect("retry connection")
        .batch_execute(&format!(
            "CREATE FUNCTION retry_attempt() RETURNS trigger LANGUAGE plpgsql AS
               $$ BEGIN {}; RETURN NULL; END $$;
             CREATE TRIGGER retry_attempt AFTER UPDATE ON agent_runs FOR EACH ROW
               WHEN (OLD.pending_terminal_action IS NULL
                     AND NEW.pending_terminal_action IS NOT NULL)
               EXECUTE FUNCTION retry_attempt();",
            retried_attempt()
        ))
        .expect("retry the attempt after the intent");
    let terminal = Arc::new(FakeTerminal::live());
    let (answer, steps) = end(&fixture, &terminal, own_session());
    assert_eq!(answer, failure(CHANGED, "capture_conflict"));
    assert!(terminal.calls().is_empty(), "{:?}", terminal.calls());
    assert_replacement_kept(&fixture, &steps);
    fixture.teardown();
}

/// Another writer that ends the run before this ending is stored keeps its ending: the call
/// answers that the run is already terminal, releases no claim and hands nothing off.
#[test]
fn a_run_another_writer_ends_first_is_not_handed_off() {
    let fixture = seeded();
    let terminal = Arc::new(FakeTerminal::live().meanwhile(
        &fixture,
        "present",
        format!("UPDATE agent_runs SET status = 'error' WHERE id = '{RUN}'"),
    ));
    terminal.leave();
    let (answer, steps) = end(&fixture, &terminal, own_session());
    assert_eq!(
        answer,
        failure(
            "agent run already terminal (status=error)",
            "already_terminal"
        )
    );
    assert_eq!(steps, []);
    assert_eq!(stored_run(&fixture, RUN)["status"], json!("error"));
    assert_eq!(
        fixture.stored(TERMINAL_ROW, terminal_for(RUN))["state"],
        json!("live")
    );
    fixture.teardown();
}

/// A handoff that storage refuses answers one public text, never the storage error, and
/// writes nothing.
#[test]
fn a_handoff_storage_cannot_keep_is_refused_without_its_error() {
    let fixture = seeded();
    connect_readwrite_without_grant(fixture.database.url())
        .expect("fault connection")
        .batch_execute(
            "CREATE FUNCTION refuse_handoff() RETURNS trigger LANGUAGE plpgsql AS
               $$ BEGIN RAISE EXCEPTION 'synthetic storage failure'; END $$;
             CREATE TRIGGER refuse_handoff BEFORE INSERT ON session_handoffs
               FOR EACH ROW EXECUTE FUNCTION refuse_handoff();",
        )
        .expect("make handoff storage fail");
    let before = stored_run(&fixture, RUN);
    let terminal = Arc::new(FakeTerminal::live());
    let (answer, steps) = end(&fixture, &terminal, own_session());
    assert_eq!(
        answer,
        failure(
            "agent-end handoff could not be stored",
            "handoff_persistence_failed"
        )
    );
    assert_untouched(&fixture, &terminal, &before, &steps);
    fixture.teardown();
}
