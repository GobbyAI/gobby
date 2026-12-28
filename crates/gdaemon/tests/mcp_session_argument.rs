//! A short `session_id` tool argument reaches a Native tool as the session's UUID, on the MCP
//! entry and on both REST call routes, as Python's `_call_tool_impl` rewrites it with
//! `try_resolve_session_field` before the rules and the argument check
//! (`src/gobby/mcp_proxy/services/tool_execution.py:345-351`).
//!
//! - `#N` and `N` take the call's effective project; `<project>#N` takes the named project; an
//!   eight-digit number that prefixes exactly one session id names that session, and otherwise
//!   the numbered session.
//! - The policy, the argument check and the real handlers see the UUID; the completion record
//!   keeps the caller's value.
//! - A full UUID, a prefix with letters, an external id, a non-string and a reference that
//!   resolves to nothing stay as written, as does every argument of a Proxy-selected call.
//! - A failed or expired lookup leaves the value as written, holds no connection, and leaves the
//!   policy's own clock unset.
//!
//! A run that cannot reach the isolated test hub fails.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{HeaderName, HeaderValue, Method, Request};
use gobby_core::api_key_format;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_daemon::mcp::dispatch::{
    CallContext, CanonicalCall, PolicyError, PolicyOutcome, PreDispatch,
};
use gobby_daemon::mcp::session_argument::{rewrite, rewrite_until};
use gobby_test_support::database::RunDatabase;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use http_body_util::BodyExt;
use serde_json::{Map, Value, json};

use crate::common::gw2_harness::{
    GatewayHarness, HarnessOptions, POLICY_PROBE_BOOTSTRAP, SEED_MACHINE_ID, SEED_PROJECT_ID,
};
use crate::common::rest_fixture::{
    Ctx, DISPATCH_PROJECT, Ep, Fixture, Hub, NATIVE, OTHER_PROJECT, REMOTE, SESSION_TOOL,
    UUID_TOOL, UUID_TOOL_SESSION, ticketed,
};
use crate::fixture_database::migrated_database;
use crate::mcp_gw2_agent::{CALL_PATH, post};
use crate::mcp_gw2_harness::create_rule;
use crate::mcp_intercept::{CALLER_PROJECT, CALLER_SESSION, SESSION};

const USER: &str = "4e000000-0000-4000-8000-000000000001";
const MACHINE: &str = "4e000000-0000-4000-8000-000000000002";
/// Session 7 of the caller's project, external id [`C7_EXTERNAL`].
const C7: &str = UUID_TOOL_SESSION;
const C7_EXTERNAL: &str = "external-c7";
/// Session 7 of the other project.
const O7: &str = "4e000000-0000-4000-8000-000000000e07";
const OTHER_NAME: &str = "fixture-other";
/// [`PREFIXED`] prefixes exactly one id, [`PREFIX_ONE`]'s; the caller's project also numbers a
/// session [`PREFIXED`].
const PREFIXED: &str = "87654321";
const PREFIX_ONE: &str = "87654321-0000-4000-8000-0000000000a1";
const NUMBERED_ONE: &str = "4e000000-0000-4000-8000-0000000000a2";
/// [`TWICE`] prefixes two ids; the caller's project numbers [`NUMBERED_TWO`] [`TWICE`].
const TWICE: &str = "76543210";
const TWIN_A: &str = "76543210-0000-4000-8000-0000000000b1";
const TWIN_B: &str = "76543210-0000-4000-8000-0000000000b2";
const NUMBERED_TWO: &str = "4e000000-0000-4000-8000-0000000000b3";
/// A soft-deleted project and its session 1.
const GONE: &str = "4e000000-0000-4000-8000-0000000000f0";
const GONE_NAME: &str = "fixture-gone";
const GONE_ONE: &str = "4e000000-0000-4000-8000-0000000000f1";

/// The fixed line a failed lookup logs.
const LOOKUP_FAILED: &str = "session_id argument lookup failed; value kept";
const UNIT_APPLICATION: &str = "gobby-gdaemon-session-argument-test";

const WRAPPER: &str = "x-gobby-mcp-wrapper-protocol-version";
const HOST: &str = "127.0.0.1:60887";
const ORIGIN: &str = "http://localhost:5173";
const PROTOCOL: &str = "2025-06-18";
const PEER: &str = "127.0.0.1:4000";

/// The statements that seed the user, the machine, the gone project and every session.
/// The fixture projects are seeded already.
fn seed_statements(with_projects: bool) -> Vec<String> {
    let mut statements = vec![
        format!(
            "INSERT INTO users (id, email, name, password_hash) \
             VALUES ('{USER}', 'session-argument@example.test', 'Synthetic', 'synthetic')"
        ),
        format!(
            "INSERT INTO machines (id, hostname, owner_user_id) \
             VALUES ('{MACHINE}', 'synthetic-host', '{USER}')"
        ),
    ];
    if with_projects {
        statements.push(format!(
            "INSERT INTO projects (id, name) VALUES ('{CALLER_PROJECT}', 'fixture-caller'), \
             ('{OTHER_PROJECT}', '{OTHER_NAME}')"
        ));
    }
    statements.push(format!(
        "INSERT INTO projects (id, name, deleted_at) VALUES ('{GONE}', '{GONE_NAME}', now())"
    ));
    let sessions = [
        (CALLER_SESSION, "external-caller", CALLER_PROJECT, "1"),
        (C7, C7_EXTERNAL, CALLER_PROJECT, "7"),
        (O7, "external-o7", OTHER_PROJECT, "7"),
        (PREFIX_ONE, "external-prefix-one", OTHER_PROJECT, "2"),
        (
            NUMBERED_ONE,
            "external-numbered-one",
            CALLER_PROJECT,
            PREFIXED,
        ),
        (TWIN_A, "external-twin-a", OTHER_PROJECT, "3"),
        (TWIN_B, "external-twin-b", OTHER_PROJECT, "4"),
        (NUMBERED_TWO, "external-numbered-two", CALLER_PROJECT, TWICE),
        (GONE_ONE, "external-gone-one", GONE, "1"),
    ];
    for (id, external, project, seq) in sessions {
        statements.push(format!(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num) \
             VALUES ('{id}', '{external}', '{MACHINE}', 'codex', '{project}', {seq})"
        ));
    }
    statements
}

fn seed_hub(hub: &Hub) {
    for statement in seed_statements(false) {
        hub.rows(&statement);
    }
}

// ---------------------------------------------------------------------------------------
// Requests on the fixture's front door.

/// The REST call route or the per-tool route.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Route {
    Call,
    PerTool,
}

/// How a REST call is sent: marked, so it runs the policy pass, or unmarked from an API key,
/// so it runs none.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Mark {
    Wrapped,
    Unmarked,
}

type Reply = (u16, Value);

pub(crate) fn request(target: &str, headers: &[(&str, String)], body: &Value) -> Request<Body> {
    let bytes = body.to_string().into_bytes();
    let mut request = Request::builder()
        .method(Method::POST)
        .uri(target)
        .body(Body::from(bytes.clone()))
        .expect("a request");
    let map = request.headers_mut();
    for (name, value) in headers {
        map.append(
            HeaderName::from_bytes(name.as_bytes()).expect("a header name"),
            HeaderValue::from_str(value).expect("a header value"),
        );
    }
    map.insert("content-length", HeaderValue::from(bytes.len()));
    request
}

pub(crate) async fn send(fixture: &Fixture, request: Request<Body>) -> Reply {
    let peer: SocketAddr = PEER.parse().expect("a fixture peer");
    let response = tokio::time::timeout(
        Duration::from_secs(60),
        fixture.door.handle(request, peer, false),
    )
    .await
    .expect("the door answers within a minute");
    let status = response.status().as_u16();
    let bytes = response
        .into_body()
        .collect()
        .await
        .map(|body| body.to_bytes())
        .unwrap_or_default();
    let body = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    (status, body)
}

pub(crate) fn api_key() -> (&'static str, String) {
    (
        "authorization",
        format!("Bearer {}", api_key_format::generate()),
    )
}

/// Scripts the caller context of the next REST call with `project` as its project.
fn scope(fixture: &Fixture, project: &str) {
    fixture.context(Ctx::Raw(
        Duration::ZERO,
        200,
        json!({
            "compat": 1, "session_id": CALLER_SESSION, "project_id": project,
            "dispatch_project_id": project,
        }),
    ));
}

/// A REST call of `server:tool` with `arguments` on `route`, scoped to `project`.
pub(crate) async fn rest(
    fixture: &Fixture,
    route: Route,
    mark: Mark,
    (server, tool): (&str, &str),
    arguments: Value,
    project: &str,
) -> Reply {
    scope(fixture, project);
    let (target, body) = match route {
        Route::Call => (
            "/api/mcp/tools/call".to_owned(),
            json!({"server_name": server, "tool_name": tool, "arguments": arguments}),
        ),
        Route::PerTool => (format!("/api/mcp/{server}/tools/{tool}"), arguments),
    };
    let mut headers = vec![
        ("host", HOST.to_owned()),
        ("content-type", "application/json".to_owned()),
        api_key(),
    ];
    if mark == Mark::Wrapped {
        headers.push((WRAPPER, "1".to_owned()));
    }
    send(fixture, request(&target, &headers, &body)).await
}

/// A `/mcp` `call_tool` of `server:tool` with `arguments`, from the seeded caller session in
/// the project the call names.
pub(crate) async fn mcp(
    fixture: &Fixture,
    (server, tool): (&str, &str),
    arguments: Value,
    project: &str,
) -> Reply {
    let arguments = json!({
        "server_name": server, "tool_name": tool, "arguments": arguments,
        "session_id": CALLER_SESSION, "project_id": project,
    });
    mcp_tool(fixture, "call_tool", arguments).await
}

/// A `/mcp` call of the gateway tool `name`.
pub(crate) async fn mcp_tool(fixture: &Fixture, name: &str, arguments: Value) -> Reply {
    assert!(fixture.open_mcp_entry(), "the /mcp entry is held");
    let body = json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": name, "arguments": arguments},
    });
    let headers = [
        ("host", HOST.to_owned()),
        ("origin", ORIGIN.to_owned()),
        ("accept", "application/json, text/event-stream".to_owned()),
        ("content-type", "application/json".to_owned()),
        ("mcp-session-id", SESSION.to_owned()),
        ("mcp-protocol-version", PROTOCOL.to_owned()),
        api_key(),
    ];
    send(fixture, request("/mcp", &headers, &body)).await
}

/// Where a call enters: the MCP entry, or a REST route sent marked or unmarked.
#[derive(Clone, Copy, Debug)]
enum Entry {
    Mcp,
    Rest(Route, Mark),
}

/// The entries that run the policy pass.
const PASSED: [Entry; 3] = [
    Entry::Mcp,
    Entry::Rest(Route::Call, Mark::Wrapped),
    Entry::Rest(Route::PerTool, Mark::Wrapped),
];

/// The entries that run no pass.
const UNPASSED: [Entry; 2] = [
    Entry::Rest(Route::Call, Mark::Unmarked),
    Entry::Rest(Route::PerTool, Mark::Unmarked),
];

/// A call of `tool` with `arguments` on `entry`, scoped to `project`.
async fn call(
    fixture: &Fixture,
    entry: Entry,
    tool: (&str, &str),
    arguments: Value,
    project: &str,
) -> Reply {
    match entry {
        Entry::Mcp => mcp(fixture, tool, arguments, project).await,
        Entry::Rest(route, mark) => rest(fixture, route, mark, tool, arguments, project).await,
    }
}

/// A denial, so a call that runs the pass stops after its before op.
fn deny() -> Value {
    json!({"decision": "deny", "payload": {"success": false, "error": "fixture stop"}})
}

/// An allow that supplies no argument, so the Native handler is given the arguments the
/// gateway made, merged with nothing (`intercept.rs` merges only a rewrite's supplied keys).
fn passes(tool: &str) -> Value {
    ticketed(NATIVE, tool, json!({}))
}

/// The `session_id` argument of the call the one before op logged since op `from` decided,
/// or null when no before op was logged since.
fn decided(fixture: &Fixture, from: usize) -> Value {
    let ops = fixture.log.ops();
    let before: Vec<&Value> = ops[from..]
        .iter()
        .filter(|op| op["phase"] == "before")
        .collect();
    match before.as_slice() {
        [op] => op["caller"]["arguments"]["session_id"].clone(),
        _ => Value::Null,
    }
}

/// The `session_id` argument the one Native handler run since handed entry `from` was given,
/// or null when none ran since.
fn handed(fixture: &Fixture, from: usize) -> Value {
    match &fixture.log.handed()[from..] {
        [(_, _, arguments)] => arguments["session_id"].clone(),
        _ => Value::Null,
    }
}

/// The op and handed counts so far.
fn marks(fixture: &Fixture) -> (usize, usize) {
    (fixture.log.ops().len(), fixture.log.handed().len())
}

/// The `session_id` each part of the gateway saw for `value` in `project`: on every entry
/// that runs the pass, what the policy was asked and what the handler was given after a pass
/// that leaves the argument alone; on both REST routes with no pass, what the handler was
/// given.
async fn seen(fixture: &Fixture, value: &Value, project: &str) -> Vec<(String, Value)> {
    let tool = (NATIVE, SESSION_TOOL);
    let arguments = json!({"session_id": value});
    let mut seen = Vec::new();
    for entry in PASSED {
        fixture.decide(deny());
        let (ops, _) = marks(fixture);
        let reply = call(fixture, entry, tool, arguments.clone(), project).await;
        seen.push((
            format!("{entry:?} policy {value} {reply:?}"),
            decided(fixture, ops),
        ));
        fixture.decide(passes(SESSION_TOOL));
        let (_, handled) = marks(fixture);
        let reply = call(fixture, entry, tool, arguments.clone(), project).await;
        seen.push((
            format!("{entry:?} handler {value} {reply:?}"),
            handed(fixture, handled),
        ));
    }
    for entry in UNPASSED {
        let (_, handled) = marks(fixture);
        let reply = call(fixture, entry, tool, arguments.clone(), project).await;
        seen.push((
            format!("{entry:?} handler {value} {reply:?}"),
            handed(fixture, handled),
        ));
    }
    seen
}

/// Runs each case (value, project, the value every part must see) on one fresh fixture.
fn assert_seen(cases: &[(Value, &str, Value)]) {
    let hub = Hub::start();
    seed_hub(&hub);
    hub.runtime.block_on(async {
        let fixture = Fixture::session_argument(&hub).await;
        let mut observed = Vec::new();
        let mut wanted = Vec::new();
        for (value, project, want) in cases {
            let seen = seen(&fixture, value, project).await;
            wanted.extend(seen.iter().map(|(label, _)| (label.clone(), want.clone())));
            observed.extend(seen);
        }
        assert_eq!(observed, wanted);
    });
}

// ---------------------------------------------------------------------------------------
// Rows 1-3, 9: what the policy and the handler see.

/// Row 1: `#7` and `7` name session 7 of the call's effective project, with each fixture
/// project as that scope.
#[test]
fn a_numbered_reference_takes_the_calls_project() {
    assert_seen(&[
        (json!("#7"), CALLER_PROJECT, json!(C7)),
        (json!("7"), CALLER_PROJECT, json!(C7)),
        (json!("#7"), OTHER_PROJECT, json!(O7)),
        (json!("7"), OTHER_PROJECT, json!(O7)),
    ]);
}

/// Row 2: `<project>#N`, by name and by UUID, names that project's session from any scope.
#[test]
fn a_qualified_reference_takes_the_named_project() {
    assert_seen(&[
        (json!(format!("{OTHER_NAME}#7")), CALLER_PROJECT, json!(O7)),
        (
            json!(format!("{OTHER_PROJECT}#7")),
            CALLER_PROJECT,
            json!(O7),
        ),
    ]);
}

/// Row 3: an eight-digit number that prefixes exactly one id names that session, as Python
/// does even when the call's project numbers a session with it; one that prefixes two names
/// the numbered session.
#[test]
fn an_eight_digit_number_prefers_a_single_id_prefix() {
    assert_seen(&[
        (json!(PREFIXED), CALLER_PROJECT, json!(PREFIX_ONE)),
        (json!(TWICE), CALLER_PROJECT, json!(NUMBERED_TWO)),
    ]);
}

/// Row 9: what is no short form, or resolves to nothing, stays as written.
#[test]
fn what_names_no_session_stays_as_written() {
    let kept = [
        json!(C7),
        json!("4e00"),
        json!(C7_EXTERNAL),
        json!(7),
        json!("#999"),
        json!("999"),
        json!("fixture-unknown#7"),
        json!(format!("{GONE_NAME}#1")),
        json!(format!("{GONE}#1")),
    ];
    let cases: Vec<(Value, &str, Value)> = kept
        .iter()
        .map(|value| (value.clone(), CALLER_PROJECT, value.clone()))
        .collect();
    assert_seen(&cases);
}

// ---------------------------------------------------------------------------------------
// Rows 5, 6, 13, 14.

/// Row 5: after a pass that supplies no argument, on the MCP entry and on both REST routes,
/// the before op is asked with the UUID, the handler is given it, and the after op keeps the
/// caller's short form while its final call carries the UUID.
#[test]
fn the_policy_sees_the_uuid_and_completion_keeps_the_callers_value() {
    let hub = Hub::start();
    seed_hub(&hub);
    hub.runtime.block_on(async {
        let fixture = Fixture::session_argument(&hub).await;
        let mut observed = Vec::new();
        let mut wanted = Vec::new();
        for entry in PASSED {
            fixture.decide(passes(SESSION_TOOL));
            let (ops, handled) = marks(&fixture);
            let reply = call(
                &fixture,
                entry,
                (NATIVE, SESSION_TOOL),
                json!({"session_id": "#7"}),
                CALLER_PROJECT,
            )
            .await;
            let phases: Vec<Value> = fixture.log.ops()[ops..]
                .iter()
                .map(|op| {
                    json!([
                        op["phase"],
                        op["caller"]["arguments"]["session_id"],
                        op["final"]["arguments"]["session_id"],
                    ])
                })
                .collect();
            let label = format!("{entry:?} {reply:?}");
            observed.push((label.clone(), phases, handed(&fixture, handled)));
            wanted.push((
                label,
                vec![json!(["before", C7, null]), json!(["after", "#7", C7])],
                json!(C7),
            ));
        }
        assert_eq!(observed, wanted);
    });
}

/// Row 6: the argument check sees the UUID: a tool whose schema admits only that UUID is
/// dispatched with it on every entry, with a pass that supplies no argument and with none.
#[test]
fn the_argument_check_sees_the_uuid() {
    let hub = Hub::start();
    seed_hub(&hub);
    hub.runtime.block_on(async {
        let fixture = Fixture::session_argument(&hub).await;
        let mut observed = Vec::new();
        let mut wanted = Vec::new();
        for (entry, pass) in PASSED
            .iter()
            .map(|entry| (*entry, true))
            .chain(UNPASSED.iter().map(|entry| (*entry, false)))
        {
            if pass {
                fixture.decide(passes(UUID_TOOL));
            }
            let (_, handled) = marks(&fixture);
            let reply = call(
                &fixture,
                entry,
                (NATIVE, UUID_TOOL),
                json!({"session_id": "#7"}),
                CALLER_PROJECT,
            )
            .await;
            let label = format!("{entry:?} {reply:?}");
            observed.push((label.clone(), handed(&fixture, handled)));
            wanted.push((label, json!(C7)));
        }
        assert_eq!(observed, wanted);
    });
}

/// Row 13: a Proxy-selected call keeps the short form: the policy is asked with it on every
/// entry that runs the pass, and the endpoint is sent it from the MCP entry after a pass that
/// allows the call as made and from both REST routes with no pass.
#[test]
fn a_proxy_selected_call_keeps_the_short_form() {
    let hub = Hub::start();
    seed_hub(&hub);
    hub.runtime.block_on(async {
        let fixture = Fixture::session_argument(&hub).await;
        let tool = (REMOTE, "remote_tool");
        let arguments = json!({"session_id": "#7"});
        let mut observed = Vec::new();
        for entry in PASSED {
            fixture.decide(deny());
            let (ops, _) = marks(&fixture);
            let reply = call(&fixture, entry, tool, arguments.clone(), CALLER_PROJECT).await;
            observed.push((
                format!("{entry:?} policy {reply:?}"),
                decided(&fixture, ops),
            ));
        }
        for entry in [Entry::Mcp].into_iter().chain(UNPASSED) {
            let project = match entry {
                Entry::Mcp => {
                    fixture.decide(ticketed(REMOTE, "remote_tool", arguments.clone()));
                    DISPATCH_PROJECT
                }
                Entry::Rest(..) => CALLER_PROJECT,
            };
            fixture.endpoint(Ep::Echo(project, json!({"success": true})));
            let (ops, _) = marks(&fixture);
            let sends = fixture.log.sends().len();
            let reply = call(&fixture, entry, tool, arguments.clone(), CALLER_PROJECT).await;
            if let Entry::Mcp = entry {
                observed.push((format!("{entry:?} sent policy"), decided(&fixture, ops)));
            }
            let sent = match &fixture.log.sends()[sends..] {
                [send] => send["arguments"]["session_id"].clone(),
                _ => Value::Null,
            };
            observed.push((format!("{entry:?} endpoint {reply:?}"), sent));
        }
        let wanted: Vec<(String, Value)> = observed
            .iter()
            .map(|(label, _)| (label.clone(), json!("#7")))
            .collect();
        assert_eq!(observed, wanted);
    });
}

/// Row 14: a REST call that runs no pass sends no op and hands the tool the UUID. C4: the same
/// call with no credential, or an invalid one, is refused by the door before any lookup: no op
/// and no handler.
#[test]
fn a_call_with_no_pass_still_takes_the_uuid_and_a_refused_one_reaches_nothing() {
    let hub = Hub::start();
    seed_hub(&hub);
    hub.runtime.block_on(async {
        let fixture = Fixture::session_argument(&hub).await;
        let body = json!({
            "server_name": NATIVE, "tool_name": SESSION_TOOL,
            "arguments": {"session_id": "#7"},
        });
        let base = vec![
            ("host", HOST.to_owned()),
            ("content-type", "application/json".to_owned()),
            (WRAPPER, "1".to_owned()),
        ];
        let mut refused = Vec::new();
        for credential in [None, Some("Bearer not-a-gobby-key".to_owned())] {
            let mut headers = base.clone();
            if let Some(credential) = credential {
                headers.push(("authorization", credential));
            }
            let (status, _) = send(&fixture, request("/api/mcp/tools/call", &headers, &body)).await;
            refused.push((
                status >= 400,
                fixture.log.ops().len(),
                fixture.log.handed().len(),
            ));
        }
        assert_eq!(refused, [(true, 0, 0), (true, 0, 0)]);
        assert!(fixture.log.contexts().is_empty());
        let reply = rest(
            &fixture,
            Route::Call,
            Mark::Unmarked,
            (NATIVE, SESSION_TOOL),
            json!({"session_id": "#7"}),
            CALLER_PROJECT,
        )
        .await;
        assert_eq!(
            (fixture.log.ops().len(), handed(&fixture, 0)),
            (0, json!(C7)),
            "{reply:?}"
        );
    });
}

// ---------------------------------------------------------------------------------------
// Rows 10 and 12: the lookup on its own pool.

/// The smallest pool `Pool::build` accepts.
const UNIT_POOL_SIZE: usize = 2;

/// A migrated run database seeded with the fixture projects and sessions, and a pool of
/// [`UNIT_POOL_SIZE`] connections on it.
struct Unit {
    run: RunDatabase,
    runtime: tokio::runtime::Runtime,
    pool: Arc<Pool>,
}

impl Unit {
    fn start() -> Self {
        let url = database_url_for_tests().expect("set DATABASE_URL to the isolated test hub");
        let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
            .expect("DATABASE_URL names the isolated test hub");
        let run = migrated_database(&guard).expect("start a migrated run database");
        let mut client =
            connect_readwrite_without_grant(run.url()).expect("connect the run database");
        for statement in seed_statements(true) {
            client
                .batch_execute(&statement)
                .expect("seed the run database");
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a tokio runtime");
        let pool = runtime.block_on(async {
            Pool::build(
                run.url(),
                PoolSettings {
                    max_size: UNIT_POOL_SIZE,
                    application_name: UNIT_APPLICATION.into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )
            .expect("a run database pool")
        });
        Self {
            run,
            runtime,
            pool: Arc::new(pool),
        }
    }

    fn client(&self) -> postgres::Client {
        connect_readwrite_without_grant(self.run.url()).expect("connect the run database")
    }
}

fn short_arguments() -> Map<String, Value> {
    let Value::Object(arguments) = json!({"session_id": "#7", "a": 1}) else {
        unreachable!("an object literal")
    };
    arguments
}

/// Captured log output.
pub(crate) type Logs = Arc<Mutex<Vec<u8>>>;

pub(crate) struct LogWriter(pub(crate) Logs);

impl std::io::Write for LogWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .expect("captured logs")
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Row 10: a lookup that fails (the `sessions` table is gone, SQLSTATE 42P01) leaves the
/// arguments byte-equal, logs neither the reference nor any session id, and logs exactly one
/// line, the fixed text with `42P01`.
#[test]
fn a_failed_lookup_keeps_the_value_and_logs_no_reference() {
    let unit = Unit::start();
    unit.client()
        .batch_execute("ALTER TABLE sessions RENAME TO sessions_moved")
        .expect("move the sessions table away");
    let logs = Logs::default();
    let writer_logs = Arc::clone(&logs);
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || LogWriter(Arc::clone(&writer_logs)))
        .finish();
    let mut arguments = short_arguments();
    {
        let _subscriber = tracing::subscriber::set_default(subscriber);
        unit.runtime.block_on(async {
            let not_after = tokio::time::Instant::now() + Duration::from_secs(5);
            rewrite_until(&unit.pool, not_after, Some(CALLER_PROJECT), &mut arguments).await;
        });
    }
    assert_eq!(arguments, short_arguments());
    let text = String::from_utf8_lossy(&logs.lock().expect("captured logs")).into_owned();
    let leaked: Vec<&str> = ["#7", CALLER_PROJECT, C7, O7]
        .into_iter()
        .filter(|secret| text.contains(secret))
        .collect();
    assert_eq!(leaked, Vec::<&str>::new(), "{text}");
    let lines: Vec<&str> = text.lines().collect();
    assert!(
        matches!(lines.as_slice(), [line] if line.contains(LOOKUP_FAILED) && line.contains("42P01")),
        "{text}"
    );
}

/// A policy whose only part this row reads is its deadline.
struct Deadline(Duration);

impl PreDispatch for Deadline {
    fn deadline(&self) -> Duration {
        self.0
    }

    fn before<'a>(
        &'a self,
        _ctx: &'a CallContext,
        _call: &'a CanonicalCall,
    ) -> BoxFut<'a, Result<PolicyOutcome, PolicyError>> {
        Box::pin(async { Ok(PolicyOutcome::Allow) })
    }
}

/// Row 12: while another connection holds `sessions` locked, a lookup given 300 ms returns
/// the value as written within a second, leaves no statement running and every pooled
/// connection free (all of them check out together at once), and leaves the policy's clock
/// unset.
#[test]
fn an_expired_lookup_returns_on_time_and_holds_nothing() {
    let unit = Unit::start();
    let mut locker = unit.client();
    locker
        .batch_execute("BEGIN; LOCK TABLE sessions IN ACCESS EXCLUSIVE MODE")
        .expect("lock the sessions table");
    let mut arguments = short_arguments();
    let took = unit.runtime.block_on(async {
        let started = tokio::time::Instant::now();
        let not_after = started + Duration::from_millis(300);
        rewrite_until(&unit.pool, not_after, Some(CALLER_PROJECT), &mut arguments).await;
        started.elapsed()
    });
    assert!(took < Duration::from_secs(1), "the lookup took {took:?}");
    assert_eq!(arguments, short_arguments());
    let running: i64 = unit
        .client()
        .query_one(
            "SELECT count(*) FROM pg_stat_activity \
             WHERE application_name = $1 AND state <> 'idle'",
            &[&UNIT_APPLICATION],
        )
        .expect("read pg_stat_activity")
        .get(0);
    assert_eq!(running, 0, "a pooled connection still runs a statement");
    let free = unit.runtime.block_on(async {
        tokio::time::timeout(Duration::from_millis(200), async {
            let mut held = Vec::new();
            for _ in 0..UNIT_POOL_SIZE {
                let client = unit.pool.get().await.ok()?;
                client.query_one("SELECT 1", &[]).await.ok()?;
                held.push(client);
            }
            Some(held.len())
        })
        .await
    });
    assert_eq!(
        free,
        Ok(Some(UNIT_POOL_SIZE)),
        "every pooled connection checks out and answers at once"
    );
    let context = CallContext::new(CALLER_SESSION, Some(CALLER_PROJECT.to_owned()));
    let mut arguments = short_arguments();
    let took = unit.runtime.block_on(async {
        let started = tokio::time::Instant::now();
        let policy = Deadline(Duration::from_millis(300));
        rewrite(Some(&unit.pool), &policy, &context, &mut arguments).await;
        started.elapsed()
    });
    assert!(took < Duration::from_secs(1), "the rewrite took {took:?}");
    assert_eq!(arguments, short_arguments());
    assert_eq!(context.policy_not_after.get(), None);
    locker.batch_execute("ROLLBACK").expect("release the lock");
}

// ---------------------------------------------------------------------------------------
// Rows 4, 7 and 8: the full daemon with its real policy and handlers.

const SESSIONS: &str = "gobby-sessions";
const DENY_RULE: &str = "fixture-deny-capture-target";
/// Row 4's capture target, row 7's capture target and row 8's status-line target.
const DENIED: &str = "4e000000-0000-4000-8000-000000000041";
const CAPTURED: &str = "4e000000-0000-4000-8000-000000000071";
const TARGET: &str = "4e000000-0000-4000-8000-000000000081";
/// The status-line handler's refusal of another session's line.
const OWN_LINE_ONLY: &str = "set_status_line can set only the calling session's own line.";
const TRANSCRIPT: &str = "fixture transcript one\nfixture transcript two\nfixture transcript three";

/// The answer of `tool` with `arguments` from `caller`, on the MCP entry or the REST call route.
fn full_call(
    harness: &GatewayHarness,
    mcp_session: &str,
    caller: &crate::common::gw2_harness::AgentSession,
    by_mcp: bool,
    tool: &str,
    arguments: Value,
) -> Reply {
    if by_mcp {
        let result = harness.mcp_tool(
            mcp_session,
            "call_tool",
            json!({
                "server_name": SESSIONS, "tool_name": tool, "arguments": arguments,
                "session_id": caller.session_id,
            }),
        );
        let text = result["content"][0]["text"].as_str().unwrap_or_default();
        (
            200,
            serde_json::from_str(text).unwrap_or_else(|_| result.clone()),
        )
    } else {
        post(
            harness,
            CALL_PATH,
            &caller.headers(),
            &json!({"server_name": SESSIONS, "tool_name": tool, "arguments": arguments}),
        )
    }
}

/// The output a capture answered, by either entry's shape.
fn output(answer: &Value) -> Option<&str> {
    answer
        .get("output")
        .or_else(|| answer["result"].get("output"))
        .and_then(Value::as_str)
}

#[test]
fn the_real_policy_and_handlers_see_the_uuid() {
    let harness = GatewayHarness::start_with_native_tools(
        HarnessOptions {
            configure: None,
            backend_script: Some(POLICY_PROBE_BOOTSTRAP),
            native_mount: true,
            connect_fixture: false,
        },
        &[
            &format!("{SESSIONS}:set_status_line"),
            &format!("{SESSIONS}:capture_output"),
        ],
    );
    // The hub opens a Codex transcript only inside the Codex folder under the daemon's `HOME`.
    let transcripts = harness.gobby_home().join(".codex/sessions");
    std::fs::create_dir_all(&transcripts).expect("create the Codex transcript folder");
    let denied_path = transcripts.join("denied.jsonl");
    let captured_path = transcripts.join("captured.jsonl");
    std::fs::write(&denied_path, "denied transcript\n").expect("write a transcript");
    std::fs::write(&captured_path, format!("{TRANSCRIPT}\n")).expect("write a transcript");
    for (id, seq, path) in [
        (DENIED, 41, Some(&denied_path)),
        (CAPTURED, 71, Some(&captured_path)),
        (TARGET, 81, None),
    ] {
        let path = path.map(|path| path.to_string_lossy().into_owned());
        harness.execute(
            &format!(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, \
                 seq_num, transcript_path) VALUES ('{id}', 'external-{id}', '{SEED_MACHINE_ID}', \
                 'codex', '{SEED_PROJECT_ID}', 'active', {seq}, $1)"
            ),
            &[&path],
        );
    }
    let project_name: String = harness
        .query(
            "SELECT name FROM projects WHERE id = $1::text::uuid",
            &[&SEED_PROJECT_ID],
        )
        .first()
        .map(|row| row.get(0))
        .expect("the seeded project");
    create_rule(
        &harness,
        DENY_RULE,
        json!({
            "event": "before_tool",
            "when": format!("tool_input.get('session_id') == '{DENIED}'"),
            "effects": [{"type": "block", "reason": "Refused by the target rule"}],
        }),
    );
    // Row 7's precondition: no sessions route is named, so the route is Proxy.
    // The error is not printed: the bootstrap carries the database URL.
    let Ok(bootstrap) =
        gobby_daemon::serve::load_enabled_bootstrap(&harness.gobby_home().join("bootstrap.yaml"))
    else {
        panic!("read the harness bootstrap");
    };
    assert!(
        !bootstrap.front_door.routes.contains_key("sessions"),
        "the harness leaves the sessions route Proxy"
    );
    let agent = harness.agent_session(SEED_PROJECT_ID);
    let mcp_session = harness.mcp_session();
    let mut failures = Vec::new();
    for by_mcp in [true, false] {
        let entry = if by_mcp { "mcp" } else { "rest" };
        let call = |tool: &str, arguments: Value| {
            full_call(&harness, &mcp_session, &agent, by_mcp, tool, arguments)
        };

        // Row 4: the rule matches the UUID only, so it denies `#41`, and nothing is captured.
        let denied = call("capture_output", json!({"session_id": "#41"}));
        let blocked = denied.1.to_string().contains(&format!("[{DENY_RULE}]"));
        if !blocked || output(&denied.1).is_some() {
            failures.push(format!("row 4 {entry}: {denied:?}"));
        }

        // Row 7: an authorized capture of `#71` answers its transcript's tail. The harness
        // bootstrap names no front-door routes, so the sessions route is Proxy and the Sessions
        // family never starts: the capture must still read the transcript through the daemon's
        // own transcript host (D-993).
        let captured = call("capture_output", json!({"session_id": "#71"}));
        if output(&captured.1) != Some(TRANSCRIPT) {
            failures.push(format!("row 7 {entry}: {captured:?}"));
        }

        // Row 8: every spelling of another session, and an unknown one, gets the handler's
        // own refusal: its code on REST, its message as the MCP entry's error text.
        for target in [
            TARGET.to_owned(),
            "#81".to_owned(),
            "81".to_owned(),
            format!("{project_name}#81"),
            "#9999".to_owned(),
        ] {
            let answer = call(
                "set_status_line",
                json!({"status_line": "fixture line", "session_id": target}),
            );
            let text = answer.1.to_string();
            let refused = if by_mcp {
                answer.1["isError"] == true && text.contains(OWN_LINE_ONLY)
            } else {
                text.contains("status_line_target_forbidden")
            };
            if !refused {
                failures.push(format!("row 8 {entry} {target}: {answer:?}"));
            }
        }
    }
    let lines: Vec<Option<String>> = harness
        .query(
            "SELECT status_line FROM sessions WHERE id IN ($1::text::uuid, $2::text::uuid) \
             ORDER BY id",
            &[&agent.session_id, &TARGET],
        )
        .iter()
        .map(|row| row.get(0))
        .collect();
    assert_eq!(lines, [None, None], "no status line was written");
    assert_eq!(failures, Vec::<String>::new());
}
