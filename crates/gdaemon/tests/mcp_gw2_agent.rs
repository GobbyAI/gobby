//! REST tool calls under real agent tokens through the full daemon: the cancel fence, the
//! session and project each effect lands in, the programmatic boundary, and a policy write
//! that lands after its call was answered.
//!
//! Every count is read from the worker's own log, which shows that Python is asked nothing on
//! the native mount, and from the fixture server, never from an answer alone.
#![cfg(unix)]

use std::time::{Duration, Instant};

use gobby_daemon::mcp::preflight::PREFLIGHT_TIMEOUT;
use serde_json::{Value, json};

use crate::common::gw2_harness::{
    AgentSession, GatewayHarness, HarnessOptions, POLICY_PROBE_BOOTSTRAP, RECORDING_SERVER,
    RECORDING_TOOL, SEED_PROJECT_ID, seed_project, seed_recording_server,
};
use crate::mcp_gw2_harness::create_rule;

/// Poll an observed fixture state until it is ready or its deadline expires.
pub(crate) fn poll_fixture<T>(
    deadline: Instant,
    mut observe: impl FnMut() -> Option<T>,
) -> Option<T> {
    loop {
        if let Some(value) = observe() {
            return Some(value);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return None;
        }
        std::thread::sleep(remaining.min(Duration::from_millis(50)));
    }
}

pub(crate) const CALL_PATH: &str = "/api/mcp/tools/call";
const CANCEL_PATH: &str = "/api/mcp/tools/cancel";
/// A second project row, which no caller in these cases belongs to.
pub(crate) const OTHER_PROJECT: &str = "4c000000-0000-4000-8000-0000000000b9";
/// The variable the synthetic rules count their passes in.
pub(crate) const MARKS: &str = "fixture_marks";
/// The variable the worker keeps a session's unresolved tool errors in.
pub(crate) const OPEN_ERRORS: &str = "open_tool_errors";
/// The text the counting rule matches in a payload.
const MARKED_PAYLOAD: &str = "count this pass";

type Headers = Vec<(&'static str, String)>;

/// A harness with the recording server, on the native mount or the all-Proxy one.
fn recording_harness(native_mount: bool) -> GatewayHarness {
    GatewayHarness::start(HarnessOptions {
        configure: Some(Box::new(|context| {
            seed_recording_server(context)?;
            seed_project(context, OTHER_PROJECT, "fixture-other")
        })),
        backend_script: Some(POLICY_PROBE_BOOTSTRAP),
        native_mount,
        connect_fixture: false,
    })
}

/// Where the worker's log and the recording server's calls stood before a request.
pub(crate) struct Mark {
    log: usize,
    handled: usize,
}

/// What one request made the daemon do.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Counts {
    /// Caller-context requests that reached Python, the ones it refuses included.
    asked: usize,
    /// Caller contexts the compatibility endpoint resolved.
    contexts: usize,
    /// Before-phase policy ops.
    ops: usize,
    /// Calls that reached the compatibility endpoint, the ones it refuses included.
    sends: usize,
    /// External calls Python's client manager made.
    dispatches: usize,
    /// Calls the tool itself received.
    handled: usize,
}

pub(crate) const NOTHING: Counts = Counts {
    asked: 0,
    contexts: 0,
    ops: 0,
    sends: 0,
    dispatches: 0,
    handled: 0,
};

impl Counts {
    pub(crate) fn with_policy_passes(mut self, passes: usize) -> Self {
        self.ops = passes;
        self
    }

    /// One admitted call. The native mount decides and sends it without Python, and the
    /// all-Proxy mount sends it through Python's client manager.
    fn admitted(native_mount: bool) -> Self {
        Self {
            dispatches: usize::from(!native_mount),
            handled: 1,
            ..NOTHING
        }
    }
}

pub(crate) fn mark(harness: &GatewayHarness) -> Mark {
    Mark {
        log: harness.policy_log().len(),
        handled: harness.recorded_calls().len(),
    }
}

/// The records of kind `event` since `mark`, without the after phase's.
pub(crate) fn events(harness: &GatewayHarness, mark: &Mark, event: &str) -> Vec<Value> {
    harness.policy_log()[mark.log..]
        .iter()
        .filter(|record| record["event"] == event && record["phase"] != "after")
        .cloned()
        .collect()
}

/// What the one request since `mark` made the daemon do. The endpoint derives a project once
/// for a context, before the op answers, and once for a call, after it.
pub(crate) fn counts(harness: &GatewayHarness, mark: &Mark) -> Counts {
    let log = harness.policy_log();
    let records = &log[mark.log..];
    let decided = records
        .iter()
        .position(|record| record["event"] == "op_reply" && record["phase"] == "before")
        .unwrap_or(records.len());
    Counts {
        asked: events(harness, mark, "context_request").len(),
        contexts: records[..decided]
            .iter()
            .filter(|record| record["event"] == "endpoint_project")
            .count(),
        ops: events(harness, mark, "op").len(),
        sends: events(harness, mark, "call_request").len(),
        dispatches: events(harness, mark, "dispatch").len(),
        handled: harness.recorded_calls().len() - mark.handled,
    }
}

/// Every session variable row and every stored result: the state a refused call leaves alone.
pub(crate) fn stored_state(harness: &GatewayHarness) -> Vec<String> {
    harness
        .query(
            "SELECT concat_ws(' ', session_id, variables, updated_at) FROM session_variables
             UNION ALL
             SELECT concat_ws(' ', id, project_id, session_id) FROM tool_results
             ORDER BY 1",
            &[],
        )
        .iter()
        .map(|row| row.get(0))
        .collect()
}

/// The sessions that have a variable row.
pub(crate) fn sessions_with_variables(harness: &GatewayHarness) -> Vec<String> {
    harness
        .query(
            "SELECT session_id::text FROM session_variables ORDER BY 1",
            &[],
        )
        .iter()
        .map(|row| row.get(0))
        .collect()
}

/// The body that calls the recording tool with `payload` through the call route.
fn call_body(payload: &str) -> Value {
    json!({
        "server_name": RECORDING_SERVER,
        "tool_name": RECORDING_TOOL,
        "arguments": {"payload": payload},
    })
}

/// `headers` with `name` set to `value`.
pub(crate) fn with(mut headers: Headers, name: &'static str, value: &str) -> Headers {
    headers.retain(|(held, _)| *held != name);
    headers.push((name, value.to_owned()));
    headers
}

pub(crate) fn post(
    harness: &GatewayHarness,
    path: &str,
    headers: &[(&'static str, String)],
    body: &Value,
) -> (u16, Value) {
    let (status, text) = harness.post_with(path, headers, body);
    let answer = serde_json::from_str(&text)
        .unwrap_or_else(|error| panic!("POST {path} answered {status} {text:?}: {error}"));
    (status, answer)
}

/// `agent`'s call of the recording tool with `payload` under `call_id`.
pub(crate) fn call(
    harness: &GatewayHarness,
    agent: &AgentSession,
    call_id: &str,
    payload: &str,
) -> (u16, Value) {
    let headers = with(agent.headers(), "x-gobby-call-id", call_id);
    post(harness, CALL_PATH, &headers, &call_body(payload))
}

/// `agent`'s cancel of `call_id`.
pub(crate) fn cancel(
    harness: &GatewayHarness,
    agent: &AgentSession,
    call_id: &str,
) -> (u16, Value) {
    post(
        harness,
        CANCEL_PATH,
        &agent.headers(),
        &json!({"call_id": call_id}),
    )
}

/// Asserts that a call answered the recording tool's own result for `payload`.
pub(crate) fn assert_completed(answered: &(u16, Value), payload: &str) {
    let (status, answer) = answered;
    assert_eq!(*status, 200, "the call answered {answer}");
    assert_eq!(
        (
            &answer["success"],
            &answer["result"]["content"][0]["text"],
            &answer["result"]["isError"],
        ),
        (&json!(true), &json!(payload), &json!(false)),
        "the call answered {answer}"
    );
}

/// Asserts that a call was refused by the rule named `rule`.
pub(crate) fn assert_blocked(answered: &(u16, Value), rule: &str) {
    let (status, answer) = answered;
    assert_eq!(*status, 200, "the call answered {answer}");
    assert_eq!(
        (&answer["success"], &answer["error_code"]),
        (&json!(false), &json!("TOOL_BLOCKED")),
        "the call answered {answer}"
    );
    assert!(
        answer["error"]
            .as_str()
            .is_some_and(|error| error.contains(&format!("[{rule}]"))),
        "{rule} refused the call: {answer}"
    );
}

/// A payload whose result is over the offload threshold: a call that ran with it leaves a
/// stored result.
pub(crate) fn large_payload() -> String {
    "stored-row ".repeat(2_000)
}

/// A large payload the counting rule matches: a call that ran with it leaves a session
/// variable too.
fn traced_payload() -> String {
    format!("{MARKED_PAYLOAD} {}", large_payload())
}

/// The project and session of every stored result, oldest first.
pub(crate) fn stored_results(harness: &GatewayHarness) -> Vec<(String, Option<String>)> {
    harness
        .query(
            "SELECT project_id::text, session_id::text FROM tool_results ORDER BY created_at",
            &[],
        )
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect()
}

/// Asserts that a call under `headers` with a large result stores it once, in the seed project
/// and in `session`.
fn assert_stored_as(harness: &GatewayHarness, headers: &Headers, session: &str) {
    let stored = stored_results(harness).len();
    let (status, answer) = post(harness, CALL_PATH, headers, &call_body(&large_payload()));
    let shown: String = answer.to_string().chars().take(400).collect();
    assert_eq!(
        (status, &answer["success"]),
        (200, &json!(true)),
        "the large call answered {shown}"
    );
    assert_eq!(
        stored_results(harness)[stored..],
        [(SEED_PROJECT_ID.to_owned(), Some(session.to_owned()))],
        "the one result the large call stored"
    );
}

/// Creates the rule that counts in [`MARKS`] each before pass over [`MARKED_PAYLOAD`]. A rule's
/// `tool_input` holds the called tool's own arguments.
fn create_counting_rule(harness: &GatewayHarness) {
    create_rule(
        harness,
        "fixture-count-passes",
        json!({
            "event": "before_tool",
            "when": format!("'{MARKED_PAYLOAD}' in tool_input.get('payload', '')"),
            "effects": [{
                "type": "set_variable",
                "variable": MARKS,
                "value": format!("variables.get('{MARKS}', 0) + 1"),
            }],
        }),
    );
}

// ---------------------------------------------------------------------------------------
// The cancel fence.

/// Runs `agent`'s call of the recording tool under `call_id` with the tool held once it has
/// received the call, runs `while_held`, releases the tool, and answers both. `while_held` is
/// given a check of whether the call has ended.
fn while_running<T>(
    harness: &GatewayHarness,
    agent: &AgentSession,
    call_id: &str,
    payload: &str,
    while_held: impl FnOnce(&dyn Fn() -> bool) -> T,
) -> ((u16, Value), T) {
    let handled = harness.recorded_calls().len();
    std::thread::scope(|scope| {
        // Dropped before the scope joins the call, on a failed assertion too.
        let held = harness.hold_recording_tool();
        let running = scope.spawn(|| call(harness, agent, call_id, payload));
        while harness.recorded_calls().len() == handled {
            assert!(
                !running.is_finished(),
                "the call ended before its tool received it: {:?}",
                running.join()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        let seen = while_held(&|| running.is_finished());
        drop(held);
        (running.join().expect("the call answers"), seen)
    })
}

#[test]
fn an_agents_cancel_before_its_call_answers_cancelled_and_sends_nothing() {
    let harness = recording_harness(true);
    create_counting_rule(&harness);
    let agent = harness.agent_session(SEED_PROJECT_ID);

    let before = mark(&harness);
    let state = stored_state(&harness);
    assert_eq!(
        cancel(&harness, &agent, "cancelled-first"),
        (200, json!({"cancelled": true})),
        "the cancel of an id the session has not used"
    );
    assert_eq!(
        call(&harness, &agent, "cancelled-first", &traced_payload()),
        (
            200,
            json!({
                "success": false,
                "error": "Tool call was cancelled before it ran",
                "error_code": "CANCELLED",
                "server_name": RECORDING_SERVER,
                "tool_name": RECORDING_TOOL,
                "fallback_suggestions": [],
            })
        ),
        "the call whose id is already cancelled"
    );
    assert_eq!(counts(&harness, &before), NOTHING);
    assert_eq!(stored_state(&harness), state);

    let before = mark(&harness);
    assert_completed(
        &call(&harness, &agent, "never-cancelled", "a fresh id"),
        "a fresh id",
    );
    assert_eq!(counts(&harness, &before), Counts::admitted(true));
    assert_stored_as(&harness, &agent.headers(), &agent.session_id);
    harness.teardown();
}

/// The cancel reaches the running call: it answers while its tool is still held.
#[test]
fn an_agents_cancel_of_its_running_call_answers_true_and_the_call_answers_cancelled() {
    let harness = recording_harness(true);
    let agent = harness.agent_session(SEED_PROJECT_ID);
    let before = mark(&harness);
    let (called, cancelled) = while_running(&harness, &agent, "running", "runs on", |ended| {
        let cancelled = cancel(&harness, &agent, "running");
        poll_fixture(Instant::now() + Duration::from_secs(10), || {
            ended().then_some(())
        })
        .expect("the cancelled call answers while its tool is held");
        cancelled
    });
    assert_eq!(cancelled, (200, json!({"cancelled": true})));
    assert_eq!(
        called,
        (
            200,
            json!({
                "success": false,
                "error": "External MCP call was cancelled",
                "error_code": "CANCELLED",
                "server_name": RECORDING_SERVER,
                "tool_name": RECORDING_TOOL,
                "fallback_suggestions": [],
            })
        ),
        "the cancelled call"
    );
    assert_eq!(counts(&harness, &before), Counts::admitted(true));
    harness.teardown();
}

#[test]
fn another_agents_cancel_never_reaches_the_callers_own_ids() {
    let harness = recording_harness(true);
    let agent = harness.agent_session(SEED_PROJECT_ID);
    let other = harness.agent_session(SEED_PROJECT_ID);

    // Before the call: the id is unknown in the canceller's namespace and is cancelled there.
    let before = mark(&harness);
    assert_eq!(
        cancel(&harness, &other, "cancelled-elsewhere"),
        (200, json!({"cancelled": true}))
    );
    assert_completed(
        &call(&harness, &agent, "cancelled-elsewhere", "before the call"),
        "before the call",
    );
    assert_eq!(counts(&harness, &before), Counts::admitted(true));

    // While the call runs, with an id no one has cancelled.
    let before = mark(&harness);
    let (called, cancelled) = while_running(
        &harness,
        &agent,
        "running-elsewhere",
        "during the call",
        |ended| {
            let cancelled = cancel(&harness, &other, "running-elsewhere");
            assert!(!ended(), "the held call is still running");
            cancelled
        },
    );
    assert_eq!(cancelled, (200, json!({"cancelled": true})));
    assert_completed(&called, "during the call");
    assert_eq!(counts(&harness, &before), Counts::admitted(true));
    assert_stored_as(&harness, &agent.headers(), &agent.session_id);
    harness.teardown();
}

// ---------------------------------------------------------------------------------------
// The session and project each effect lands in, on both mounts.

#[test]
fn a_cleared_panes_call_runs_as_its_runs_successor_session() {
    for native_mount in [true, false] {
        let harness = recording_harness(native_mount);
        create_counting_rule(&harness);
        let agent = harness.agent_session(SEED_PROJECT_ID);
        let successor = harness.clear(&agent);

        let before = mark(&harness);
        let called = call(&harness, &agent, "after-clear", MARKED_PAYLOAD);
        assert_eq!(called.0, 200, "the call answered {}", called.1);
        // Before the answer: a refused pass answers 200 too, and shows as a missing dispatch.
        assert_eq!(
            counts(&harness, &before),
            Counts::admitted(native_mount),
            "native mount: {native_mount}: the call answered {}",
            called.1
        );
        assert_completed(&called, MARKED_PAYLOAD);
        assert_eq!(
            harness.stored_variable(&successor, MARKS),
            Some(json!(1)),
            "the rule wrote once, on the successor (native mount: {native_mount})"
        );
        assert_eq!(
            sessions_with_variables(&harness),
            [successor.as_str()],
            "no other session has a row (native mount: {native_mount})"
        );
        assert_stored_as(&harness, &agent.headers(), &successor);
        harness.teardown();
    }
}

#[test]
fn a_token_naming_another_session_or_project_is_refused_with_no_effect() {
    let mut answers = Vec::new();
    for native_mount in [true, false] {
        let harness = recording_harness(native_mount);
        create_counting_rule(&harness);
        let agent = harness.agent_session(SEED_PROJECT_ID);
        let other = harness.agent_session(SEED_PROJECT_ID);
        let mut target_project = with(agent.headers(), "x-gobby-project-id", OTHER_PROJECT);
        target_project.retain(|(name, _)| *name != "x-gobby-caller-project-id");
        let cases = [
            (
                "another agent's session",
                with(agent.headers(), "x-gobby-session-id", &other.session_id),
            ),
            (
                "another caller project",
                with(agent.headers(), "x-gobby-caller-project-id", OTHER_PROJECT),
            ),
            ("another target project", target_project),
        ];
        let state = stored_state(&harness);
        let request = call_body(&traced_payload());
        for (case, headers) in cases {
            let before = mark(&harness);
            let (status, body) = harness.post_with(CALL_PATH, &headers, &request);
            assert_eq!(
                (status, serde_json::from_str::<Value>(&body).ok()),
                (
                    401,
                    Some(json!({"error": "Request rejected", "code": "identity_mismatch"}))
                ),
                "{case} (native mount: {native_mount}) answered {body}"
            );
            assert_eq!(
                counts(&harness, &before),
                NOTHING,
                "{case} (native mount: {native_mount})"
            );
            answers.push((native_mount, case, body));
        }
        assert_eq!(
            stored_state(&harness),
            state,
            "no refused call wrote (native mount: {native_mount})"
        );
        harness.teardown();
    }
    let on = |mount: bool| -> Vec<_> {
        answers
            .iter()
            .filter(|(native_mount, ..)| *native_mount == mount)
            .map(|(_, case, body)| (case, body))
            .collect()
    };
    assert_eq!(on(true), on(false), "both mounts answer the same bytes");
}

/// A project named in the body and in the arguments is not the caller's: the call is decided,
/// dispatched and stored in the agent's own project, and only the tool sees the other one.
#[test]
fn a_foreign_project_in_a_call_moves_no_effect_out_of_the_agents_project() {
    let payload = traced_payload();
    for native_mount in [true, false] {
        let harness = recording_harness(native_mount);
        create_counting_rule(&harness);
        let agent = harness.agent_session(SEED_PROJECT_ID);
        let mut body = call_body(&payload);
        body["project_id"] = json!(OTHER_PROJECT);
        body["arguments"]["project_id"] = json!(OTHER_PROJECT);

        let before = mark(&harness);
        let (status, answer) = post(&harness, CALL_PATH, &agent.headers(), &body);
        let shown: String = answer.to_string().chars().take(400).collect();
        assert_eq!(
            (status, &answer["success"]),
            (200, &json!(true)),
            "native mount: {native_mount}: {shown}"
        );
        assert_eq!(
            counts(&harness, &before),
            Counts::admitted(native_mount),
            "native mount: {native_mount}"
        );
        assert_eq!(
            harness.recorded_calls()[before.handled..],
            [json!({"payload": payload, "project_id": OTHER_PROJECT})],
            "the tool received the named project as its own input"
        );
        // Only Python's own dispatch records the lookup. The stored row's project proves the
        // dispatch project on both mounts.
        if !native_mount {
            let looked_up: Vec<Value> = events(&harness, &before, "resolved_project")
                .iter()
                .map(|record| record["project_id"].clone())
                .collect();
            assert_eq!(
                looked_up,
                [json!(SEED_PROJECT_ID)],
                "the project the server was looked up in"
            );
        }
        assert_eq!(
            stored_results(&harness),
            [(SEED_PROJECT_ID.to_owned(), Some(agent.session_id.clone()))],
            "the stored result is the agent's (native mount: {native_mount})"
        );
        // The schema leases are variables of the session, so this covers them too.
        assert_eq!(
            sessions_with_variables(&harness),
            [agent.session_id.as_str()],
            "only the agent's session has a row (native mount: {native_mount})"
        );
        assert_eq!(
            harness.stored_variable(&agent.session_id, MARKS),
            Some(json!(1)),
            "the rule wrote once, on the agent's session (native mount: {native_mount})"
        );
        harness.teardown();
    }
}

/// A break-glass caller has no session a policy could be evaluated for: a rule that refuses its
/// payload never runs, and the call writes no session variable. Its large result is stored
/// alike on both mounts, for no session.
#[test]
fn a_break_glass_call_runs_with_no_policy_pass_and_writes_no_session_state() {
    const REFUSED: &str = "refused by any pass";
    let mut stored = Vec::new();
    for native_mount in [true, false] {
        let harness = recording_harness(native_mount);
        create_rule(
            &harness,
            "fixture-refuse-break-glass",
            json!({
                "event": "before_tool",
                "when": format!("'{REFUSED}' in tool_input.get('payload', '')"),
                "effects": [{"type": "block", "reason": "A pass ran"}],
            }),
        );
        // The rule refuses an agent's call, so a pass over the break-glass call would show.
        let agent = harness.agent_session(SEED_PROJECT_ID);
        assert_blocked(
            &call(&harness, &agent, "refused", REFUSED),
            "fixture-refuse-break-glass",
        );

        let headers: Headers = vec![("x-gobby-break-glass", harness.break_glass())];
        let payload = format!("{REFUSED} {}", large_payload());
        let variables = sessions_with_variables(&harness);
        let before = mark(&harness);
        let (status, answer) = post(&harness, CALL_PATH, &headers, &call_body(&payload));
        let shown: String = answer.to_string().chars().take(400).collect();
        assert_eq!(
            (status, &answer["success"]),
            (200, &json!(true)),
            "native mount: {native_mount}: {shown}"
        );
        assert_eq!(
            counts(&harness, &before),
            Counts::admitted(native_mount),
            "native mount: {native_mount}"
        );
        assert_eq!(
            sessions_with_variables(&harness),
            variables,
            "no session got a row (native mount: {native_mount})"
        );
        stored.push(stored_results(&harness));
        harness.teardown();
    }
    println!("stored for the break-glass call, native mount first: {stored:?}");
    assert_eq!(stored[0], stored[1], "both mounts store the same");
    assert!(
        stored[0].iter().all(|(_, session)| session.is_none()),
        "no stored result names a session: {stored:?}"
    );
}

// ---------------------------------------------------------------------------------------
// The programmatic boundary.

/// An agent's CLI-internal call skips the discovery rules only. An unmarked call and a
/// wrapper's call meet them, the wrapper's even when it also claims to be CLI-internal.
#[test]
fn an_agents_cli_internal_call_exempts_only_the_guarded_schema_gate() {
    const GATE: &str = "fixture-schema-gate";
    const OTHER_RULE: &str = "fixture-refuse-payload";
    const REFUSED_PAYLOAD: &str = "refused by another rule";
    // What Python's rule engine records of a block in the caller's own session
    // (`workflows/engine/evaluation.py` and `workflows/engine/blocked_tool_recovery.py`).
    const BLOCK_RECORD: [&str; 7] = [
        "_last_blocked_tool",
        "_last_blocked_rule_name",
        "_last_blocked_reason",
        "_last_blocked_recovery_conditions",
        "_last_blocked_batch_counted",
        "_block_reasons_shown",
        "consecutive_tool_blocks",
    ];
    for native_mount in [true, false] {
        let harness = recording_harness(native_mount);
        create_rule(
            &harness,
            GATE,
            json!({
                "event": "before_tool",
                "when": format!(
                    "event.metadata.get('_cli_internal_request') is not True and \
                     tool_input.get('server_name') == '{RECORDING_SERVER}' and \
                     '{RECORDING_SERVER}:{RECORDING_TOOL}' not in \
                     variables.get('unlocked_tools', [])"
                ),
                "effects": [{"type": "block", "reason": "Fetch the schema first"}],
            }),
        );
        create_rule(
            &harness,
            OTHER_RULE,
            json!({
                "event": "before_tool",
                "when": format!("tool_input.get('payload') == '{REFUSED_PAYLOAD}'"),
                "effects": [{"type": "block", "reason": "Refused by the payload rule"}],
            }),
        );
        let per_tool = format!("/api/mcp/{RECORDING_SERVER}/tools/{RECORDING_TOOL}");
        for path in [CALL_PATH, per_tool.as_str()] {
            let agent = harness.agent_session(SEED_PROJECT_ID);
            let body = |payload: &str| {
                if path == CALL_PATH {
                    call_body(payload)
                } else {
                    json!({"payload": payload})
                }
            };
            let internal = with(agent.headers(), "x-gobby-cli-internal", "1");
            let wrapper = |headers| with(headers, "x-gobby-mcp-wrapper-protocol-version", "1");
            let case = format!("{path} (native mount: {native_mount})");

            let before = mark(&harness);
            assert_completed(
                &post(&harness, path, &internal, &body("from the CLI")),
                "from the CLI",
            );
            assert_eq!(
                counts(&harness, &before),
                Counts::admitted(native_mount),
                "{case}"
            );
            let leases = harness
                .query(
                    "SELECT 1 FROM session_variables
                     WHERE session_id = $1::text::uuid AND variables->'unlocked_tools' IS NOT NULL",
                    &[&agent.session_id],
                )
                .len();
            assert_eq!(leases, 0, "the call took no schema lease: {case}");
            // The per-tool route keeps a CLI-internal caller's large result whole.
            if path == CALL_PATH {
                assert_stored_as(&harness, &internal, &agent.session_id);
            }

            // The agent's variables without the block record, and every other row and result.
            let unrecorded = || -> (Value, Vec<String>) {
                let rows = harness.query(
                    "SELECT variables::text FROM session_variables
                     WHERE session_id = $1::text::uuid",
                    &[&agent.session_id],
                );
                let mut variables: Value =
                    serde_json::from_str(rows[0].get(0)).expect("the variables are JSON");
                variables
                    .as_object_mut()
                    .expect("the variables are an object")
                    .retain(|key, _| !BLOCK_RECORD.contains(&key.as_str()));
                let mut others = stored_state(&harness);
                others.retain(|row| !row.starts_with(&agent.session_id));
                (variables, others)
            };
            for (headers, payload, rule) in [
                (internal.clone(), REFUSED_PAYLOAD, OTHER_RULE),
                (agent.headers(), "unmarked", GATE),
                (wrapper(agent.headers()), "from a wrapper", GATE),
                (wrapper(internal), "from a wrapper as the CLI", GATE),
            ] {
                let before = mark(&harness);
                let state = unrecorded();
                assert_blocked(&post(&harness, path, &headers, &body(payload)), rule);
                assert_eq!(counts(&harness, &before), NOTHING, "{payload}: {case}");
                assert_eq!(
                    harness.stored_variable(&agent.session_id, "_last_blocked_rule_name"),
                    Some(json!(rule)),
                    "the block is recorded: {payload}: {case}"
                );
                assert_eq!(
                    unrecorded(),
                    state,
                    "the blocked call wrote its block record only: {payload}: {case}"
                );
            }
        }
        harness.teardown();
    }
}

// ---------------------------------------------------------------------------------------
// A policy write that lands after its call was answered.

/// A pass is held at its write by a lock on the session's own row past the gateway's deadline.
/// The call answers that no policy could be evaluated and runs nothing. The pass gives the
/// rule's write up, and the failed call is recorded in the same row after the answer. Once the
/// row is released that record is the only effect.
#[test]
fn a_pass_held_past_the_deadline_records_its_failure_once_and_the_call_runs_nothing() {
    let harness = recording_harness(true);
    create_counting_rule(&harness);
    let agent = harness.agent_session(SEED_PROJECT_ID);
    let session = agent.session_id.as_str();
    let leases = json!(["fixture-other:leased_tool"]);
    harness.execute(
        "INSERT INTO session_variables (session_id, variables)
         VALUES ($1::text::uuid, $2::text::jsonb)",
        &[&session, &json!({"unlocked_tools": leases}).to_string()],
    );
    let row = || -> (Value, String) {
        let rows = harness.query(
            "SELECT variables::text, updated_at::text FROM session_variables
             WHERE session_id = $1::text::uuid",
            &[&session],
        );
        let variables = serde_json::from_str(rows[0].get(0)).expect("the variables are JSON");
        (variables, rows[0].get(1))
    };
    // A call the rule does not match settles what any pass writes on a session's first call, so
    // the held call changes the row only by its rule's write or by its failure's record.
    assert_completed(
        &call(&harness, &agent, "settling", "settle the session"),
        "settle the session",
    );
    let settled = row();

    let mut connection = harness.connect();
    let mut holder = connection.transaction().expect("begin the holder");
    holder
        .query_one(
            "SELECT 1 FROM session_variables WHERE session_id = $1::text::uuid FOR UPDATE",
            &[&session],
        )
        .expect("lock the session's variable row");
    let holder_pid: i32 = holder
        .query_one("SELECT pg_backend_pid()", &[])
        .expect("the holder's backend")
        .get(0);
    let write_waits = || -> bool {
        !harness
            .query(
                "SELECT 1 FROM pg_stat_activity
                 WHERE wait_event_type = 'Lock' AND $1 = ANY (pg_blocking_pids(pid))",
                &[&holder_pid],
            )
            .is_empty()
    };

    let before = mark(&harness);
    let sent = Instant::now();
    let answered = std::thread::scope(|scope| {
        let called = scope.spawn(|| call(&harness, &agent, "held-write", &traced_payload()));
        poll_fixture(sent + PREFLIGHT_TIMEOUT, || {
            let waits = write_waits();
            assert!(
                waits || !called.is_finished(),
                "the call ended before its write waited"
            );
            waits.then_some(())
        })
        .expect("the held write starts waiting before the deadline");
        called.join().expect("the held call answers")
    });
    let waited = sent.elapsed();
    assert_eq!(
        answered,
        (
            200,
            json!({"success": false, "error": "policy evaluation unavailable"})
        ),
        "the call answers at the gateway's deadline"
    );
    assert!(
        waited >= PREFLIGHT_TIMEOUT,
        "the call answered after {waited:?}, before the deadline"
    );
    assert_eq!(counts(&harness, &before), NOTHING, "at the deadline");
    assert_eq!(row(), settled, "no write is committed");

    holder.rollback().expect("release the row");
    let recorded = poll_fixture(Instant::now() + Duration::from_secs(5), || {
        harness.stored_variable(session, OPEN_ERRORS)
    })
    .expect("the failed call was never recorded");
    // A second record of the same call would raise the count.
    let failures: Vec<(&Value, &Value)> = recorded
        .as_array()
        .into_iter()
        .flatten()
        .map(|failure| (&failure["tool"], &failure["count"]))
        .collect();
    assert_eq!(
        failures,
        [(
            &json!(format!("{RECORDING_SERVER}/{RECORDING_TOOL}")),
            &json!(1)
        )],
        "the failed call was recorded exactly once"
    );
    assert_eq!(
        recorded[0]["error"],
        json!("policy evaluation unavailable"),
        "the record is the evaluation's failure: {recorded}"
    );
    let released = row();
    assert_ne!(released.1, settled.1, "the write moved the row's timestamp");
    let mut expected = settled.0;
    expected[OPEN_ERRORS] = recorded;
    assert_eq!(
        &released.0, &expected,
        "the record is the row's only change, and the rule's write never landed"
    );
    assert_eq!(
        harness.stored_variable(session, "unlocked_tools"),
        Some(leases),
        "the session's schema leases are unchanged"
    );
    assert_eq!(counts(&harness, &before), NOTHING, "after the late write");

    // A whole later call, in a session of its own, gives a late send or write of the first one
    // time to show.
    let other = harness.agent_session(SEED_PROJECT_ID);
    assert_completed(
        &call(&harness, &other, "after-release", "after the release"),
        "after the release",
    );
    assert_eq!(
        harness.recorded_calls()[before.handled..],
        [json!({"payload": "after the release"})],
        "the tool received the later call only"
    );
    assert_eq!(
        counts(&harness, &before),
        Counts::admitted(true),
        "the later call is the only one"
    );
    assert_eq!(row(), released, "no second write reached the row");
    assert!(
        harness.query("SELECT 1 FROM tool_results", &[]).is_empty(),
        "no result was stored"
    );
    harness.teardown();
}
