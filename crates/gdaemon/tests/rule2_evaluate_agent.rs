//! Read-only agent evaluation contracts for the workflow registry.

use anyhow::{Context, Result};
use axum::http::Method;
use gobby_core::mcp::{ToolCaller, ToolContext};
use gobby_core::route_family::BoxFut;
use gobby_workflows::registry::{AgentMcpInventory, AgentMcpInventoryReader};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex, MutexGuard};
use tracing::instrument::WithSubscriber;

use super::rule2_support::Fixture;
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
