use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::{Body, Bytes, to_bytes};
use axum::http::{Request, StatusCode};
use gobby_core::admission::AgentClaims;
use gobby_core::family::Extensions;
use gobby_core::mcp::{ToolContext, ToolError, ToolRegistry};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::admission::agent::AuthorityUnavailable;
use gobby_daemon::front_door::admission::browser::{
    BrowserTestingOwner, BrowserTestingRegistry, CapabilityLiveness,
};
use gobby_daemon::front_door::auth::AuthState;
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::registry::FAMILIES;
use gobby_daemon::front_door::routes::RouteTable;
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_daemon::mcp::registry_hook::{ServeDeps, production_registry};
use gobby_daemon::mcp::surface::GatewayMount;
use serde_json::{Value, json};

use crate::common::gw2_harness::{
    GatewayHarness, HarnessOptions, POLICY_PROBE_BOOTSTRAP, SEED_PROJECT_ID,
};
use crate::mcp_gw2_agent::assert_blocked;
use crate::mcp_gw2_harness::create_rule;

const SERVER: &str = "gobby-voice";
const KEY: &str = "voice.whisper_vocabulary";
const VALUES: &str = "/api/config/values";
const TOOLS: [&str; 4] = ["add_vocab", "list_vocab", "remove_vocab", "clear_vocab"];
const ADD: &str = include_str!("../../../tests/contracts/v3/voice_mcp_add_vocab.json");
const LIST: &str = include_str!("../../../tests/contracts/v3/voice_mcp_list_vocab.json");
const REMOVE: &str = include_str!("../../../tests/contracts/v3/voice_mcp_remove_vocab.json");
const CLEAR: &str = include_str!("../../../tests/contracts/v3/voice_mcp_clear_vocab.json");

fn registered_tools() -> ToolRegistry {
    // Binding and absent-caller checks must work even with the owner unreachable.
    let pool = Pool::build(
        "postgresql://voice-test@127.0.0.1:1/voice_test",
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-voice-vocab-registry".into(),
            acquire_timeout: Duration::from_millis(100),
        },
    )
    .expect("lazy vocabulary registry pool");
    production_registry(&mut ServeDeps {
        pool: Arc::new(pool),
        services: &mut Extensions::new(),
        composer_release: None,
        worker_ops: gobby_daemon::lifecycle::worker_ops::WorkerOps::new(
            tokio::sync::watch::channel(None).1,
        ),
    })
    .expect("build the production native registry")
}

fn fixture_options() -> HarnessOptions {
    HarnessOptions {
        configure: Some(Box::new(|seed| {
            let path = seed.home.join("bootstrap.yaml");
            let input = std::fs::read_to_string(&path).map_err(|error| error.to_string())?;
            let yaml = gobby_runtime::yaml::load(&input)
                .map_err(|_| "parse the fixture bootstrap".to_owned())?;
            let mut bootstrap: Value = serde_json::from_str(&gobby_runtime::json::dumps(&yaml))
                .map_err(|error| error.to_string())?;
            bootstrap["front_door"]["routes"]["runtime"] = json!("native");
            std::fs::write(path, bootstrap.to_string()).map_err(|error| error.to_string())
        })),
        backend_script: Some(POLICY_PROBE_BOOTSTRAP),
        native_mount: true,
        ..HarnessOptions::default()
    }
}

fn fixture() -> GatewayHarness {
    let keys = TOOLS.map(|tool| format!("{SERVER}:{tool}"));
    GatewayHarness::start_with_native_tools(fixture_options(), &keys.each_ref().map(String::as_str))
}

fn headers(daemon: &GatewayHarness) -> Value {
    json!({"Authorization": format!("Bearer {}", daemon.operator_key())})
}

fn call(daemon: &GatewayHarness, tool: &str, args: Value) -> Value {
    let path = format!("/api/mcp/{SERVER}/tools/{tool}");
    let (status, response) = daemon.request("POST", &path, headers(daemon), args);
    assert_eq!(status, 200, "{tool}: {response}");
    assert!(
        daemon.backend_log().iter().all(|event| {
            event["path"] != path && !(event["server_name"] == SERVER && event["tool_name"] == tool)
        }),
        "{tool} must be served by the native registry"
    );
    response
}

fn revision(daemon: &GatewayHarness) -> i64 {
    daemon.query("SELECT revision FROM config_state WHERE id", &[])[0].get(0)
}

fn await_active(daemon: &GatewayHarness, minimum_revision: i64) -> Value {
    let expires = Instant::now() + Duration::from_secs(10);
    loop {
        let (status, body) = daemon.get(VALUES);
        if status == 200
            && body["revision"]
                .as_i64()
                .is_some_and(|r| r >= minimum_revision)
        {
            return body["active"]["voice"]["whisper_vocabulary"].clone();
        }
        assert!(
            Instant::now() < expires,
            "owner did not publish revision {minimum_revision}: {status} {body}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn corpus_call(daemon: &GatewayHarness, recorded: &str, revision_delta: i64) {
    let case: Value = serde_json::from_str(recorded).expect("Voice corpus case");
    let tool = case["invocation"]["tool"].as_str().expect("tool name");
    let before = revision(daemon);
    assert_eq!(
        call(daemon, tool, case["invocation"]["arguments"].clone()),
        case["response"],
        "{tool}"
    );
    assert_eq!(revision(daemon), before + revision_delta, "{tool} revision");
    if revision_delta != 0 {
        await_active(daemon, before + revision_delta);
    }
}

#[test]
fn desired_cas_active_list_and_tool_envelopes() {
    let registry = registered_tools();
    for tool in TOOLS {
        assert!(
            registry.tool(SERVER, tool).is_some(),
            "missing native {SERVER}/{tool}"
        );
    }
    let daemon = fixture();
    corpus_call(&daemon, ADD, 1);
    corpus_call(&daemon, LIST, 0);
    corpus_call(&daemon, REMOVE, 1);
    assert_eq!(
        call(
            &daemon,
            "add_vocab",
            json!({"terms": " corpus-term-one, CORPUS-TERM-ONE "})
        ),
        json!({"success": true, "result": {"added": ["corpus-term-one"], "already_existed": 1, "total": 34}}),
    );
    let before_no_ops = revision(&daemon);
    assert_eq!(
        call(&daemon, "add_vocab", json!({"terms": "CORPUS-TERM-ONE"}))["result"]["already_existed"],
        1
    );
    assert_eq!(
        call(
            &daemon,
            "remove_vocab",
            json!({"terms": "not-in-the-vocabulary"})
        )["result"]["removed"],
        0
    );
    assert_eq!(
        revision(&daemon),
        before_no_ops,
        "no-op add and remove must skip writing"
    );
    corpus_call(&daemon, CLEAR, 1);
    assert_eq!(
        call(&daemon, "clear_vocab", json!({})),
        json!({"success": true, "result": {"cleared": 0}})
    );
    daemon.teardown();
}

#[tokio::test]
async fn absent_caller_or_refused_preflight_has_no_effect() {
    let registry = registered_tools();
    for tool in TOOLS {
        let args = if matches!(tool, "add_vocab" | "remove_vocab") {
            json!({"terms": "unverified"})
        } else {
            json!({})
        };
        let error = registry
            .call(SERVER, tool, ToolContext::default(), args)
            .await;
        assert!(
            matches!(error, Err(ToolError::Failed { ref code, .. }) if code == "PERMISSION_DENIED"),
            "{tool} must refuse before reaching the unavailable owner: {error:?}"
        );
    }
}

#[test]
fn refused_preflight_does_not_change_vocabulary() {
    let daemon = GatewayHarness::start(fixture_options());
    assert_refused_preflight(
        &daemon,
        &[(
            "/api/mcp/gobby-voice/tools/add_vocab",
            json!({"terms": "refused-term"}),
        )],
    );
    daemon.teardown();
}

#[test]
fn refused_native_preflight_does_not_change_vocabulary_on_either_route() {
    let daemon = fixture();
    let arguments = json!({"terms": "refused-term"});
    assert_refused_preflight(
        &daemon,
        &[
            (
                "/api/mcp/tools/call",
                json!({"server_name": SERVER, "tool_name": "add_vocab", "arguments": arguments}),
            ),
            ("/api/mcp/gobby-voice/tools/add_vocab", arguments),
        ],
    );
    daemon.teardown();
}

fn assert_refused_preflight(daemon: &GatewayHarness, calls: &[(&str, Value)]) {
    let rule = "fixture-deny-vocabulary-write";
    create_rule(
        daemon,
        rule,
        json!({
            "event": "before_tool",
            "when": "tool_input.get('server_name') == 'gobby-voice'",
            "effects": [{"type": "block", "reason": "Fixture refuses vocabulary mutation"}],
        }),
    );
    let agent = daemon.agent_session(SEED_PROJECT_ID);
    let before = revision(daemon);
    let headers: serde_json::Map<_, _> = agent
        .headers()
        .into_iter()
        .map(|(name, value)| (name.to_owned(), Value::String(value)))
        .collect();
    for (path, body) in calls {
        assert_blocked(
            &daemon.request("POST", path, Value::Object(headers.clone()), body.clone()),
            rule,
        );
        assert_eq!(
            revision(daemon),
            before,
            "blocked vocabulary writes never reach config CAS: {path}"
        );
    }
}

#[test]
fn vocab_changes_are_visible_through_owner_epoch() {
    assert!(
        registered_tools().tool(SERVER, "list_vocab").is_some(),
        "missing native list_vocab"
    );
    let daemon = fixture();
    let before = revision(&daemon);
    let (status, body) = daemon.request(
        "PATCH",
        VALUES,
        headers(&daemon),
        json!({
            "expected_revision": before,
            "values": {KEY: ["owner-seeded"]},
        }),
    );
    assert_eq!(status, 200, "configuration owner write: {body}");
    assert_eq!(await_active(&daemon, before + 1), json!(["owner-seeded"]));
    assert_eq!(
        call(&daemon, "list_vocab", json!({}))["result"]["vocabulary"],
        json!(["owner-seeded"])
    );
    assert_eq!(
        call(&daemon, "add_vocab", json!({"terms": "tool-seeded"}))["result"]["added"],
        json!(["tool-seeded"])
    );
    assert_eq!(
        await_active(&daemon, before + 2),
        json!(["owner-seeded", "tool-seeded"])
    );
    let (status, _) = daemon.request(
        "PATCH",
        VALUES,
        headers(&daemon),
        json!({
            "expected_revision": before + 1,
            "values": {KEY: ["stale-overwrite"]},
        }),
    );
    assert_eq!(
        status, 409,
        "the owner must reject a stale revision after the tool write"
    );
    assert_eq!(revision(&daemon), before + 2);

    // Seed the owner's committed desired state before publication applies it. This
    // disposable fixture intentionally omits the wake so the two views stay distinct.
    let pending_revision = before + 3;
    let pending = json!(["owner-seeded", "tool-seeded", "pending-owner-term"]);
    let pending_json = pending.to_string();
    let mut database = daemon.connect();
    let mut transaction = database
        .transaction()
        .expect("seed a pending desired state");
    let store = transaction
        .execute(
            "UPDATE config_store SET value = $2, revision = $3 WHERE key = $1",
            &[&KEY, &pending_json, &pending_revision],
        )
        .expect("store desired vocabulary");
    assert_eq!(store, 1);
    transaction
        .execute(
            "UPDATE config_state SET revision = $1 WHERE id",
            &[&pending_revision],
        )
        .expect("set desired revision");
    let active_rows = transaction
        .execute(
            "UPDATE config_active_state SET revision = $1, \
         state = jsonb_set(state, ARRAY['desired_values', $2], $3::text::jsonb) \
         WHERE revision = $4",
            &[&pending_revision, &KEY, &pending_json, &(before + 2)],
        )
        .expect("keep active values at the previously published state");
    assert_eq!(active_rows, 1);
    transaction
        .commit()
        .expect("seed the desired and active split");

    assert_eq!(
        call(&daemon, "list_vocab", json!({}))["result"]["vocabulary"],
        json!(["owner-seeded", "tool-seeded"])
    );
    let added = call(&daemon, "add_vocab", json!({"terms": "new-tool-term"}));
    assert_eq!(
        added["result"]["total"], 4,
        "the update must preserve pending desired terms"
    );
    assert_eq!(
        await_active(&daemon, pending_revision + 1),
        json!([
            "owner-seeded",
            "tool-seeded",
            "pending-owner-term",
            "new-tool-term"
        ])
    );
    daemon.teardown();
}

struct LiveProject;

impl CapabilityLiveness for LiveProject {
    fn try_is_live<'a>(
        &'a self,
        _claims: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        Box::pin(async { Ok(true) })
    }
}

async fn confined_tool_refused(tool: &str) {
    let browsers = Arc::new(BrowserTestingRegistry::new());
    let token = browsers.mint(
        "fixture-user",
        &AgentClaims {
            kind: "agent_run".into(),
            session_id: "fixture-voice-vocab-session".into(),
            project_id: "00000000-0000-4000-8000-000000000023".into(),
            machine_id: "00000000-0000-4000-8000-000000000024".into(),
            agent_run_id: Some("fixture-voice-vocab-run".into()),
            managed_execution_id: None,
            iat: 0,
            exp: 0,
        },
    );
    let auth = Arc::new(
        AuthState::new("fixture-voice-vocab".into(), None, Default::default())
            .expect("fixture auth"),
    );
    let state = FrontDoorState::new(([127, 0, 0, 1], 9).into(), BackendState::Down, auth)
        .with_browser_testing(BrowserTestingOwner::Native, browsers, Arc::new(LiveProject));
    let families = GatewayMount::Native.families(FAMILIES);
    let routes = RouteTable::new(&families, &BTreeMap::new(), &state);
    let door = FrontDoor::new(state, routes);
    let untouched =
        futures_util::stream::poll_fn(|_| -> std::task::Poll<Option<Result<Bytes, Infallible>>> {
            panic!("confined tool body must stay unread")
        });
    let request = Request::post(format!("/api/mcp/{SERVER}/tools/{tool}"))
        .header("host", "127.0.0.1")
        .header("cookie", format!("gobby_session={token}"))
        .header("content-type", "application/json")
        .body(Body::from_stream(untouched))
        .expect("confined vocabulary request");
    let reply = door
        .handle(request, ([127, 0, 0, 1], 49152).into(), false)
        .await;
    assert_eq!(reply.status(), StatusCode::FORBIDDEN, "{tool}");
    let bytes = to_bytes(reply.into_body(), 8192)
        .await
        .expect("refusal body");
    let body: Value = serde_json::from_slice(&bytes).expect("JSON refusal");
    assert_eq!(body["code"], "browser_authority_refused", "{tool}");
}

#[tokio::test]
async fn confined_add_vocab_refused() {
    confined_tool_refused("add_vocab").await;
}

#[tokio::test]
async fn confined_remove_vocab_refused() {
    confined_tool_refused("remove_vocab").await;
}

#[tokio::test]
async fn confined_list_vocab_refused() {
    confined_tool_refused("list_vocab").await;
}

#[tokio::test]
async fn confined_clear_vocab_refused() {
    confined_tool_refused("clear_vocab").await;
}
