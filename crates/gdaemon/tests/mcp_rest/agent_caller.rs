//! Native caller identity for REST and the existing HTTP MCP admission boundary.

use anyhow::Result;
use gobby_core::mcp::ToolCaller;
use gobby_daemon::mcp::surface::McpTransport;
use gobby_test_support::credentials::{AgentTokenClaims, mint_agent_token};

use super::{
    AGENT_MACHINE, AGENT_SESSION, CALLER_PROJECT, CLASS_A_USER, Ctx, Fixture, Hub, NATIVE,
    OTHER_PROJECT, Req, SIGNING_KEY, agent_bearer, allow, json, ok,
};
use crate::mcp_intercept::{Probe, send};

const RUN: &str = "4b000000-0000-4000-8000-000000000001";
const CHILD: &str = "4b000000-0000-4000-8000-000000000002";

pub(super) async fn seed_session(hub: &Hub) -> Result<()> {
    let client = hub.pool.get().await?;
    client
        .execute(
            "INSERT INTO users (id, email, name, password_hash)
             VALUES ($1::text::uuid, 'native-agent@example.test', 'Fixture', 'fixture')",
            &[&CLASS_A_USER],
        )
        .await?;
    client
        .execute(
            "INSERT INTO machines (id, owner_user_id) VALUES ($1::text::uuid, $2::text::uuid)",
            &[&AGENT_MACHINE, &CLASS_A_USER],
        )
        .await?;
    client
        .execute(
            "INSERT INTO sessions (id, machine_id, external_id, source, project_id, status, session_type)
             VALUES ($1::text::uuid, $2::text::uuid, 'rest-agent-session', 'codex', $3::text::uuid,
                     'active', 'terminal')",
            &[&AGENT_SESSION, &AGENT_MACHINE, &CALLER_PROJECT],
        )
        .await?;
    Ok(())
}

pub(super) async fn bind_run(hub: &Hub, run: &str, child: &str) -> Result<()> {
    let db = hub.pool.get().await?;
    db.execute(
        "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id, provider, prompt, status)
         VALUES ($1::text::uuid, $2::text::uuid, $3::text::uuid, $4::text::uuid, 'codex', 'fixture', 'running')",
        &[&run, &AGENT_MACHINE, &AGENT_SESSION, &child],
    )
    .await?;
    db.execute(
        "UPDATE sessions SET agent_run_id = $1::text::uuid WHERE id = $2::text::uuid",
        &[&run, &child],
    )
    .await?;
    Ok(())
}

fn rest_call() -> Req {
    Req::call(NATIVE, "native_tool", json!({}))
        .wrapped()
        .agent()
}

fn run_bearer() -> String {
    let token = mint_agent_token(
        &SIGNING_KEY,
        &AgentTokenClaims {
            session_id: AGENT_SESSION,
            project_id: CALLER_PROJECT,
            machine_id: AGENT_MACHINE,
            iat: 1_700_000_000,
            exp: 4_000_000_000,
            agent_run_id: Some(RUN),
            managed_execution_id: None,
            kind: Some("agent_run"),
        },
    );
    format!("Bearer {token}")
}

#[test]
fn a_verified_session_bearer_dispatches_without_worker_caller_context() -> Result<()> {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        seed_session(&hub).await?;
        let fixture = Fixture::verified_agent_caller(&hub).await;
        fixture.context(Ctx::Status(503, json!({"detail": "worker unavailable"})));
        fixture.decide(allow(
            NATIVE,
            "native_tool",
            json!({}),
            json!({"effective_session_id": AGENT_SESSION, "dispatch_project_id": CALLER_PROJECT}),
        ));

        let reply = fixture.send(&rest_call()).await;

        assert_eq!(reply, ok(json!({"success": true, "result": {"echo": {}}})));
        assert_eq!(
            fixture.log.handed(),
            [(
                Some(AGENT_SESSION.to_owned()),
                Some(CALLER_PROJECT.to_owned()),
                json!({}),
            )]
        );
        assert!(matches!(
            fixture.log.callers().as_slice(),
            [Some(ToolCaller::Session { session_id, project_id, .. })]
                if session_id == AGENT_SESSION && project_id == CALLER_PROJECT
        ));
        assert!(fixture.log.contexts().is_empty());
        assert!(fixture.log.relays().is_empty());
        Ok(())
    })
}

#[test]
fn a_session_bearer_cannot_replace_its_project_header() -> Result<()> {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        seed_session(&hub).await?;
        let fixture = Fixture::verified_agent_caller(&hub).await;
        let request = rest_call().set("x-gobby-caller-project-id", OTHER_PROJECT);

        let reply = fixture.send(&request).await;

        assert_eq!(reply.status, 401);
        assert_eq!(
            reply.body,
            json!({"error": "Request rejected", "code": "identity_mismatch"})
        );
        assert!(fixture.log.handed().is_empty());
        assert!(fixture.log.contexts().is_empty());
        assert!(fixture.log.relays().is_empty());
        Ok(())
    })
}

#[test]
fn a_foreign_session_binding_and_a_missing_session_give_the_same_refusal() -> Result<()> {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        seed_session(&hub).await?;
        let fixture = Fixture::verified_agent_caller(&hub).await;
        let db = hub.pool.get().await?;
        db.execute(
            "UPDATE sessions SET project_id = $1::text::uuid WHERE id = $2::text::uuid",
            &[&OTHER_PROJECT, &AGENT_SESSION],
        )
        .await?;
        let foreign = fixture.send(&rest_call()).await;
        db.execute(
            "DELETE FROM sessions WHERE id = $1::text::uuid",
            &[&AGENT_SESSION],
        )
        .await?;
        let missing = fixture.send(&rest_call()).await;

        assert_eq!(foreign, missing);
        assert_eq!(foreign.status, 401);
        assert_eq!(
            foreign.body,
            json!({"error": "Request rejected", "code": "run_inactive"})
        );
        assert!(fixture.log.handed().is_empty());
        assert!(fixture.log.contexts().is_empty());
        assert!(fixture.log.relays().is_empty());
        Ok(())
    })
}

#[test]
fn an_agent_run_bearer_dispatches_as_its_bound_successor() -> Result<()> {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        seed_session(&hub).await?;
        let db = hub.pool.get().await?;
        db.execute(
            "INSERT INTO sessions (id, machine_id, external_id, source, project_id, status, session_type)
             VALUES ($1::text::uuid, $2::text::uuid, 'rest-agent-child', 'codex', $3::text::uuid,
                     'active', 'terminal')",
            &[&CHILD, &AGENT_MACHINE, &CALLER_PROJECT],
        )
        .await?;
        drop(db);
        bind_run(&hub, RUN, CHILD).await?;
        let fixture = Fixture::verified_agent_caller(&hub).await;
        fixture.context(Ctx::Status(503, json!({"detail": "worker unavailable"})));
        fixture.decide(allow(
            NATIVE,
            "native_tool",
            json!({}),
            json!({"effective_session_id": CHILD, "dispatch_project_id": CALLER_PROJECT}),
        ));
        let request = rest_call()
            .set("authorization", &run_bearer())
            .set("x-gobby-agent-run-id", RUN);

        let reply = fixture.send(&request).await;

        assert_eq!(reply, ok(json!({"success": true, "result": {"echo": {}}})));
        assert_eq!(
            fixture.log.handed(),
            [(
                Some(CHILD.to_owned()),
                Some(CALLER_PROJECT.to_owned()),
                json!({}),
            )]
        );
        assert!(matches!(
            fixture.log.callers().as_slice(),
            [Some(ToolCaller::Agent { session_id, project_id, agent_run_id: Some(run), .. })]
                if session_id == AGENT_SESSION && project_id == CALLER_PROJECT && run == RUN
        ));
        assert!(fixture.log.contexts().is_empty());
        assert!(fixture.log.relays().is_empty());
        Ok(())
    })
}

#[test]
fn http_mcp_preserves_the_session_and_agent_run_bearer_route_refusal() -> Result<()> {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        seed_session(&hub).await?;
        let call = json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "call_tool", "arguments": {
                "server_name": NATIVE, "tool_name": "native_tool", "session_id": AGENT_SESSION,
            }},
        });
        for transport in [McpTransport::Proxy, McpTransport::Native] {
            let fixture = Fixture::verified_agent_caller_with_transport(&hub, transport).await;
            for bearer in [agent_bearer(&SIGNING_KEY), run_bearer()] {
                let request = Probe::post(&call)
                    .set("authorization", &bearer)
                    .set("x-gobby-session-id", AGENT_SESSION)
                    .set("x-gobby-caller-project-id", CALLER_PROJECT);
                let reply = send(&fixture.door, &request).await;
                assert_eq!(reply.status, 401, "{transport:?}");
                assert_eq!(
                    serde_json::from_str::<serde_json::Value>(&reply.body)?,
                    json!({"error": "Request rejected", "code": "route_not_permitted"})
                );
                assert!(
                    !reply
                        .headers
                        .iter()
                        .any(|(name, _)| name == "mcp-session-id")
                );
            }
            assert!(fixture.log.handed().is_empty());
            assert!(fixture.log.contexts().is_empty());
            assert!(fixture.log.relays().is_empty());
        }
        Ok(())
    })
}
