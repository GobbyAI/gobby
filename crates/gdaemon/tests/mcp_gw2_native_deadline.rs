use super::*;
use gobby_test_support::full_daemon::FullDaemonError;
use std::slice::from_ref;

const FAILURE: &str = "Workflow evaluation failed: SeamUnavailable";
const CLIENT_BOUND: Duration = Duration::from_secs(30);
const HELD_WRITE: i64 = 27_147;
const WRITERS: &str = "hooks.pre_dispatch_error_writers";
const CAPACITY: &str = "hooks.pre_dispatch_error_queue_capacity";
const DEADLINE_MS: &str = "hooks.pre_dispatch_error_deadline_ms";

fn configured_native_harness(
    settings: Vec<(&'static str, Value)>,
) -> Result<GatewayHarness, FullDaemonError> {
    GatewayHarness::try_start_with_native_tools(
        HarnessOptions {
            configure: Some(Box::new(move |context| {
                let mut admin =
                    gobby_core::postgres::connect_readwrite_without_grant(context.database_url)
                        .map_err(|error| error.to_string())?;
                for (key, value) in settings {
                    let value = value.to_string();
                    admin
                        .execute(
                            "INSERT INTO config_store (key, value) VALUES ($1, $2)
                         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
                            &[&key, &value],
                        )
                        .map_err(|error| error.to_string())?;
                }
                seed_project(context, OTHER_PROJECT, "fixture-other")
            })),
            backend_script: Some(POLICY_PROBE_BOOTSTRAP),
            native_mount: true,
            connect_fixture: false,
        },
        &[
            &format!("{TASKS}:{GET_TASK}"),
            &format!("{OPS}:{GET_FILES}"),
        ],
    )
}

fn target_key() -> String {
    let data = serde_json::Map::from_iter([("tool_name".to_owned(), json!(GET_TASK))]);
    let arguments = serde_json::Map::from_iter([("task_id".to_owned(), json!(TASK_REF))]);
    gobby_workflows::evidence::tool_errors::extract_target_key(&data, &arguments)
}

fn session_variables(harness: &GatewayHarness, session: &str) -> Value {
    let rows = harness.query(
        "SELECT variables::text FROM session_variables WHERE session_id = $1::text::uuid",
        &[&session],
    );
    rows.first().map_or(Value::Null, |row| {
        serde_json::from_str(row.get(0)).expect("fixture variables are JSON")
    })
}

fn refuse_policy_merge(harness: &GatewayHarness, delay: Duration) {
    // Refuse only the synthetic rule's variable merge. The independent failure record can commit.
    harness
        .connect()
        .batch_execute(&format!(
            "CREATE OR REPLACE FUNCTION fixture_refuse_policy_merge() RETURNS trigger LANGUAGE plpgsql AS $$
                 BEGIN PERFORM pg_sleep({}); RAISE EXCEPTION 'fixture policy merge failed'; END;
             $$;
             DROP TRIGGER IF EXISTS fixture_refuse_policy_merge ON session_variables;
             CREATE TRIGGER fixture_refuse_policy_merge BEFORE INSERT OR UPDATE ON session_variables
               FOR EACH ROW WHEN (NEW.variables ? '{MARKS}')
               EXECUTE FUNCTION fixture_refuse_policy_merge();",
            delay.as_secs_f64(),
        ))
        .expect("install the isolated policy-merge fault");
}

fn hold_failure_writes(harness: &GatewayHarness) -> postgres::Client {
    let mut connection = harness.connect();
    connection
        .batch_execute(&format!(
            "CREATE FUNCTION fixture_hold_failure_record() RETURNS trigger LANGUAGE plpgsql AS $$
                 BEGIN PERFORM pg_advisory_xact_lock({HELD_WRITE}::bigint); RETURN NEW; END;
             $$;
             CREATE TRIGGER fixture_hold_failure_record BEFORE INSERT OR UPDATE ON session_variables
               FOR EACH ROW WHEN (NEW.variables ? '{OPEN_ERRORS}')
               EXECUTE FUNCTION fixture_hold_failure_record();",
        ))
        .expect("only the failure-record writer waits on the advisory lock");
    connection
}

fn versioned_failure_call(
    harness: &GatewayHarness,
    agent: &AgentSession,
    deadline: Instant,
) -> (u16, String) {
    versioned_failure_call_as(harness, agent.headers(), deadline)
}

fn versioned_failure_call_as(
    harness: &GatewayHarness,
    headers: Vec<(&'static str, String)>,
    deadline: Instant,
) -> (u16, String) {
    let headers = with(headers, "x-gobby-mcp-wrapper-protocol-version", "1");
    let call_id = uuid::Uuid::new_v4().to_string();
    let headers = with(headers, "x-gobby-call-id", &call_id);
    harness.post_with_deadline(
        &format!("/api/mcp/{TASKS}/tools/{GET_TASK}"),
        &headers,
        &json!({"task_id": TASK_REF}),
        Some(deadline),
    )
}

/// Whether `state` shows while every call in `calls` is still open. It looks until the state
/// shows or a call answers, so the daemon's own deadline ends the watch and no fixture clock
/// does. The calls are read after the state: open then means open when the state showed.
fn seen_while_open<T>(
    calls: &[std::thread::ScopedJoinHandle<'_, T>],
    mut state: impl FnMut() -> bool,
) -> bool {
    loop {
        let seen = state();
        if calls.iter().any(|call| call.is_finished()) {
            return false;
        }
        if seen {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn ordinary_failure_wire() -> (u16, String) {
    (
        200,
        json!({
            "success": false, "error": FAILURE, "error_code": "TOOL_BLOCKED",
            "server_name": TASKS, "tool_name": GET_TASK,
        })
        .to_string(),
    )
}

#[test]
fn invalid_queue_capacity_refuses_native_start_and_names_the_key() -> anyhow::Result<()> {
    assert_native_start_refuses_queue_capacity(json!(4_097), "4097")?;
    Ok(())
}

#[test]
fn noninteger_queue_capacity_refuses_native_start_and_omits_input() -> anyhow::Result<()> {
    const SUBMITTED: &str = "fixture-noninteger-queue-capacity";
    assert_native_start_refuses_queue_capacity(json!(SUBMITTED), SUBMITTED)?;
    Ok(())
}

fn assert_native_start_refuses_queue_capacity(value: Value, submitted: &str) -> anyhow::Result<()> {
    match configured_native_harness(vec![(CAPACITY, value)]) {
        Err(FullDaemonError::FailedStart {
            reason,
            teardown: None,
            ..
        }) => {
            let diagnostic = format!("Invalid Native pre-dispatch writer setting {CAPACITY}");
            anyhow::ensure!(
                reason.lines().any(|line| line.contains(&diagnostic)),
                "startup omits the fixed diagnostic for the configuration key"
            );
            anyhow::ensure!(
                !reason.lines().any(|line| line.contains(submitted)),
                "startup diagnostic exposes the submitted queue capacity"
            );
            Ok(())
        }
        Err(error) => Err(anyhow::anyhow!(
            "invalid capacity must refuse startup after successful fixture setup: {error}"
        )),
        Ok(harness) => {
            harness.teardown();
            anyhow::bail!("invalid queue capacity reached Native readiness");
        }
    }
}

#[test]
fn cap_loss_returns_the_same_wire_as_the_preserved_pending_job() {
    let harness = configured_native_harness(vec![(WRITERS, json!(1)), (CAPACITY, json!(1))])
        .expect("valid writer settings start the daemon");
    seed_tasks(&harness);
    create_counting_rule(&harness);
    let agents: Vec<_> = (0..3)
        .map(|_| harness.agent_session(SEED_PROJECT_ID))
        .collect();
    for agent in &agents {
        assert_files(&post(
            &harness,
            CALL_PATH,
            &agent.headers(),
            &call_body(OPS, GET_FILES, TASK),
        ));
    }
    refuse_policy_merge(&harness, Duration::ZERO);
    let mut connection = hold_failure_writes(&harness);
    let mut holder = connection
        .transaction()
        .expect("begin the writer lock holder");
    holder
        .query_one("SELECT pg_advisory_xact_lock($1)", &[&HELD_WRITE])
        .expect("hold the writer");
    let holder_pid = backend_pid(&mut holder);

    let (active_parked, pending_audited, cap_answered, pending_wire, cap_wire) =
        std::thread::scope(|scope| {
            let start = Instant::now();
            let gateway = &harness;
            let call = move |agent: &AgentSession| {
                versioned_failure_call(gateway, agent, start + CLIENT_BOUND)
            };
            let active_agent = &agents[0];
            let active = scope.spawn(move || call(active_agent));
            let active_parked = seen_while_open(from_ref(&active), || {
                blocked_by(&harness, holder_pid).len() == 1
            });

            let pending_agent = &agents[1];
            let pending = scope.spawn(move || call(pending_agent));
            let pending_audited = seen_while_open(from_ref(&pending), || {
                let audit = harness.query(
                    "SELECT 1 FROM workflow_audit_log WHERE session_id = $1::text::uuid
                 AND rule_id = 'proxy-evaluation-failure'",
                    &[&agents[1].session_id],
                );
                !audit.is_empty()
            });
            let cap_agent = &agents[2];
            let cap = scope.spawn(move || call(cap_agent));
            let cap_answered = seen_while_open(from_ref(&pending), || cap.is_finished());
            holder
                .rollback()
                .expect("release the active and pending records");
            assert_eq!(
                active.join().expect("active call answered"),
                ordinary_failure_wire()
            );
            (
                active_parked,
                pending_audited,
                cap_answered,
                pending.join().expect("pending call answered"),
                cap.join().expect("cap call answered"),
            )
        });
    assert_eq!(
        (active_parked, pending_audited, cap_answered),
        (true, true, true)
    );
    assert_eq!(cap_wire, pending_wire);
    assert_eq!(cap_wire, ordinary_failure_wire());
    let pending = session_variables(&harness, &agents[1].session_id);
    assert_eq!(pending[OPEN_ERRORS][0]["count"], json!(1));
    assert!(
        session_variables(&harness, &agents[2].session_id)
            .get(OPEN_ERRORS)
            .is_none()
    );
    harness.teardown();
}

#[test]
fn held_writer_expiry_preserves_the_ordinary_failure_wire() {
    let harness = configured_native_harness(vec![(DEADLINE_MS, json!(1_000))])
        .expect("valid deadline starts the daemon");
    seed_tasks(&harness);
    create_counting_rule(&harness);
    let agent = harness.agent_session(SEED_PROJECT_ID);
    assert_files(&post(
        &harness,
        CALL_PATH,
        &agent.headers(),
        &call_body(OPS, GET_FILES, TASK),
    ));
    refuse_policy_merge(&harness, Duration::ZERO);
    let mut connection = hold_failure_writes(&harness);
    let mut holder = connection
        .transaction()
        .expect("begin the writer lock holder");
    holder
        .query_one("SELECT pg_advisory_xact_lock($1)", &[&HELD_WRITE])
        .expect("hold the writer");
    let holder_pid = backend_pid(&mut holder);

    let present = std::thread::scope(|scope| {
        let sent = Instant::now();
        let gateway = &harness;
        let caller_agent = &agent;
        let caller =
            scope.spawn(move || versioned_failure_call(gateway, caller_agent, sent + CLIENT_BOUND));
        let waiting = seen_while_open(from_ref(&caller), || {
            !blocked_by(&harness, holder_pid).is_empty()
        });
        assert_eq!(
            caller
                .join()
                .expect("expiry answers while the writer stays held"),
            ordinary_failure_wire()
        );
        waiting
    });
    assert!(present, "the record waits on the held lock");
    assert!(
        blocked_by(&harness, holder_pid).is_empty(),
        "expiry ended the database lock wait"
    );
    holder.rollback().expect("release the test lock");
    assert!(
        session_variables(&harness, &agent.session_id)
            .get(OPEN_ERRORS)
            .is_none()
    );
    harness.teardown();
}

#[test]
fn ordinary_native_failure_records_the_error_before_returning_its_original_answer() {
    let harness = native_harness();
    seed_tasks(&harness);
    create_counting_rule(&harness);
    let agent = harness.agent_session(SEED_PROJECT_ID);
    let session = agent.session_id.as_str();
    assert_files(&post(
        &harness,
        CALL_PATH,
        &agent.headers(),
        &call_body(OPS, GET_FILES, TASK),
    ));

    refuse_policy_merge(&harness, Duration::ZERO);
    let start = before_with_hits(&harness, None);
    assert_eq!(
        versioned_failure_call(&harness, &agent, Instant::now() + CLIENT_BOUND),
        ordinary_failure_wire(),
    );
    assert_did(
        &harness,
        &start,
        &Counts::blocked(true).with_policy_passes(0),
        &[],
        "an ordinary failed Native evaluation",
    );

    let audit = harness.query(
        "SELECT rule_id, step, tool_name, condition, reason FROM workflow_audit_log
         WHERE session_id = $1::text::uuid AND result = 'block' ORDER BY id",
        &[&session],
    );
    assert_eq!(audit.len(), 1);
    assert_eq!(audit[0].get::<_, &str>(0), "proxy-evaluation-failure");
    assert_eq!(audit[0].get::<_, &str>(1), "-");
    assert_eq!(audit[0].get::<_, &str>(2), format!("{TASKS}:{GET_TASK}"));
    assert_eq!(audit[0].get::<_, &str>(3), "-");
    assert_eq!(audit[0].get::<_, &str>(4), FAILURE);

    let variables = session_variables(&harness, session);
    assert!(
        variables.get(MARKS).is_none(),
        "the failed merge rolled back"
    );
    let errors = variables[OPEN_ERRORS]
        .as_array()
        .expect("the write is visible on return");
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0]["count"], json!(1));
    assert_eq!(errors[0]["tool"], json!(format!("{TASKS}/{GET_TASK}")));
    assert_eq!(errors[0]["target_key"], json!(target_key()));
    harness.teardown();
}

#[test]
fn versioned_ordinary_failure_keeps_its_reply_when_the_writer_is_stalled_at_cutoff() {
    let harness = native_harness();
    seed_tasks(&harness);
    create_counting_rule(&harness);
    let agent = harness.agent_session(SEED_PROJECT_ID);
    let session = agent.session_id.as_str();
    assert_files(&post(
        &harness,
        CALL_PATH,
        &agent.headers(),
        &call_body(OPS, GET_FILES, TASK),
    ));
    refuse_policy_merge(&harness, Duration::from_millis(25_500));
    let mut connection = hold_failure_writes(&harness);
    let mut holder = connection
        .transaction()
        .expect("begin the writer lock holder");
    holder
        .query_one("SELECT pg_advisory_xact_lock($1)", &[&HELD_WRITE])
        .expect("hold the writer");
    let holder_pid = backend_pid(&mut holder);

    let start = before_with_hits(&harness, None);
    let deadline = Instant::now() + CLIENT_BOUND;
    let (answer, writer_waited) = std::thread::scope(|scope| {
        let caller = scope.spawn(|| versioned_failure_call(&harness, &agent, deadline));
        let waited = poll_fixture(deadline, || {
            if !blocked_by(&harness, holder_pid).is_empty() {
                Some(true)
            } else {
                caller.is_finished().then_some(false)
            }
        });
        (
            caller
                .join()
                .expect("the versioned HTTP call answers before its client bound"),
            waited == Some(true),
        )
    });
    assert_eq!(answer, ordinary_failure_wire());
    assert!(
        writer_waited,
        "the computed failure reached the held writer"
    );
    assert!(
        session_variables(&harness, session)
            .get(OPEN_ERRORS)
            .is_none()
    );
    assert_did(
        &harness,
        &start,
        &Counts::blocked(true).with_policy_passes(0),
        &[],
        "the cutoff returns the ordinary failure",
    );

    holder.rollback().expect("let the detached job finish");
    let recorded = poll_fixture(deadline + Duration::from_secs(5), || {
        let variables = session_variables(&harness, session);
        variables.get(OPEN_ERRORS).is_some().then_some(variables)
    })
    .expect("the original job completes after the response");
    let errors = recorded[OPEN_ERRORS].as_array().expect("open-error array");
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0]["count"], json!(1));
    assert_eq!(errors[0]["target_key"], json!(target_key()));
    harness.teardown();
}

#[test]
fn fifth_and_sixth_native_failure_each_record_once_after_four_parked_writers() {
    let harness = native_harness();
    seed_tasks(&harness);
    create_counting_rule(&harness);
    let agents: Vec<_> = (0..6)
        .map(|_| harness.agent_session(SEED_PROJECT_ID))
        .collect();
    for agent in &agents {
        assert_files(&post(
            &harness,
            CALL_PATH,
            &agent.headers(),
            &call_body(OPS, GET_FILES, TASK),
        ));
    }
    refuse_policy_merge(&harness, Duration::ZERO);
    let mut connection = hold_failure_writes(&harness);
    let mut holder = connection
        .transaction()
        .expect("begin the writer lock holder");
    holder
        .query_one("SELECT pg_advisory_xact_lock($1)", &[&HELD_WRITE])
        .expect("hold the writer with a checkout");
    let holder_pid = backend_pid(&mut holder);
    let parked_writers = || {
        harness.query(
            "SELECT count(DISTINCT pid) FROM pg_locks
             WHERE NOT granted AND $1 = ANY (pg_blocking_pids(pid))",
            &[&holder_pid],
        )[0]
        .get::<_, i64>(0)
    };

    let start = before_with_hits(&harness, None);
    let observed = std::thread::scope(|scope| {
        let send = |agent: &AgentSession| {
            let start = Instant::now();
            let wire = versioned_failure_call(&harness, agent, start + CLIENT_BOUND);
            assert!(
                start.elapsed() <= CLIENT_BOUND,
                "reply exceeds its client budget"
            );
            wire
        };
        let mut calls: Vec<_> = agents[..4]
            .iter()
            .map(|agent| scope.spawn(move || send(agent)))
            .collect();
        let parked = seen_while_open(&calls, || parked_writers() == 1);

        calls.extend(
            agents[4..]
                .iter()
                .map(|agent| scope.spawn(move || send(agent))),
        );
        let audited = seen_while_open(&calls, || {
            let total = harness.query(
                "SELECT count(*) FROM workflow_audit_log WHERE rule_id = 'proxy-evaluation-failure'",
                &[],
            )[0].get::<_, i64>(0);
            total == 6 && parked_writers() == 1
        });
        holder
            .rollback()
            .expect("release the writer checkout and let all six jobs settle");
        for call in calls {
            assert_eq!(
                call.join().expect("caller receives an answer"),
                ordinary_failure_wire()
            );
        }
        (parked, audited)
    });
    assert_eq!(
        observed,
        (true, true),
        "one writer holds a checkout while all six failures are audited"
    );
    for agent in &agents {
        let variables = session_variables(&harness, &agent.session_id);
        let errors = variables[OPEN_ERRORS]
            .as_array()
            .expect("accepted failure recorded");
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0]["count"], json!(1));
        assert_eq!(errors[0]["target_key"], json!(target_key()));
    }
    assert_did(
        &harness,
        &start,
        &crate::mcp_gw2_agent::SIX_CALLER_CONTEXTS,
        &[],
        "the burst has no Native dispatch",
    );
    harness.teardown();
}

#[test]
fn admitted_native_deadline_records_one_failure_without_dispatch() {
    let harness = native_harness();
    seed_tasks(&harness);
    create_counting_rule(&harness);
    let agent = harness.agent_session(SEED_PROJECT_ID);
    let session = agent.session_id.as_str();
    let leases = json!(["fixture-other:leased_tool"]);
    harness.execute(
        "INSERT INTO session_variables (session_id, variables) VALUES ($1::text::uuid, $2::text::jsonb)",
        &[&session, &json!({"unlocked_tools": leases}).to_string()],
    );
    let headers = with(agent.headers(), "x-gobby-call-id", "native-settling");
    assert_files(&post(
        &harness,
        CALL_PATH,
        &headers,
        &call_body(OPS, GET_FILES, TASK),
    ));
    let settled = session_variables(&harness, session);

    let mut connection = harness.connect();
    let mut holder = connection.transaction().expect("begin the row holder");
    holder
        .query_one(
            "SELECT 1 FROM session_variables WHERE session_id = $1::text::uuid FOR UPDATE",
            &[&session],
        )
        .expect("hold the caller's variable row");
    let holder_pid = backend_pid(&mut holder);
    let start = before_with_hits(&harness, None);
    let sent = Instant::now();
    let answer = std::thread::scope(|scope| {
        let caller = scope.spawn(|| {
            harness.post_with(
                CALL_PATH,
                &with(agent.headers(), "x-gobby-call-id", "native-held"),
                &call_body(TASKS, GET_TASK, TASK_REF),
            )
        });
        poll_fixture(sent + PREFLIGHT_TIMEOUT, || {
            (!blocked_by(&harness, holder_pid).is_empty()).then_some(())
        })
        .expect("the admitted Native evaluation waits on the row holder");
        caller.join().expect("the held Native call answers")
    });
    assert_eq!(
        answer,
        (
            200,
            json!({"success": false, "error": "policy evaluation unavailable"}).to_string(),
        ),
    );
    assert!(sent.elapsed() >= PREFLIGHT_TIMEOUT);
    let context_only = Counts::blocked(true).with_policy_passes(0);
    assert_did(
        &harness,
        &start,
        &context_only,
        &[],
        "at the Native deadline",
    );
    assert_eq!(session_variables(&harness, session), settled);

    holder.rollback().expect("release the variable row");
    let recorded = poll_fixture(Instant::now() + Duration::from_secs(7), || {
        let variables = session_variables(&harness, session);
        variables.get(OPEN_ERRORS).is_some().then_some(variables)
    })
    .expect("the Native deadline leaves an unresolved error for the verified caller");
    let errors = recorded[OPEN_ERRORS].as_array().expect("open-error array");
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0]["tool"], json!(format!("{TASKS}/{GET_TASK}")));
    assert_eq!(errors[0]["count"], json!(1));
    assert_eq!(errors[0]["target_key"], json!(target_key()));
    let mut expected = settled;
    expected[OPEN_ERRORS] = recorded[OPEN_ERRORS].clone();
    assert_eq!(recorded, expected, "the policy writes rolled back");
    assert_did(
        &harness,
        &start,
        &context_only,
        &[],
        "after recording the failure",
    );

    let other = harness.agent_session(SEED_PROJECT_ID);
    assert_read(&call(
        &harness,
        &other,
        "native-after-held",
        (TASKS, GET_TASK),
    ));
    assert_eq!(
        metrics(&harness)[start.metrics..],
        [run(GET_TASK, &other.session_id)]
    );
    assert_eq!(session_variables(&harness, session), recorded);
    harness.teardown();
}

#[test]
fn missing_failure_record_keeps_a_synthetic_block_eligible() {
    const RULE: &str = "fixture-require-recovery-evidence";
    let harness = native_harness();
    seed_tasks(&harness);
    let missing = harness.agent_session(SEED_PROJECT_ID);
    let recorded = harness.agent_session(SEED_PROJECT_ID);
    let variables = json!({
        OPEN_ERRORS: [{
            "tool": format!("{TASKS}/{GET_TASK}"),
            "target_key": target_key(),
            "error": "Fixture evaluation failed",
            "count": 1,
            "first_at": "2026-01-01T00:00:00+00:00",
            "last_at": "2026-01-01T00:00:00+00:00",
        }]
    });
    harness.execute(
        "INSERT INTO session_variables (session_id, variables) VALUES ($1::text::uuid, $2::text::jsonb)",
        &[&recorded.session_id, &variables.to_string()],
    );
    create_rule(
        &harness,
        RULE,
        json!({
            "event": "before_tool",
            "when": format!(
                "not has_open_tool_error('{TASKS}/{GET_TASK}', {{'task_id': '{TASK_REF}'}})"
            ),
            "effects": [{"type": "block", "reason": "Fixture evidence is missing"}],
        }),
    );

    let start = before_with_hits(&harness, None);
    assert_blocked(
        &call(&harness, &missing, "record-missing", (TASKS, GET_TASK)),
        RULE,
    );
    assert!(
        session_variables(&harness, &missing.session_id)
            .get(OPEN_ERRORS)
            .is_none()
    );
    assert_did(
        &harness,
        &start,
        &Counts::blocked(true).with_policy_passes(0),
        &[],
        "the missing record does not lift the block",
    );

    assert_read(&call(
        &harness,
        &recorded,
        "record-present",
        (TASKS, GET_TASK),
    ));
    assert_eq!(
        metrics(&harness)[start.metrics..],
        [run(GET_TASK, &recorded.session_id)]
    );
    harness.teardown();
}

/// The lineage a cleared pane's call is made under: its run's recorded successor, or that
/// lineage with one term broken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lineage {
    Live,
    ForeignPair,
    OtherMachine,
    FinishedRun,
    Unlinked,
}

/// How many sessions hold a recorded tool error.
fn sessions_with_open_errors(harness: &GatewayHarness) -> i64 {
    harness.query(
        "SELECT count(*) FROM session_variables WHERE variables ? $1",
        &[&OPEN_ERRORS],
    )[0]
    .get(0)
}

/// #27171 gate 3, the R3-3 fence row (FAIL at RED for the live successor). A cleared pane's
/// Native call that fails before dispatch is recorded inside the rule failure fence, on its
/// run's recorded successor, as the original session's would be. Each broken lineage term (a
/// foreign pair, the successor on another machine, a finished run, a successor that does not
/// name the run) records nothing. `ordinary_native_failure_records_the_error_before_returning_its_original_answer`
/// is the control for the row's own token.
#[test]
fn a_run_successors_pre_dispatch_failure_is_recorded_only_for_the_live_runs_recorded_successor() {
    let mut recorded = Vec::new();
    // The live case runs last so that every broken term is checked before its detail fails.
    for lineage in [
        Lineage::ForeignPair,
        Lineage::OtherMachine,
        Lineage::FinishedRun,
        Lineage::Unlinked,
        Lineage::Live,
    ] {
        let harness = native_harness();
        seed_tasks(&harness);
        create_counting_rule(&harness);
        let agent = harness.agent_session(SEED_PROJECT_ID);
        assert_files(&post(
            &harness,
            CALL_PATH,
            &agent.headers(),
            &call_body(OPS, GET_FILES, TASK),
        ));
        let mut headers = agent.headers();
        let successor = match lineage {
            Lineage::OtherMachine => clear_onto_another_machine(&harness, &agent),
            _ => harness.clear(&agent),
        };
        match lineage {
            Lineage::ForeignPair => {
                let other = harness.agent_session(SEED_PROJECT_ID);
                headers = with(headers, "x-gobby-session-id", &other.session_id);
            }
            Lineage::FinishedRun => {
                harness.execute(
                    "UPDATE agent_runs SET status = 'completed'
                     WHERE child_session_id = $1::text::uuid",
                    &[&successor],
                );
            }
            Lineage::Unlinked => {
                harness.execute(
                    "UPDATE sessions SET agent_run_id = NULL WHERE id = $1::text::uuid",
                    &[&successor],
                );
            }
            Lineage::Live | Lineage::OtherMachine => {}
        }
        let before = sessions_with_open_errors(&harness);

        refuse_policy_merge(&harness, Duration::ZERO);
        let answer = versioned_failure_call_as(&harness, headers, Instant::now() + CLIENT_BOUND);
        if sessions_with_open_errors(&harness) > before {
            recorded.push(lineage);
        }
        if lineage == Lineage::Live {
            assert_eq!(answer, ordinary_failure_wire(), "the successor's answer");
            let errors = session_variables(&harness, &successor)[OPEN_ERRORS].clone();
            let errors = errors.as_array().map_or(&[][..], Vec::as_slice);
            assert_eq!(errors.len(), 1, "one error on the successor: {errors:?}");
            assert_eq!(errors[0]["count"], json!(1));
            assert_eq!(errors[0]["tool"], json!(format!("{TASKS}/{GET_TASK}")));
            assert_eq!(errors[0]["target_key"], json!(target_key()));
        }
        harness.teardown();
    }
    assert_eq!(
        recorded,
        [Lineage::Live],
        "only the live run's recorded successor records the failure"
    );
}
