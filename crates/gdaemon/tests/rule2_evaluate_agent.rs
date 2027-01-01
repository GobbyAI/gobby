//! Read-only agent evaluation contracts for the workflow registry.

#![cfg(unix)]

use anyhow::{Context, Result};
use axum::Router;
use axum::http::{Method, StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::post;
use bytes::Bytes;
use gobby_core::mcp::{ToolCaller, ToolContext};
use gobby_core::route_family::BoxFut;
use gobby_daemon::mcp::routing::{Backend, BackendTable, Dispatch};
use gobby_workflows::registry::{AgentMcpInventory, AgentMcpInventoryReader};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use tracing::instrument::WithSubscriber;

use super::rule2_support::{Fixture, InventoryPolicy};
use crate::mcp_intercept::CALLER_PROJECT;

const SERVER: &str = "gobby-workflows";
const TOOL: &str = "evaluate_agent";
const ROUTE: &str = "/api/mcp/gobby-workflows/tools/evaluate_agent";
const NO_STEPS: &str = "synthetic-eval-no-steps";
const MISSING: &str = "synthetic-eval-missing";
const INLINE: &str = "synthetic-eval-inline";
const INVALID: &str = "synthetic-eval-invalid-gate";
const INVENTORY_SENTINEL: &str = "synthetic inventory provider diagnostic 9f4b";

fn operator() -> ToolContext {
    ToolContext {
        caller: Some(ToolCaller::ApiKey {
            user_id: "2a400000-0000-4000-8000-000000000001".into(),
        }),
        project_id: Some(CALLER_PROJECT.into()),
        ..ToolContext::default()
    }
}

#[derive(Clone, Default)]
struct ProjectQueries(Arc<Mutex<Vec<String>>>);

impl ProjectQueries {
    fn lock(&self) -> std::sync::LockResult<MutexGuard<'_, Vec<String>>> {
        self.0.lock()
    }

    fn into_inner(self) -> Result<Vec<String>> {
        Ok(self
            .lock()
            .map_err(|_| anyhow::anyhow!("poisoned inventory fixture"))?
            .clone())
    }
}

struct CountingInventory {
    failure: Option<String>,
    project_queries: ProjectQueries,
}

impl AgentMcpInventoryReader for CountingInventory {
    fn read<'a>(&'a self, project_id: &'a str) -> BoxFut<'a, Result<AgentMcpInventory, String>> {
        Box::pin(async move {
            self.project_queries
                .lock()
                .expect("project inventory queries")
                .push(project_id.into());
            self.failure
                .clone()
                .map_or_else(|| Ok(AgentMcpInventory::default()), Err)
        })
    }
}

async fn open_inventory_fixture(
    failure: Option<&str>,
    project_queries: &ProjectQueries,
) -> Result<Fixture> {
    Fixture::open_with_agent_inventory(Some(Arc::new(CountingInventory {
        failure: failure.map(str::to_owned),
        project_queries: project_queries.clone(),
    })))
    .await
}

async fn seed_agent(fixture: &Fixture, name: &str, definition: &Value) -> Result<()> {
    let mut client = fixture.pool.get().await?;
    let transaction = client.transaction().await?;
    let mut parent = definition
        .as_object()
        .context("agent fixture object")?
        .clone();
    let workflow = parent.remove("step_workflow");
    parent
        .entry("workflows")
        .or_insert_with(|| json!({"rule_selectors": {}}));
    let parent = Value::Object(parent);
    let row = transaction
        .query_one(
            "INSERT INTO agent_definitions (id, name, enabled, source, tags, definition_json) \
             VALUES (gen_random_uuid(), $1, true, 'installed', '[]'::jsonb, $2) RETURNING id",
            &[&name, &parent],
        )
        .await?;
    if let Some(workflow) = workflow {
        let parent_id: uuid::Uuid = row.get(0);
        let exit_condition = workflow["exit_condition"].as_str();
        transaction
            .execute(
                "INSERT INTO agent_step_workflows \
                 (id, agent_definition_id, steps_json, variables_json, exit_condition) \
                 VALUES (gen_random_uuid(), $1, $2, $3, $4)",
                &[
                    &parent_id,
                    &workflow["steps"],
                    &workflow["variables"],
                    &exit_condition,
                ],
            )
            .await?;
    }
    transaction.commit().await?;
    Ok(())
}

async fn persisted_state(fixture: &Fixture) -> Result<Value> {
    let client = fixture.pool.get().await?;
    let row = client
        .query_one(
            "SELECT jsonb_build_object(\
              'agents', (SELECT jsonb_agg(to_jsonb(a) ORDER BY id) FROM agent_definitions a), \
              'workflows', (SELECT jsonb_agg(to_jsonb(w) ORDER BY id) FROM agent_step_workflows w), \
              'instances', (SELECT jsonb_agg(to_jsonb(i) ORDER BY id) FROM agent_step_instances i), \
              'variables', (SELECT jsonb_agg(to_jsonb(v) ORDER BY session_id) FROM session_variables v), \
              'revisions', (SELECT jsonb_agg(to_jsonb(r) ORDER BY domain) FROM definition_revisions r), \
              'audit', (SELECT count(*) FROM workflow_audit_log) \
            )",
            &[],
        )
        .await?;
    Ok(row.get(0))
}

fn empty_evaluation(name: &str, valid: bool, item: Value) -> Value {
    json!({
        "valid": valid,
        "items": [item],
        "workflow_name": name,
        "step_trace": [],
        "lifecycle_path": [],
        "variables_declared": [],
    })
}

#[tokio::test]
async fn evaluate_agent_missing_and_no_step_envelopes() -> Result<()> {
    let project_queries = ProjectQueries::default();
    let fixture = open_inventory_fixture(None, &project_queries).await?;
    seed_agent(
        &fixture,
        NO_STEPS,
        &json!({"name": NO_STEPS, "prompts": {"agent": "Synthetic fixture."}, "enabled": true}),
    )
    .await?;
    let before = persisted_state(&fixture).await?;
    let mut revisions = fixture.watch_revisions().await?;

    for (name, valid, level, code, message) in [
        (
            MISSING,
            false,
            "error",
            "AGENT_NOT_FOUND",
            format!("Agent '{MISSING}' not found"),
        ),
        (
            NO_STEPS,
            true,
            "info",
            "NO_STEP_WORKFLOW",
            format!("Agent '{NO_STEPS}' has no step workflow"),
        ),
    ] {
        let evaluated = fixture
            .registry
            .call(SERVER, TOOL, operator(), json!({"name": name}))
            .await;
        assert!(
            evaluated.is_ok(),
            "native evaluation for {name}: {evaluated:?}"
        );
        let evaluated = evaluated?;
        let item = json!({
            "layer": "structure",
            "level": level,
            "code": code,
            "message": message,
        });
        assert_eq!(evaluated, empty_evaluation(name, valid, item), "{name}");
        if name == MISSING {
            assert!(
                project_queries
                    .lock()
                    .expect("project inventory queries")
                    .is_empty()
            );
        }
    }
    assert_eq!(
        project_queries
            .into_inner()
            .expect("project inventory queries"),
        [CALLER_PROJECT]
    );
    assert_eq!(persisted_state(&fixture).await?, before);
    assert!(revisions.through_fence().await?.is_empty());
    assert!(fixture.frames().is_empty());
    assert_eq!(fixture.relays(), 0);
    Ok(())
}

#[tokio::test]
async fn evaluate_agent_answers_an_unstored_default() -> Result<()> {
    let project_queries = ProjectQueries::default();
    let fixture = open_inventory_fixture(None, &project_queries).await?;
    let evaluated = fixture
        .registry
        .call(SERVER, TOOL, operator(), json!({"name": "default"}))
        .await?;
    let item = json!({
        "layer": "structure",
        "level": "info",
        "code": "NO_STEP_WORKFLOW",
        "message": "Agent 'default' has no step workflow",
    });
    assert_eq!(evaluated, empty_evaluation("default", true, item));
    Ok(())
}

#[tokio::test]
async fn evaluate_agent_lints_top_level_inline_and_handlers_without_execution() -> Result<()> {
    let project_queries = ProjectQueries::default();
    let fixture = open_inventory_fixture(None, &project_queries).await?;
    let mut revisions = fixture.watch_revisions().await?;
    let definition = json!({
        "name": INLINE,
        "prompts": {"agent": "Synthetic fixture."},
        "blocked_tools": ["synthetic-unknown-tool"],
        "step_workflow": {
            "variables": {"zeta": true, "alpha": false},
            "exit_condition": "current_step == 'done'",
            "steps": [
                {
                    "name": "start",
                    "on_enter": [{"type": "set_variable", "name": "zeta", "value": false}],
                    "transitions": [
                        {"to": "absent", "when": "unknown_context"},
                        {"to": "done", "when": "True"}
                    ],
                    "on_mcp_success": [{
                        "server": "synthetic-unlisted-server",
                        "tool": "synthetic-tool",
                        "action": "set_variable",
                        "name": "alpha",
                        "value": true
                    }]
                },
                {"name": "done"},
                {"name": "unreachable"}
            ]
        }
    });
    seed_agent(&fixture, INLINE, &definition).await?;
    let before = persisted_state(&fixture).await?;
    let evaluated = fixture
        .registry
        .call(SERVER, TOOL, operator(), json!({"name": INLINE}))
        .await
        .context("native inline agent evaluation")?;
    assert_eq!(evaluated["valid"], false);
    assert_eq!(evaluated["workflow_name"], INLINE);
    assert_eq!(evaluated["variables_declared"], json!(["zeta", "alpha"]));
    assert_eq!(evaluated["lifecycle_path"], json!(["start", "done"]));

    let items = evaluated["items"].as_array().context("evaluation items")?;
    let codes: Vec<_> = items
        .iter()
        .filter_map(|item| item["code"].as_str())
        .collect();
    assert!(
        codes
            == [
                "UNKNOWN_NATIVE_TOOL",
                "ACTION_NOT_EXECUTED",
                "CONDITION_UNKNOWN_NAME",
                "UNDEFINED_TRANSITION_TARGET",
                "UNREACHABLE_STEP",
                "DEAD_END_STEP",
                "MISSING_FAILURE_ROUTE",
                "UNKNOWN_MCP_HANDLER_TARGET",
            ],
        "{items:?}"
    );
    assert_eq!(items[0]["level"], "error");
    assert_eq!(
        items[0]["detail"],
        json!({
            "owner": format!("Agent '{INLINE}'"),
            "field": "blocked_tools",
            "ref": "synthetic-unknown-tool",
        })
    );
    assert_eq!(items[1]["level"], "warning");
    assert_eq!(
        items[1]["detail"],
        json!({"step": "start", "field": "on_enter", "action_count": 1})
    );
    assert_eq!(items[2]["level"], "warning");
    assert_eq!(
        items[2]["detail"],
        json!({
            "condition": "unknown_context",
            "condition_type": "transition",
            "step": "start",
            "names": ["unknown_context"],
        })
    );
    assert_eq!(items[3]["level"], "error");
    assert_eq!(items[3]["detail"], json!({"from": "start", "to": "absent"}));
    for diagnostic in &items[4..6] {
        assert_eq!(diagnostic["level"], "warning");
        assert_eq!(diagnostic["detail"], json!({"step": "unreachable"}));
    }
    let handler = items
        .iter()
        .find(|item| item["code"] == "UNKNOWN_MCP_HANDLER_TARGET")
        .context("unknown handler target diagnostic")?;
    assert_eq!(handler["layer"], "semantics");
    assert_eq!(handler["level"], "warning");
    assert_eq!(
        handler["detail"],
        json!({
            "step": "start",
            "server": "synthetic-unlisted-server",
            "ref": "synthetic-unlisted-server:synthetic-tool",
        })
    );

    let trace = evaluated["step_trace"].as_array().context("step trace")?;
    assert_eq!(trace.len(), 3);
    assert_eq!(
        trace[0],
        json!({
            "name": "start",
            "description": null,
            "on_enter_actions": ["set_variable: zeta"],
            "allowed_tools": "all",
            "blocked_tools": [],
            "allowed_mcp_tools": "all",
            "blocked_mcp_tools": [],
            "mcp_tool_exemptions": [],
            "transitions": [
                {"to": "absent", "when": "unknown_context"},
                {"to": "done", "when": "True"}
            ],
            "on_mcp_success": ["synthetic-unlisted-server:synthetic-tool -> set_variable"],
            "on_mcp_error": [],
        })
    );
    assert_eq!(trace[1]["name"], "done");
    assert_eq!(trace[2]["name"], "unreachable");
    let queried = project_queries
        .into_inner()
        .expect("project inventory queries");
    assert!(!queried.is_empty());
    assert!(queried.iter().all(|project| project == CALLER_PROJECT));
    assert_eq!(persisted_state(&fixture).await?, before);
    assert_eq!(fixture.relays(), 0);
    assert!(fixture.frames().is_empty());
    assert!(revisions.through_fence().await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn inventory_degradation_preserves_findings_without_leaking() -> Result<()> {
    let project_queries = ProjectQueries::default();
    let fixture = open_inventory_fixture(Some(INVENTORY_SENTINEL), &project_queries).await?;
    for (name, blocked_tools) in [
        (NO_STEPS, json!([])),
        (INVALID, json!(["synthetic-unknown-tool"])),
    ] {
        seed_agent(
            &fixture,
            name,
            &json!({"name": name, "prompts": {"agent": "Synthetic fixture."}, "blocked_tools": blocked_tools}),
        )
        .await?;
    }
    let before = persisted_state(&fixture).await?;
    let mut revisions = fixture.watch_revisions().await?;
    let log = tempfile::NamedTempFile::new()?;
    let log_output = log.reopen()?;
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .with_writer(move || log_output.try_clone().expect("clone fixture log writer"))
        .finish();
    async {
        for (name, valid, local_codes) in [
            (NO_STEPS, true, &["NO_STEP_WORKFLOW"][..]),
            (
                INVALID,
                false,
                &["UNKNOWN_NATIVE_TOOL", "NO_STEP_WORKFLOW"][..],
            ),
        ] {
            let result = fixture
                .registry
                .call(SERVER, TOOL, operator(), json!({"name": name}))
                .await
                .context("native evaluation with an unavailable project inventory")?;
            assert_eq!(result["valid"], valid);
            let items = result["items"].as_array().context("inventory findings")?;
            assert_eq!(items.len(), local_codes.len() + 1, "{items:?}");
            for (item, code) in items.iter().zip(local_codes) {
                assert_eq!(item["code"], *code);
            }
            assert_eq!(
                items.last().context("inventory warning")?,
                &json!({
                    "layer": "semantics",
                    "level": "warning",
                    "code": "MCP_QUERY_FAILED",
                    "message": "Failed to query MCP servers",
                })
            );
            assert!(!result.to_string().contains(INVENTORY_SENTINEL));
        }
        Ok::<(), anyhow::Error>(())
    }
    .with_subscriber(subscriber)
    .await?;
    assert!(!std::fs::read_to_string(log.path())?.contains(INVENTORY_SENTINEL));
    assert_eq!(
        project_queries
            .into_inner()
            .expect("project inventory queries"),
        [CALLER_PROJECT, CALLER_PROJECT]
    );
    assert_eq!(persisted_state(&fixture).await?, before);
    assert_eq!(fixture.relays(), 0);
    assert!(fixture.frames().is_empty());
    assert!(revisions.through_fence().await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn evaluate_agent_confined_browser_stops_at_door() -> Result<()> {
    let project_queries = ProjectQueries::default();
    let fixture = open_inventory_fixture(Some(INVENTORY_SENTINEL), &project_queries).await?;
    let cookie = fixture.confined_cookie("2a400000-0000-4000-8000-000000000101");
    let mut revisions = fixture.watch_revisions().await?;
    let before = persisted_state(&fixture).await?;
    let reply = fixture
        .send(
            Method::POST,
            ROUTE,
            &json!({"name": MISSING}),
            Some(&cookie),
        )
        .await?;

    assert_eq!(reply.status, 403, "{:?}", reply.body);
    assert_eq!(
        reply.body,
        json!({"error": "Request rejected", "code": "browser_authority_refused"})
    );
    assert_eq!(persisted_state(&fixture).await?, before);
    assert!(
        project_queries
            .into_inner()
            .expect("project inventory queries")
            .is_empty()
    );
    assert_eq!(fixture.relays(), 0);
    assert!(fixture.frames().is_empty());
    assert!(revisions.through_fence().await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn evaluate_agent_refuses_missing_verified_caller() -> Result<()> {
    let project_queries = ProjectQueries::default();
    let fixture = open_inventory_fixture(Some(INVENTORY_SENTINEL), &project_queries).await?;
    let before = persisted_state(&fixture).await?;
    let mut revisions = fixture.watch_revisions().await?;
    let result = fixture
        .registry
        .call(
            SERVER,
            TOOL,
            ToolContext::default(),
            json!({"name": MISSING}),
        )
        .await;
    assert!(
        matches!(result, Err(gobby_core::mcp::ToolError::Failed { .. })),
        "expected a registered tool to refuse a callerless invocation: {result:?}"
    );
    assert_eq!(persisted_state(&fixture).await?, before);
    assert!(
        project_queries
            .into_inner()
            .expect("project inventory queries")
            .is_empty()
    );
    assert_eq!(fixture.relays(), 0);
    assert!(fixture.frames().is_empty());
    assert!(revisions.through_fence().await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn evaluate_agent_normalizes_multiline_condition_for_lint_only() -> Result<()> {
    let project_queries = ProjectQueries::default();
    let fixture = open_inventory_fixture(None, &project_queries).await?;
    let condition = "unknown_context\nand True";
    seed_agent(
        &fixture,
        INLINE,
        &json!({
            "name": INLINE,
            "prompts": {"agent": "Synthetic fixture."},
            "step_workflow": {
                "exit_condition": "current_step == 'done'",
                "steps": [
                    {"name": "start", "transitions": [{"to": "done", "when": condition}]},
                    {"name": "done"}
                ]
            }
        }),
    )
    .await?;

    let evaluated = fixture
        .registry
        .call(SERVER, TOOL, operator(), json!({"name": INLINE}))
        .await;
    assert!(evaluated.is_ok(), "native evaluation: {evaluated:?}");
    let evaluated = evaluated?;
    assert_eq!(evaluated["valid"], true);
    let items = evaluated["items"].as_array().context("evaluation items")?;
    let diagnostic = items
        .iter()
        .find(|item| item["code"] == "CONDITION_UNKNOWN_NAME")
        .context("normalized transition must produce an unknown-name diagnostic")?;
    assert_eq!(diagnostic["level"], "warning");
    assert_eq!(
        diagnostic["detail"],
        json!({
            "condition": condition,
            "condition_type": "transition",
            "step": "start",
            "names": ["unknown_context"],
        })
    );
    assert_eq!(
        evaluated["step_trace"][0]["transitions"],
        json!([{"to": "done", "when": condition}])
    );
    Ok(())
}

#[tokio::test]
async fn evaluate_agent_hydrates_disabled_project_override_instead_of_global() -> Result<()> {
    let project_queries = ProjectQueries::default();
    let fixture = open_inventory_fixture(None, &project_queries).await?;
    let name = "synthetic-eval-project-override";
    seed_agent(
        &fixture,
        name,
        &json!({
            "name": name,
            "enabled": false,
            "prompts": {"agent": "Synthetic project fixture."},
            "step_workflow": {
                "variables": {"project_marker": true},
                "exit_condition": "current_step == 'project-done'",
                "steps": [{"name": "project-done"}]
            }
        }),
    )
    .await?;
    {
        let client = fixture.pool.get().await?;
        let project = uuid::Uuid::parse_str(CALLER_PROJECT)?;
        client
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1, $2) ON CONFLICT (id) DO NOTHING",
                &[&project, &project.to_string()],
            )
            .await?;
        let changed = client
            .execute(
                "UPDATE agent_definitions SET project_id = $1, enabled = false \
                 WHERE name = $2 AND project_id IS NULL",
                &[&project, &name],
            )
            .await?;
        anyhow::ensure!(changed == 1, "seed the disabled project override");
    }
    seed_agent(
        &fixture,
        name,
        &json!({
            "name": name,
            "prompts": {"agent": "Synthetic global fixture."},
            "step_workflow": {
                "variables": {"global_marker": true},
                "exit_condition": "current_step == 'global-done'",
                "steps": [{"name": "global-done"}]
            }
        }),
    )
    .await?;
    let before = persisted_state(&fixture).await?;
    let mut revisions = fixture.watch_revisions().await?;

    let evaluated = fixture
        .registry
        .call(SERVER, TOOL, operator(), json!({"name": name}))
        .await;
    assert!(evaluated.is_ok(), "native evaluation: {evaluated:?}");
    let evaluated = evaluated?;
    assert_eq!(evaluated["valid"], true);
    assert_eq!(evaluated["variables_declared"], json!(["project_marker"]));
    assert_eq!(evaluated["lifecycle_path"], json!(["project-done"]));
    let trace = evaluated["step_trace"].as_array().context("step trace")?;
    assert_eq!(trace.len(), 1);
    assert_eq!(trace[0]["name"], "project-done");
    assert_eq!(persisted_state(&fixture).await?, before);
    assert_eq!(fixture.relays(), 0);
    assert!(fixture.frames().is_empty());
    assert!(revisions.through_fence().await?.is_empty());
    Ok(())
}

const GLOBAL_PROJECT: &str = "00000000-0000-0000-0000-000000000002";
const FOREIGN_PROJECT: &str = "4b000000-0000-4000-8000-0000000000bc";

#[derive(Default)]
struct InventoryRequests {
    lists: AtomicUsize,
    calls: AtomicUsize,
}

struct ExternalInventory {
    url: String,
    requests: Arc<InventoryRequests>,
    server: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl ExternalInventory {
    async fn serve(tool: Option<&'static str>) -> Result<Self> {
        Self::serve_with_stall(tool, false).await
    }

    async fn serve_with_stall(tool: Option<&'static str>, stall: bool) -> Result<Self> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/mcp", listener.local_addr()?);
        let requests = Arc::new(InventoryRequests::default());
        let observed = Arc::clone(&requests);
        let app = Router::new().route(
            "/mcp",
            post(move |body: Bytes| {
                let observed = Arc::clone(&observed);
                async move {
                    let Ok(request) = serde_json::from_slice::<Value>(&body) else {
                        return StatusCode::BAD_REQUEST.into_response();
                    };
                    let reply = |status: StatusCode, message: Value| {
                        (
                            status,
                            [(header::CONTENT_TYPE, "application/json")],
                            message.to_string(),
                        )
                            .into_response()
                    };
                    let id = &request["id"];
                    let result = match request["method"].as_str() {
                        Some("initialize") => json!({
                            "protocolVersion": request["params"]["protocolVersion"],
                            "capabilities": {"tools": {}},
                            "serverInfo": {"name": "synthetic-inventory", "version": "1"},
                        }),
                        Some("tools/list") => {
                            observed.lists.fetch_add(1, Ordering::Relaxed);
                            if stall {
                                std::future::pending::<()>().await;
                            }
                            let Some(tool) = tool else {
                                return reply(
                                    StatusCode::OK,
                                    json!({
                                        "jsonrpc": "2.0", "id": id,
                                        "error": {"code": -32603, "message": INVENTORY_SENTINEL},
                                    }),
                                );
                            };
                            json!({"tools": [{"name": tool, "inputSchema": {"type": "object"}}]})
                        }
                        Some("tools/call") => {
                            observed.calls.fetch_add(1, Ordering::Relaxed);
                            json!({"content": [], "isError": true})
                        }
                        Some("ping") => json!({}),
                        _ => return reply(StatusCode::ACCEPTED, Value::Null),
                    };
                    reply(
                        StatusCode::OK,
                        json!({"jsonrpc": "2.0", "id": id, "result": result}),
                    )
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        Ok(Self {
            url,
            requests,
            server,
        })
    }

    async fn register(&self, fixture: &Fixture, server: &str, scope: &str) -> Result<()> {
        let client = fixture.pool.get().await?;
        let project = uuid::Uuid::parse_str(scope)?;
        client
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1, $2) ON CONFLICT (id) DO NOTHING",
                &[&project, &scope],
            )
            .await?;
        client
            .execute(
                "INSERT INTO mcp_servers (id, name, project_id, transport, url) \
                 VALUES (gen_random_uuid(), $1, $2, 'http', $3)",
                &[&server, &project, &self.url],
            )
            .await?;
        Ok(())
    }

    fn lists(&self) -> usize {
        self.requests.lists.load(Ordering::Relaxed)
    }

    fn assert_no_dispatch(&self) {
        assert_eq!(self.requests.calls.load(Ordering::Relaxed), 0);
    }
}

impl Drop for ExternalInventory {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn seed_inventory_gates(fixture: &Fixture, refs: &[&str]) -> Result<()> {
    seed_agent(
        fixture,
        NO_STEPS,
        &json!({
            "name": NO_STEPS,
            "prompts": {"agent": "Synthetic inventory fixture."},
            "blocked_mcp_tools": refs,
        }),
    )
    .await
}

async fn evaluate_inventory(fixture: &Fixture) -> Result<Value> {
    fixture
        .registry
        .call(SERVER, TOOL, operator(), json!({"name": NO_STEPS}))
        .await
        .context("evaluate through the production registry")
}

fn inventory_findings(result: &Value) -> Result<Vec<(&str, &str)>> {
    result["items"]
        .as_array()
        .context("evaluation findings")?
        .iter()
        .filter(|item| item["layer"] == "semantics")
        .map(|item| {
            Ok((
                item["code"].as_str().context("inventory finding code")?,
                item["detail"]["ref"]
                    .as_str()
                    .context("inventory finding reference")?,
            ))
        })
        .collect()
}

#[tokio::test]
async fn native_inventory_is_scoped_to_verified_project_and_global() -> Result<()> {
    let fixture = Fixture::open_with_external_inventory().await?;
    let global = ExternalInventory::serve(Some("known")).await?;
    let project = ExternalInventory::serve(Some("known")).await?;
    let foreign = ExternalInventory::serve(Some("known")).await?;
    global
        .register(&fixture, "synthetic-global", GLOBAL_PROJECT)
        .await?;
    project
        .register(&fixture, "synthetic-project", CALLER_PROJECT)
        .await?;
    foreign
        .register(&fixture, "synthetic-foreign", FOREIGN_PROJECT)
        .await?;
    seed_inventory_gates(
        &fixture,
        &[
            "synthetic-global:known",
            "synthetic-project:known",
            "synthetic-foreign:known",
        ],
    )
    .await?;

    let result = evaluate_inventory(&fixture).await?;
    for server in [&global, &project, &foreign] {
        server.assert_no_dispatch();
    }
    assert_eq!(foreign.lists(), 0);
    assert_eq!(
        inventory_findings(&result)?,
        [("UNKNOWN_MCP_SERVER", "synthetic-foreign:known")]
    );
    Ok(())
}

#[tokio::test]
async fn native_inventory_discovers_cold_external_tools_and_reuses_cache() -> Result<()> {
    let fixture = Fixture::open_with_external_inventory().await?;
    let external = ExternalInventory::serve(Some("known")).await?;
    external
        .register(&fixture, "synthetic-cache", CALLER_PROJECT)
        .await?;
    seed_inventory_gates(
        &fixture,
        &["synthetic-cache:known", "synthetic-cache:absent"],
    )
    .await?;

    let cold = evaluate_inventory(&fixture).await?;
    let cold_lists = external.lists();
    let cached = evaluate_inventory(&fixture).await?;
    external.assert_no_dispatch();
    let expected = [("UNKNOWN_MCP_TOOL", "synthetic-cache:absent")];
    assert_eq!(inventory_findings(&cold)?, expected);
    assert_eq!(inventory_findings(&cached)?, expected);
    assert_eq!((cold_lists, external.lists()), (1, 1));
    Ok(())
}

#[tokio::test]
async fn native_inventory_prefers_internal_tools_at_a_server_name_collision() -> Result<()> {
    let fixture = Fixture::open_with_external_inventory().await?;
    let external = ExternalInventory::serve(Some("synthetic-external-only")).await?;
    external.register(&fixture, SERVER, CALLER_PROJECT).await?;
    let internal_ref = format!("{SERVER}:{TOOL}");
    let external_ref = format!("{SERVER}:synthetic-external-only");
    seed_inventory_gates(&fixture, &[&internal_ref, &external_ref]).await?;

    let result = evaluate_inventory(&fixture).await?;
    external.assert_no_dispatch();
    assert_eq!(
        inventory_findings(&result)?,
        [("UNKNOWN_MCP_TOOL", external_ref.as_str())]
    );
    Ok(())
}

#[tokio::test]
async fn native_inventory_redacts_external_discovery_errors() -> Result<()> {
    let fixture = Fixture::open_with_external_inventory().await?;
    let external = ExternalInventory::serve(None).await?;
    external
        .register(&fixture, "synthetic-broken", CALLER_PROJECT)
        .await?;
    seed_inventory_gates(&fixture, &["synthetic-broken:known"]).await?;
    let log = tempfile::NamedTempFile::new()?;
    let log_output = log.reopen()?;
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .with_writer(move || log_output.try_clone().expect("clone fixture log writer"))
        .finish();

    let result = evaluate_inventory(&fixture)
        .with_subscriber(subscriber)
        .await?;
    external.assert_no_dispatch();
    assert!(!result.to_string().contains(INVENTORY_SENTINEL));
    assert!(!std::fs::read_to_string(log.path())?.contains(INVENTORY_SENTINEL));
    assert_eq!(
        result["items"]
            .as_array()
            .context("evaluation findings")?
            .iter()
            .find(|item| item["code"] == "MCP_QUERY_FAILED"),
        Some(&json!({
            "layer": "semantics",
            "level": "warning",
            "code": "MCP_QUERY_FAILED",
            "message": "Failed to query MCP servers",
        }))
    );
    assert!(external.lists() > 0);
    Ok(())
}

#[tokio::test]
async fn native_inventory_keeps_healthy_servers_after_one_discovery_fails() -> Result<()> {
    let fixture = Fixture::open_with_external_inventory().await?;
    let broken = ExternalInventory::serve(None).await?;
    let live = ExternalInventory::serve(Some("known")).await?;
    broken
        .register(&fixture, "synthetic-broken", CALLER_PROJECT)
        .await?;
    live.register(&fixture, "synthetic-live", GLOBAL_PROJECT)
        .await?;
    let internal_ref = format!("{SERVER}:{TOOL}");
    seed_inventory_gates(
        &fixture,
        &[
            "synthetic-broken:known",
            "synthetic-live:known",
            &internal_ref,
        ],
    )
    .await?;

    let result = evaluate_inventory(&fixture).await?;
    broken.assert_no_dispatch();
    live.assert_no_dispatch();
    assert_eq!((broken.lists(), live.lists()), (1, 1));
    assert!(!result.to_string().contains(INVENTORY_SENTINEL));
    assert_eq!(
        inventory_findings(&result)?,
        [("UNKNOWN_MCP_TOOL", "synthetic-broken:known")]
    );
    Ok(())
}

#[tokio::test]
async fn native_inventory_keeps_cached_and_internal_tools_after_the_deadline() -> Result<()> {
    let fixture =
        Fixture::open_with_external_inventory_timeout(std::time::Duration::from_secs(4)).await?;
    assert_known_inventory_after_stalled_peer(&fixture).await
}

#[cfg(feature = "mcp-fixture")]
#[tokio::test]
async fn native_inventory_keeps_known_tools_when_outer_deadline_expires_first() -> Result<()> {
    let fixture = Fixture::open_with_external_inventory_budgets(
        std::time::Duration::from_secs(4),
        std::time::Duration::from_secs(30),
    )
    .await?;
    assert_known_inventory_after_stalled_peer(&fixture).await
}

async fn assert_known_inventory_after_stalled_peer(fixture: &Fixture) -> Result<()> {
    let cached = ExternalInventory::serve(Some("known")).await?;
    cached
        .register(fixture, "synthetic-cached", CALLER_PROJECT)
        .await?;
    seed_inventory_gates(fixture, &["synthetic-cached:known"]).await?;
    assert!(inventory_findings(&evaluate_inventory(fixture).await?)?.is_empty());

    let stalled = ExternalInventory::serve_with_stall(None, true).await?;
    stalled
        .register(fixture, "synthetic-a-stalled", CALLER_PROJECT)
        .await?;
    fixture.pool.get().await?.execute(
        "UPDATE agent_definitions SET definition_json = jsonb_set(definition_json, '{blocked_mcp_tools}', $2::jsonb)
         WHERE name = $1",
        &[&NO_STEPS, &json!(["synthetic-a-stalled:known", "synthetic-cached:known", format!("{SERVER}:{TOOL}")])],
    ).await?;

    let result = evaluate_inventory(fixture).await?;
    assert_eq!((stalled.lists(), cached.lists()), (1, 1));
    assert_eq!(
        inventory_findings(&result)?,
        [("UNKNOWN_MCP_TOOL", "synthetic-a-stalled:known")]
    );
    stalled.assert_no_dispatch();
    cached.assert_no_dispatch();
    Ok(())
}

#[tokio::test]
async fn evaluation_can_select_native_alongside_a_proxied_workflow_tool() -> Result<()> {
    let fixture = Fixture::open_with_external_inventory().await?;
    let defaults = BackendTable::compiled_default(&fixture.registry);
    assert_eq!(defaults.backend(SERVER, TOOL), Backend::Proxy);
    let sibling = fixture
        .registry
        .tools(SERVER)
        .find(|tool| tool.name() != TOOL)
        .context("another tool on the workflows server")?;
    let table = BackendTable::new(
        defaults.entries().map(|(key, backend)| {
            let selected = if key.server == SERVER && key.tool == TOOL {
                Backend::Native
            } else {
                backend
            };
            (key.clone(), selected)
        }),
        Some(Arc::new(InventoryPolicy)),
    )?;
    assert!(matches!(table.dispatch(SERVER, TOOL), Dispatch::Native(_)));
    assert!(matches!(
        table.dispatch(SERVER, sibling.name()),
        Dispatch::Proxy
    ));
    Ok(())
}
