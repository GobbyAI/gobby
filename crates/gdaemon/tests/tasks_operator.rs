//! `gobby-tasks-ops` operator tools composed Native behind the gateway (B0-WRITE activation
//! item 0, test-only).
//!
//! `operator_fragments` builds four tools that admit only a sessionless verified operator
//! (plan tasks-family 5.1.15): no session id, and an API-key or browser caller. The REST
//! routes carry that caller: an unmarked API-key call takes its context from the compat
//! endpoint with no session, so the handler sees none. Every other caller is refused with the
//! handler's operator-only text. The MCP `/mcp` entry needs a caller session before it
//! dispatches, so a sessionless call there relays and never reaches the Native handler.
//!
//! This is fixture composition only; production composition is still pending.

#![cfg(unix)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::http::{HeaderName, HeaderValue, Method, Request};
use gobby_core::api_key_format;
use gobby_core::family::{BackendStatus, ConfigEpoch, Extensions};
use gobby_core::mcp::ToolRegistry;
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::routes::FAMILIES;
use gobby_daemon::mcp::dispatch::{
    CallContext, CanonicalCall, PolicyError, PolicyOutcome, PreDispatch,
};
use gobby_daemon::mcp::intercept::NativeTools;
use gobby_daemon::mcp::routing::{Backend, BackendTable, ToolKey};
use gobby_daemon::mcp::surface::GatewayMount;
use gobby_tasks::mcp::{OPS_SERVER, compose, operator_fragments};
use http_body_util::BodyExt;
use serde_json::{Value, json};

use crate::common::rest_fixture::{
    AGENT_SESSION, Ctx, Fixture, Hub, OPERATOR_TOOLS, SIGNING_KEY, agent_bearer, allow,
    seed_agent_sessions,
};
use crate::http_replay::mcp_session::{session_call_as, session_door, stub_answer};
use crate::http_replay::{Door, Presents};
use crate::mcp_intercept::{CALLER_PROJECT, FixtureSessions};
use crate::mcp_runtime::{ContextHandles, no_node_name};

/// The handler's refusal text for every non-operator caller (`gobby_tasks` write.rs).
const OPERATOR_ONLY: &str = "this task operation is restricted to the operator";
/// A schema-valid project UUID that no fixture row names.
const ABSENT_PROJECT: &str = "4b000000-0000-4000-8000-00000000ab5e";

/// An API-key request to `target`, with `body` as JSON when given.
fn request(method: Method, target: &str, body: Option<&Value>, bearer: &str) -> Request<Body> {
    let bytes = body.map(Value::to_string).unwrap_or_default();
    let mut request = Request::builder()
        .method(method)
        .uri(target)
        .body(Body::from(bytes.clone()))
        .expect("a request");
    let headers = request.headers_mut();
    for (name, value) in [
        ("host", "127.0.0.1:60887"),
        ("content-type", "application/json"),
        ("authorization", bearer),
    ] {
        headers.insert(
            HeaderName::from_static(name),
            HeaderValue::from_str(value).expect("a header value"),
        );
    }
    if !bytes.is_empty() {
        headers.insert("content-length", HeaderValue::from(bytes.len()));
    }
    request
}

fn api_key() -> String {
    format!("Bearer {}", api_key_format::generate())
}

/// The answer's status and JSON body.
async fn send(fixture: &Fixture, request: Request<Body>) -> (u16, Value) {
    let peer = "127.0.0.1:4000".parse().expect("a fixture peer");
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

/// An unmarked per-tool REST call from `bearer`.
async fn per_tool(fixture: &Fixture, tool: &str, arguments: &Value, bearer: &str) -> (u16, Value) {
    let target = format!("/api/mcp/{OPS_SERVER}/tools/{tool}");
    send(
        fixture,
        request(Method::POST, &target, Some(arguments), bearer),
    )
    .await
}

/// The handler's own operator-only refusal for `tool`, as the gateway answers it.
fn assert_operator_only(tool: &str, (status, body): &(u16, Value)) {
    assert_eq!(*status, 200, "{tool}: {body}");
    assert_eq!(body["success"], false, "{tool}: {body}");
    assert_eq!(body["error"], OPERATOR_ONLY, "{tool}: {body}");
    assert_eq!(body["error_code"], "forbidden", "{tool}: {body}");
}

/// Schema-valid arguments for `tool` that name no fixture row, so a call past the gate stops
/// at its isolated lookup.
fn arguments(tool: &str) -> Value {
    match tool {
        "doctor_tasks" => json!({}),
        "get_validation_history" => json!({"task_id": "#1"}),
        _ => json!({"project": ABSENT_PROJECT}),
    }
}

/// O1: the per-server list overlays exactly the four Native operator entries on Python's
/// empty answer.
#[test]
fn operator_listing_overlays_exactly_the_four_ops_tools() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::operating(&hub).await;
        let target = format!("/api/mcp/{OPS_SERVER}/tools");
        fixture.route(
            &format!("GET {target}"),
            200,
            json!({"success": true, "tools": [], "tool_count": 0}),
        );
        let (status, body) = send(&fixture, request(Method::GET, &target, None, &api_key())).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["success"], true, "{body}");
        assert_eq!(body["tool_count"], 4, "{body}");
        let tools = body["tools"].as_array().expect("a tool list");
        let names: Vec<&str> = tools
            .iter()
            .map(|tool| tool["name"].as_str().expect("a tool name"))
            .collect();
        assert_eq!(names, OPERATOR_TOOLS, "{body}");
        for tool in tools {
            let brief = tool["brief"].as_str().expect("a brief");
            assert!(!brief.is_empty(), "{tool}");
        }
    });
}

/// O2: a sessionless API-key caller is the operator. The unmarked, unbound call runs no
/// policy pass, takes its context from the compat endpoint with no session, and the Native
/// handler answers.
#[test]
fn sessionless_operator_runs_an_ops_tool_natively() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::operating(&hub).await;
        fixture.context(Ctx::Session(None));
        let stats = json!({"project": CALLER_PROJECT});
        let (status, body) = per_tool(&fixture, "get_task_stats", &stats, &api_key()).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["success"], true, "the operator is admitted: {body}");
        assert!(body["result"].is_object(), "{body}");
        assert_eq!(fixture.log.events(), ["context"]);
        assert_eq!(fixture.log.phases(), Vec::<String>::new());
        assert!(fixture.log.relays().is_empty());
        let contexts = fixture.log.contexts();
        assert_eq!(contexts.len(), 1);
        assert_eq!(contexts[0]["surface"], "rest");
        assert!(contexts[0].get("session_id").is_none(), "{}", contexts[0]);
    });
}

/// O3: the same API key with a caller session is a session, never the operator.
#[test]
fn session_bearing_api_key_is_refused_operator_only() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::operating(&hub).await;
        fixture.context(Ctx::Session(Some(AGENT_SESSION)));
        let stats = json!({"project": CALLER_PROJECT});
        let reply = per_tool(&fixture, "get_task_stats", &stats, &api_key()).await;
        assert_operator_only("get_task_stats", &reply);
        assert_eq!(fixture.log.events(), ["context"]);
        assert_eq!(fixture.log.phases(), Vec::<String>::new());
        assert!(fixture.log.relays().is_empty());
    });
}

/// O4: an agent bearer bound to its verified session is never the operator, whatever its
/// sessionless arguments. Principal-like keys never reach the handler: the operator schemas
/// refuse additional properties at validation, before any entitlement decision.
#[test]
fn agent_bearer_is_never_operator() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        seed_agent_sessions(&hub.pool, &[AGENT_SESSION])
            .await
            .unwrap();
        let fixture = Fixture::operating(&hub).await;
        let stats = json!({"project": CALLER_PROJECT});
        fixture.decide(allow(
            OPS_SERVER,
            "get_task_stats",
            stats.clone(),
            json!({"effective_session_id": AGENT_SESSION, "dispatch_project_id": CALLER_PROJECT}),
        ));
        let bearer = agent_bearer(&SIGNING_KEY);
        let target = format!("/api/mcp/{OPS_SERVER}/tools/get_task_stats");
        let mut agent = request(Method::POST, &target, Some(&stats), &bearer);
        for (name, value) in [
            ("x-gobby-session-id", AGENT_SESSION),
            ("x-gobby-caller-project-id", CALLER_PROJECT),
        ] {
            agent.headers_mut().insert(
                HeaderName::from_static(name),
                HeaderValue::from_static(value),
            );
        }
        let reply = send(&fixture, agent).await;
        assert_operator_only("get_task_stats", &reply);
        assert!(fixture.log.contexts().is_empty());
        assert_eq!(fixture.log.phases(), ["before", "after"]);
        assert!(fixture.log.relays().is_empty());

        let principal_like = json!({
            "project": CALLER_PROJECT, "user_id": "operator", "principal": "operator",
        });
        // A session-bearing caller naming principal-like keys is still no operator.
        fixture.context(Ctx::Session(Some(AGENT_SESSION)));
        let (_, body) = per_tool(&fixture, "get_task_stats", &principal_like, &api_key()).await;
        assert_eq!(body["success"], false, "never admitted: {body}");
        assert_eq!(
            body["error_code"], "INVALID_ARGUMENTS",
            "schema refusal: {body}"
        );
        assert!(fixture.log.relays().is_empty());
    });
}

/// O5: every operator tool refuses a session-bearing API key with the handler's own text.
/// Restore names a project absent from the fixture database, so a regression past the gate
/// stops at the isolated project lookup and never reaches the process home.
#[test]
fn every_ops_tool_gates_the_session_bearing_caller() {
    let hub = Hub::start();
    let absent = format!("SELECT id::text FROM projects WHERE id = '{ABSENT_PROJECT}'");
    assert!(
        hub.rows(&absent).is_empty(),
        "the restore witness project is absent"
    );
    hub.runtime.block_on(async {
        let fixture = Fixture::operating(&hub).await;
        for tool in OPERATOR_TOOLS {
            fixture.context(Ctx::Session(Some(AGENT_SESSION)));
            let reply = per_tool(&fixture, tool, &arguments(tool), &api_key()).await;
            assert_operator_only(tool, &reply);
        }
        assert_eq!(fixture.log.events(), ["context"; 4]);
        assert_eq!(fixture.log.phases(), Vec::<String>::new());
        assert!(fixture.log.relays().is_empty());
    });
}

/// An allow-everything Native policy; the `/mcp` row never reaches it.
struct Allow;

impl PreDispatch for Allow {
    fn deadline(&self) -> Duration {
        Duration::from_secs(5)
    }

    fn before<'a>(
        &'a self,
        _: &'a CallContext,
        _: &'a CanonicalCall,
    ) -> BoxFut<'a, Result<PolicyOutcome, PolicyError>> {
        Box::pin(async { Ok(PolicyOutcome::Allow) })
    }
}

/// O6: on `/mcp` a sessionless `call_tool` names no caller session, so the gateway relays it
/// whole and the Native handler never runs. This pins routing only: the operator tools have
/// no Python MCP equivalent.
#[test]
fn mcp_sessionless_ops_call_never_dispatches_natively() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let registry = ToolRegistry::new(compose(operator_fragments(Arc::clone(&hub.pool))))
            .expect("the operator registry composes");
        let entries = OPERATOR_TOOLS
            .into_iter()
            .map(|tool| (ToolKey::new(OPS_SERVER, tool), Backend::Native))
            .collect::<Vec<_>>();
        let table = BackendTable::new(entries, Some(Arc::new(Allow) as Arc<dyn PreDispatch>))
            .expect("the operator table binds a policy");
        let mut extensions = Extensions::new();
        extensions.insert(NativeTools::new(registry, table, Arc::new(FixtureSessions)));
        let mount = GatewayMount::Native;
        let (_status, backend) = tokio::sync::watch::channel(BackendStatus::Starting { pid: 100 });
        let context = ContextHandles::new(Some(backend), ConfigEpoch::unpublished())
            .install(extensions, mount, no_node_name())
            .await;
        let door = Door {
            families: mount.families(FAMILIES),
            context: Some(Arc::new(context)),
            presents: Presents::ReplayKey,
        };
        let relay = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind the relay stub");
        let target = relay.local_addr().expect("the relay address");
        let relayed = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&relayed);
        let stub = axum::Router::new().route(
            "/mcp",
            axum::routing::post(
                move |headers: axum::http::HeaderMap, body: Bytes| async move {
                    let header = |name| headers.get(name).and_then(|value| value.to_str().ok());
                    let message: Value =
                        serde_json::from_slice(&body).expect("the relayed request is JSON");
                    if message["method"] == "tools/call" {
                        counted.fetch_add(1, Ordering::Relaxed);
                    }
                    let relayed = json!({"jsonrpc": "2.0", "id": 2, "result": {
                        "content": [{"type": "text", "text": "relayed"}], "isError": false,
                    }});
                    stub_answer(
                        &message,
                        header("authorization"),
                        header("mcp-session-id"),
                        &relayed,
                    )
                    .map(Body::new)
                },
            ),
        );
        let relay_task = tokio::spawn(async move { axum::serve(relay, stub).await });
        let home = tempfile::tempdir().expect("a door home");
        let (addr, door_task) = session_door(&door, target, home.path()).await;
        let invocation = json!({
            "tool": "call_tool",
            "arguments": {
                "server_name": OPS_SERVER, "tool_name": "get_task_stats",
                "arguments": {"project": CALLER_PROJECT},
            },
        });
        let answer = session_call_as(addr, &addr.to_string(), &invocation).await;
        door_task.abort();
        relay_task.abort();
        let answer = answer.expect("the relayed call answers");
        assert_eq!(relayed.load(Ordering::Relaxed), 1, "{answer}");
        assert_eq!(
            answer["result"]["content"][0]["text"], "relayed",
            "{answer}"
        );
    });
}
