//! Operator caller parity without the worker's context endpoint.

use anyhow::{Context, Result};
use gobby_daemon::mcp::surface::McpTransport;
use serde_json::Value;
use uuid::Uuid;

use super::{
    CALLER_PROJECT, CLASS_A_USER, Ctx, Fixture, Hub, NATIVE, OTHER_PROJECT, Reply, Req, allow,
    json, ok,
};
use crate::mcp_intercept::{Probe, send};

const SESSION: &str = "x-gobby-session-id";
const PROJECT: &str = "x-gobby-caller-project-id";
const TARGET: &str = "x-gobby-project-id";
const TERMINAL: &str = "x-gobby-terminal-context";
const TERMINAL_IDENTITY: &str = r#"{"parent_pid":4242,"tty":"fixture-operator-tty"}"#;
const TERMINAL_BACKFILL: &str =
    r#"{"parent_pid":4242,"tty":"fixture-operator-tty","term_program":"fixture-terminal"}"#;
const LOGIN_TOKEN: &str = "fixture-operator-caller-login-token";

fn operator_hub() -> Hub {
    let hub = Hub::start();
    hub.class_a_session(LOGIN_TOKEN);
    hub
}

fn as_operator(call: Req) -> Req {
    call.without("authorization")
        .set("cookie", &format!("gobby_session={LOGIN_TOKEN}"))
}

async fn seed_terminal(hub: &Hub, project: &str) -> Result<Uuid> {
    let id = Uuid::new_v4();
    let project = Uuid::parse_str(project)?;
    let owner = Uuid::parse_str(CLASS_A_USER)?;
    let terminal: serde_json::Value = serde_json::from_str(TERMINAL_IDENTITY)?;
    let client = hub.pool.get().await?;
    client
        .execute(
            "INSERT INTO machines (id, owner_user_id) VALUES ($1, $2)",
            &[&id, &owner],
        )
        .await?;
    client
        .execute(
            "INSERT INTO sessions (id, machine_id, external_id, source, project_id, status, session_type, terminal_context)
             VALUES ($1, $1, $2, 'codex', $3, 'active', 'terminal', $4)",
            &[&id, &id.to_string(), &project, &terminal],
        )
        .await?;
    Ok(id)
}

fn wrapped_call() -> Req {
    Req::call(NATIVE, "native_tool", json!({}))
        .wrapped()
        .set(PROJECT, CALLER_PROJECT)
}

fn worker_context_unavailable(fixture: &Fixture) {
    fixture.context(Ctx::Status(
        503,
        json!({"detail": "fixture worker unavailable"}),
    ));
}

fn allow_bound(fixture: &Fixture, session: Uuid) {
    fixture.decide(allow(
        NATIVE,
        "native_tool",
        json!({}),
        json!({
            "effective_session_id": session,
            "dispatch_project_id": CALLER_PROJECT,
        }),
    ));
}

fn session_required(terminal_context_seen: bool) -> Reply {
    Reply {
        status: 409,
        body: json!({"detail": {
            "success": false,
            "error_code": "SESSION_REQUIRED",
            "error": "Wrapper caller session could not be resolved",
            "terminal_context_seen": terminal_context_seen,
        }}),
    }
}

#[test]
fn explicit_session_wins_over_terminal_identity() -> Result<()> {
    let hub = operator_hub();
    hub.runtime.block_on(async {
        let explicit = seed_terminal(&hub, CALLER_PROJECT).await?;
        seed_terminal(&hub, CALLER_PROJECT).await?;
        let fixture = Fixture::operator_caller(&hub).await;
        worker_context_unavailable(&fixture);
        allow_bound(&fixture, explicit);
        let reply = fixture
            .send(
                &as_operator(wrapped_call())
                    .set(SESSION, &explicit.to_string())
                    .set(TERMINAL, TERMINAL_BACKFILL),
            )
            .await;
        assert_eq!(reply, ok(json!({"success": true, "result": {"echo": {}}})));
        assert_eq!(
            fixture.log.handed(),
            [(
                Some(explicit.to_string()),
                Some(CALLER_PROJECT.to_owned()),
                json!({})
            )]
        );
        assert!(fixture.log.contexts().is_empty());
        let program: String = hub
            .pool
            .get()
            .await?
            .query_one(
                "SELECT terminal_context->>'term_program' FROM sessions WHERE id = $1",
                &[&explicit],
            )
            .await?
            .try_get(0)?;
        assert_eq!(program, "fixture-terminal");
        Ok(())
    })
}

#[test]
fn mcp_uses_the_outer_selector_and_refuses_malformed_selectors_without_relay() -> Result<()> {
    let hub = operator_hub();
    hub.runtime.block_on(async {
        let selected = seed_terminal(&hub, CALLER_PROJECT).await?;
        let other = seed_terminal(&hub, CALLER_PROJECT).await?;
        let fixture = Fixture::operator_caller(&hub).await;
        worker_context_unavailable(&fixture);
        allow_bound(&fixture, selected);
        assert!(fixture.open_operator_mcp_entry(LOGIN_TOKEN));
        for (id, selector, is_error) in [(1, json!(selected), false), (2, json!([selected]), true)]
        {
            let request = Probe::post(&json!({
                "jsonrpc": "2.0", "id": id, "method": "tools/call",
                "params": {"name": "call_tool", "arguments": {
                    "server_name": NATIVE, "tool_name": "native_tool", "session_id": selector,
                }},
            }))
            .without("authorization")
            .set("cookie", &format!("gobby_session={LOGIN_TOKEN}"))
            .set(SESSION, &other.to_string());
            let reply = send(&fixture.door, &request).await;
            assert_eq!(reply.status, 200);
            let data = reply
                .body
                .lines()
                .find_map(|line| line.strip_prefix("data: "))
                .context("native MCP SSE tool result")?;
            let reply: Value = serde_json::from_str(data)?;
            assert_eq!(reply["id"], id);
            assert_eq!(reply["result"]["isError"], is_error);
            if is_error {
                assert_eq!(
                    reply["result"]["content"][0]["text"],
                    "Error: session_id must be a string"
                );
            }
        }
        assert_eq!(
            fixture.log.handed(),
            [(
                Some(selected.to_string()),
                Some(CALLER_PROJECT.to_owned()),
                json!({})
            )]
        );
        assert!(fixture.log.contexts().is_empty());
        Ok(())
    })
}

#[test]
fn mcp_api_key_selects_the_wrapper_session_without_worker_context() -> Result<()> {
    let hub = operator_hub();
    hub.runtime.block_on(async {
        let selected = seed_terminal(&hub, CALLER_PROJECT).await?;
        let fixture = Fixture::operator_caller(&hub).await;
        worker_context_unavailable(&fixture);
        allow_bound(&fixture, selected);
        assert!(fixture.open_mcp_entry());
        let reply = send(
            &fixture.door,
            &Probe::post(&json!({
                "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {"name": "call_tool", "arguments": {
                    "server_name": NATIVE, "tool_name": "native_tool", "session_id": selected,
                }},
            })),
        )
        .await;
        assert_eq!(reply.status, 200);
        let data = reply
            .body
            .lines()
            .find_map(|line| line.strip_prefix("data: "))
            .context("native MCP SSE tool result")?;
        let result: Value = serde_json::from_str(data)?;
        assert_eq!(result["result"]["isError"], false);
        assert_eq!(
            fixture.log.handed(),
            [(
                Some(selected.to_string()),
                Some(CALLER_PROJECT.to_owned()),
                json!({})
            )]
        );
        assert!(fixture.log.contexts().is_empty());
        Ok(())
    })
}

#[test]
fn native_transport_resolves_each_wrapper_caller_on_the_same_transport() -> Result<()> {
    let hub = operator_hub();
    hub.runtime.block_on(async {
        let first = seed_terminal(&hub, CALLER_PROJECT).await?;
        let second = seed_terminal(&hub, CALLER_PROJECT).await?;
        let fixture =
            Fixture::verified_agent_caller_with_transport(&hub, McpTransport::Native).await;
        worker_context_unavailable(&fixture);
        let opened = send(
            &fixture.door,
            &Probe::post(&json!({
                "jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": {"protocolVersion": "2025-06-18", "capabilities": {},
                           "clientInfo": {"name": "fixture", "version": "1"}}
            }))
            .without("mcp-session-id"),
        )
        .await;
        assert_eq!(opened.status, 200, "open the workerless transport");
        let id = opened
            .headers
            .iter()
            .find_map(|(header, value)| (header == "mcp-session-id").then_some(value.as_str()))
            .context("issued transport ID")?;
        assert_eq!(
            send(
                &fixture.door,
                &Probe::post(&json!({
                    "jsonrpc": "2.0", "method": "notifications/initialized"
                }))
                .set("mcp-session-id", id)
            )
            .await
            .status,
            202
        );

        for (id_number, session) in [(2, first), (3, second)] {
            allow_bound(&fixture, session);
            let call = json!({
                "jsonrpc": "2.0", "id": id_number, "method": "tools/call",
                "params": {"name": "call_tool", "arguments": {
                    "server_name": NATIVE, "tool_name": "native_tool", "session_id": session,
                }},
            });
            let reply = send(&fixture.door, &Probe::post(&call).set("mcp-session-id", id)).await;
            assert_eq!(reply.status, 200);
            let data = reply
                .body
                .lines()
                .find_map(|line| line.strip_prefix("data: "))
                .context("native MCP SSE tool result")?;
            let result: Value = serde_json::from_str(data)?;
            assert_eq!(result["id"], id_number);
            assert_eq!(result["result"]["isError"], false);
        }
        let ops = fixture.log.ops();
        let before: Vec<_> = ops.iter().filter(|op| op["phase"] == "before").collect();
        assert_eq!(before.len(), 2);
        for (op, session) in before.into_iter().zip([first, second]) {
            assert_eq!(op["session_id"], json!(session));
            assert_eq!(op["project_id"], CALLER_PROJECT);
        }
        assert_eq!(
            fixture.log.handed(),
            [first, second].map(|session| (
                Some(session.to_string()),
                Some(CALLER_PROJECT.to_owned()),
                json!({})
            ))
        );
        assert!(fixture.log.contexts().is_empty());
        assert!(fixture.log.relays().is_empty());
        Ok(())
    })
}

#[test]
fn terminal_header_resolves_the_unique_live_session() -> Result<()> {
    let hub = operator_hub();
    hub.runtime.block_on(async {
        let terminal = seed_terminal(&hub, CALLER_PROJECT).await?;
        let fixture = Fixture::operator_caller(&hub).await;
        worker_context_unavailable(&fixture);
        allow_bound(&fixture, terminal);
        let reply = fixture
            .send(&as_operator(wrapped_call()).set(TERMINAL, TERMINAL_IDENTITY))
            .await;
        assert_eq!(reply, ok(json!({"success": true, "result": {"echo": {}}})));
        assert_eq!(
            fixture.log.handed(),
            [(
                Some(terminal.to_string()),
                Some(CALLER_PROJECT.to_owned()),
                json!({})
            )]
        );
        assert!(fixture.log.contexts().is_empty());
        Ok(())
    })
}

#[test]
fn malformed_terminal_header_refuses_even_with_a_valid_session() -> Result<()> {
    let hub = operator_hub();
    hub.runtime.block_on(async {
        let session = seed_terminal(&hub, CALLER_PROJECT).await?;
        let fixture = Fixture::operator_caller(&hub).await;
        worker_context_unavailable(&fixture);
        let reply = fixture
            .send(
                &as_operator(wrapped_call())
                    .set(SESSION, &session.to_string())
                    .set(TERMINAL, "{"),
            )
            .await;
        assert_eq!(reply, session_required(true));
        assert!(fixture.log.events().is_empty());
        Ok(())
    })
}

#[test]
fn ambiguous_terminal_context_never_dispatches() -> Result<()> {
    let hub = operator_hub();
    hub.runtime.block_on(async {
        seed_terminal(&hub, CALLER_PROJECT).await?;
        seed_terminal(&hub, CALLER_PROJECT).await?;
        let fixture = Fixture::operator_caller(&hub).await;
        worker_context_unavailable(&fixture);
        let reply = fixture
            .send(&as_operator(wrapped_call()).set(TERMINAL, TERMINAL_IDENTITY))
            .await;
        assert_eq!(reply, session_required(true));
        assert!(fixture.log.events().is_empty());
        Ok(())
    })
}

#[test]
fn terminal_context_cannot_select_a_foreign_project() -> Result<()> {
    let hub = operator_hub();
    hub.runtime.block_on(async {
        seed_terminal(&hub, OTHER_PROJECT).await?;
        let fixture = Fixture::operator_caller(&hub).await;
        worker_context_unavailable(&fixture);
        let reply = fixture
            .send(&as_operator(wrapped_call()).set(TERMINAL, TERMINAL_IDENTITY))
            .await;
        assert_eq!(reply, session_required(true));
        assert!(fixture.log.events().is_empty());
        Ok(())
    })
}

#[test]
fn wrapper_without_a_selector_requires_a_session() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::operator_caller(&hub).await;
        worker_context_unavailable(&fixture);
        assert_eq!(fixture.send(&wrapped_call()).await, session_required(false));
        assert!(fixture.log.events().is_empty());
    });
}

#[test]
fn unknown_explicit_session_never_becomes_unbound() {
    let hub = operator_hub();
    hub.runtime.block_on(async {
        let fixture = Fixture::operator_caller(&hub).await;
        let call = as_operator(Req::call(NATIVE, "native_tool", json!({})))
            .set(SESSION, &Uuid::new_v4().to_string());
        assert_eq!(fixture.send(&call).await, session_required(false));
        assert!(fixture.log.events().is_empty());
    });
}

#[test]
fn request_without_a_selector_stays_unbound() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::operator_caller(&hub).await;
        worker_context_unavailable(&fixture);
        let call = Req::call(NATIVE, "native_tool", json!({}));
        assert_eq!(
            fixture.send(&call).await,
            ok(json!({"success": true, "result": {"echo": {}}}))
        );
        assert_eq!(fixture.log.handed().len(), 1);
        assert!(fixture.log.handed()[0].0.is_none());
        assert!(fixture.log.contexts().is_empty());
    });
}

/// Only the body's project or a header gives a Native handler a project. The global scope and
/// a query's project settle the request alone.
#[test]
fn a_native_call_runs_without_a_project_unless_its_body_or_a_header_names_one() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::operator_caller(&hub).await;
        worker_context_unavailable(&fixture);
        let call = |target: &str, extra: Value| {
            let mut body =
                json!({"server_name": NATIVE, "tool_name": "native_tool", "arguments": {}});
            for (key, value) in extra.as_object().expect("selectors") {
                body[key.as_str()] = value.clone();
            }
            Req::post(target, &body)
        };
        let path = "/api/mcp/tools/call";
        let unknown = Uuid::new_v4().to_string();
        for (request, project) in [
            (call(path, json!({})), None),
            (call(path, json!({"scope": "global"})), None),
            (call(path, json!({"scope": "elsewhere"})), None),
            (
                call(&format!("{path}?project_id={OTHER_PROJECT}"), json!({})),
                None,
            ),
            (
                call(path, json!({"project_id": OTHER_PROJECT})),
                Some(OTHER_PROJECT),
            ),
            (
                call(path, json!({"project_id": unknown})).set(TARGET, CALLER_PROJECT),
                Some(CALLER_PROJECT),
            ),
        ] {
            let ran = fixture.log.handed().len();
            assert_eq!(
                fixture.send(&request).await,
                ok(json!({"success": true, "result": {"echo": {}}}))
            );
            assert_eq!(
                fixture.log.handed()[ran..],
                [(None, project.map(str::to_owned), json!({}))]
            );
        }
        let ran = fixture.log.handed().len();
        for request in [
            call(path, json!({"project_id": unknown})),
            call(path, json!({"project_id": "fixture-other"})),
            call(&format!("{path}?project_id={unknown}"), json!({})),
            call(path, json!({"scope": "project"})),
        ] {
            let reply = fixture.send(&request).await;
            assert_eq!(reply.status, 400);
            assert_eq!(
                reply.body,
                json!({"detail": {
                    "success": false,
                    "error": "project_scope_unresolved",
                    "error_code": "project_scope_unresolved",
                }})
            );
        }
        assert_eq!(
            fixture.log.handed().len(),
            ran,
            "a refused call runs nothing"
        );
        assert!(fixture.log.contexts().is_empty());
    });
}

#[test]
fn unavailable_session_store_never_turns_a_selector_into_unbound() -> Result<()> {
    let hub = operator_hub();
    hub.runtime.block_on(async {
        let session = seed_terminal(&hub, CALLER_PROJECT).await?;
        let fixture = Fixture::operator_caller(&hub).await;
        worker_context_unavailable(&fixture);
        let mut leases = Vec::new();
        for _ in 0..hub.pool.status().max_size {
            leases.push(hub.pool.get().await?);
        }
        let call = as_operator(Req::call(NATIVE, "native_tool", json!({})))
            .set(SESSION, &session.to_string());
        let reply = fixture.send(&call).await;
        assert_eq!(reply.status, 503);
        assert_eq!(reply.body["status"], "unavailable");
        assert!(
            fixture.log.events().is_empty(),
            "no worker or native dispatch"
        );
        drop(leases);
        Ok(())
    })
}
