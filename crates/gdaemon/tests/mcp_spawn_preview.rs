//! Native spawn preview contracts through the production MCP registry.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use gobby_core::family::Extensions;
use gobby_core::json::{Json, RAW_CANONICAL, dumps};
use gobby_core::mcp::{ToolContext, ToolRegistry};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_daemon::mcp::registry_hook::{ServeDeps, TemplatesHome, production_registry};
use gobby_daemon::mcp::routing::{Backend, BackendTable};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::mcp_spawn_capabilities::published;

const SERVER: &str = "gobby-agents";
const PROJECT: &str = "a4100000-0000-4000-8000-000000000001";
const OTHER_PROJECT: &str = "a4100000-0000-4000-8000-000000000002";
const SESSION: &str = "a4200000-0000-4000-8000-000000000001";
const OTHER_SESSION: &str = "a4200000-0000-4000-8000-000000000002";
const CAN_SPAWN: &str =
    include_str!("../../../tests/contracts/v3/agents_mcp_ag1_can_spawn_success.json");
const EXPLICIT: &str =
    include_str!("../../../tests/contracts/v3/agents_mcp_ag1_evaluate_spawn_explicit.json");
const MISSING: &str =
    include_str!("../../../tests/contracts/v3/agents_mcp_ag1_evaluate_spawn_missing.json");

/// The production registry over `pool`, with nothing read or cached yet.
pub(crate) fn registry(pool: Arc<Pool>, home: PathBuf) -> ToolRegistry {
    registry_with(pool, home, Extensions::new())
}

fn registry_with(pool: Arc<Pool>, home: PathBuf, mut services: Extensions) -> ToolRegistry {
    services.insert(TemplatesHome(home));
    production_registry(&mut ServeDeps {
        composer_release: None,
        pool,
        services: &mut services,
        #[cfg(unix)]
        worker_ops: gobby_daemon::lifecycle::worker_ops::WorkerOps::new(
            tokio::sync::watch::channel(None).1,
        ),
    })
    .expect("production MCP registry")
}

fn pool(url: &str) -> Arc<Pool> {
    Arc::new(
        Pool::build(
            url,
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-spawn-preview".into(),
                acquire_timeout: Duration::from_secs(1),
            },
        )
        .expect("spawn preview pool"),
    )
}

#[test]
fn spawn_preview_tool_schemas_match_corpus_and_route_to_proxy_by_default() {
    let registry = registry(
        pool("postgresql://test@127.0.0.1:1/test"),
        PathBuf::from("/nonexistent/synthetic-gobby-home"),
    );
    let backends = BackendTable::compiled_default(&registry);
    let recording: Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/v3/agents_mcp_schema_evaluate_spawn.json"
    ))
    .expect("evaluate_spawn schema recording");
    let expected = &recording["response"]["result"]["structuredContent"]["tool"];
    let pins: Vec<Value> = serde_json::from_str(include_str!(
        "../../../tests/contracts/agents_mcp_schema_hashes.json"
    ))
    .expect("agents MCP schema hashes");
    for name in ["can_spawn_agent", "evaluate_spawn"] {
        let tool = registry
            .tool(SERVER, name)
            .expect("native spawn preview tool");
        let actual = json!({
            "name": tool.name(),
            "description": tool.description(),
            "inputSchema": tool.input_schema(),
        });
        if name == "evaluate_spawn" {
            assert_eq!(&actual, expected);
        }
        let canonical = dumps(&Json::from(&actual), RAW_CANONICAL).expect("canonical schema JSON");
        let hash = format!("{:x}", Sha256::digest(canonical.as_bytes()));
        let key = format!("{SERVER}:{name}");
        let pin = pins
            .iter()
            .find(|entry| entry["tool"] == key)
            .expect("schema pin");
        assert_eq!(pin["sha256"], hash, "{name} schema hash");
        assert!(tool.read_only(), "{name} is read only");
        assert_eq!(backends.backend(SERVER, name), Backend::Proxy);
    }
}

#[test]
fn spawn_preview_native_calls_replay_corpus_without_writes() {
    let database = crate::fixture_database::ready_database().expect("isolated test hub required");
    let home = tempfile::tempdir().expect("isolated Gobby home");
    let pool = pool(database.url());
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("spawn preview runtime")
        .block_on(async {
            seed(&pool).await;
            let registry = registry(Arc::clone(&pool), home.path().to_owned());
            let caller = ToolContext {
                session_id: Some(SESSION.into()),
                project_id: Some(PROJECT.into()),
                ..ToolContext::default()
            };
            let before = spawn_state(&pool).await;
            for source in [CAN_SPAWN, EXPLICIT, MISSING] {
                let case: Value = serde_json::from_str(source).expect("recorded spawn preview");
                let invocation = &case["invocation"];
                let name = invocation["tool"].as_str().expect("recorded tool name");
                let result = registry
                    .call(
                        SERVER,
                        name,
                        caller.clone(),
                        invocation["arguments"].clone(),
                    )
                    .await
                    .expect("native spawn preview result");
                assert_eq!(result, case["response"]["result"], "{}", case["name"]);
                assert_eq!(
                    spawn_state(&pool).await,
                    before,
                    "{name} changed spawn state"
                );
            }
            let no_caller = registry
                .call(SERVER, "can_spawn_agent", ToolContext::default(), json!({}))
                .await
                .expect("missing caller result");
            assert_eq!(
                no_caller,
                json!({
                    "success": false,
                    "can_spawn": false,
                    "reason": "No parent_session_id provided and no context available",
                }),
            );
            let explicit_parent = registry
                .call(
                    SERVER,
                    "can_spawn_agent",
                    caller,
                    json!({"parent_session_id": OTHER_SESSION}),
                )
                .await
                .expect("explicit parent result");
            assert_eq!(
                explicit_parent,
                json!({
                    "can_spawn": false,
                    "reason": "Max agent depth (5) exceeded. Current depth: 5",
                }),
            );
            assert_eq!(
                spawn_state(&pool).await,
                before,
                "refusals changed spawn state"
            );
        });
    database.teardown().expect("drop the spawn preview fixture");
}

/// An explicit path without project metadata leaves the project to the parent session. The
/// caller's own project serves only a call that names no path, or one of only whitespace.
#[test]
fn spawn_preview_never_takes_the_callers_project_for_an_explicit_path() {
    let database = crate::fixture_database::ready_database().expect("isolated test hub required");
    let home = tempfile::tempdir().expect("isolated Gobby home");
    let bare = tempfile::tempdir().expect("a folder without project metadata");
    let bare = bare.path().to_str().expect("a UTF-8 folder");
    let pool = pool(database.url());
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("spawn preview runtime")
        .block_on(async {
            seed(&pool).await;
            let registry = registry(Arc::clone(&pool), home.path().to_owned());
            let no_git = |project: &str| {
                (
                    "GIT_MANAGER_UNAVAILABLE",
                    format!("No Git manager available for project '{project}'"),
                )
            };
            let no_project = (
                "PROJECT_CONTEXT_MISSING",
                "Could not resolve target project for isolation".to_owned(),
            );
            for (parent, path, expected) in [
                (None, Some(bare), no_project),
                (Some(OTHER_SESSION), Some(bare), no_git(OTHER_PROJECT)),
                (None, None, no_git(PROJECT)),
                (None, Some(" \t\u{1f}\n"), no_git(PROJECT)),
            ] {
                let mut arguments = json!({
                    "agent": "synthetic-ag1-model",
                    "checkout_mode": "worktree",
                });
                if let Some(path) = path {
                    arguments["project_path"] = json!(path);
                }
                let caller = ToolContext {
                    session_id: parent.map(str::to_owned),
                    project_id: Some(PROJECT.into()),
                    ..ToolContext::default()
                };
                let result = registry
                    .call(SERVER, "evaluate_spawn", caller, arguments)
                    .await
                    .expect("native spawn preview result");
                let found: Vec<_> = result["items"]
                    .as_array()
                    .expect("preview items")
                    .iter()
                    .filter(|item| {
                        item["code"] == "PROJECT_CONTEXT_MISSING"
                            || item["code"] == "GIT_MANAGER_UNAVAILABLE"
                    })
                    .map(|item| (item["code"].clone(), item["message"].clone()))
                    .collect();
                assert_eq!(
                    found,
                    [(json!(expected.0), json!(expected.1))],
                    "parent {parent:?}, blank path: {:?}",
                    path.map(|path| path.trim().is_empty())
                );
            }
        });
    database.teardown().expect("drop the spawn preview fixture");
}

#[test]
fn spawn_preview_refreshes_the_catalog_once_before_refusing_a_model() {
    let database = crate::fixture_database::ready_database().expect("isolated test hub required");
    let home = tempfile::tempdir().expect("isolated Gobby home");
    let pool = pool(database.url());
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("spawn preview runtime")
        .block_on(async {
            seed(&pool).await;
            let before = spawn_state(&pool).await;
            for served in [true, false] {
                let (coordinator, claude) = published(
                    &pool,
                    ("claude", &["claude-sonnet-4-5"]),
                    ("codex", &["codex-model"]),
                )
                .await;
                if served {
                    claude.list(&["claude-sonnet-4-5", "newer-model"]);
                }
                let mut services = Extensions::new();
                services.insert(coordinator);
                let registry = registry_with(Arc::clone(&pool), home.path().to_owned(), services);
                let result = registry
                    .call(
                        SERVER,
                        "evaluate_spawn",
                        ToolContext {
                            session_id: Some(SESSION.into()),
                            project_id: Some(PROJECT.into()),
                            ..ToolContext::default()
                        },
                        json!({
                            "agent": "synthetic-ag1-model",
                            "provider": "claude",
                            "model": "newer-model",
                        }),
                    )
                    .await
                    .expect("native spawn preview result");
                let errors: Vec<_> = result["items"]
                    .as_array()
                    .expect("preview items")
                    .iter()
                    .filter(|item| item["level"] == "error")
                    .map(|item| item["code"].as_str().expect("diagnostic code"))
                    .collect();
                let expected: &[&str] = if served {
                    &[]
                } else {
                    &["INCOMPATIBLE_MODEL_PROVIDER", "MODEL_UNRESOLVED"]
                };
                assert_eq!(errors, expected, "served after the refresh: {served}");
                assert_eq!(result["can_spawn"], served);
                assert_eq!(claude.refreshes(), 1, "served after the refresh: {served}");
                assert_eq!(
                    spawn_state(&pool).await,
                    before,
                    "preview changed spawn state"
                );
            }
        });
    database.teardown().expect("drop the spawn preview fixture");
}

async fn seed(pool: &Pool) {
    let client = pool.get().await.expect("spawn preview fixture connection");
    client
        .batch_execute(&format!(
            "INSERT INTO users (id, email, name, password_hash)
               VALUES ('a4300000-0000-4000-8000-000000000001', 'spawn-preview@example.test', 'Synthetic', 'synthetic');
             INSERT INTO machines (id, hostname, owner_user_id)
               VALUES ('a4400000-0000-4000-8000-000000000001', 'spawn-preview-fixture', 'a4300000-0000-4000-8000-000000000001');
             INSERT INTO projects (id, name)
               VALUES ('{PROJECT}', 'spawn-preview-fixture'),
                      ('{OTHER_PROJECT}', 'spawn-preview-other');
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status, agent_depth)
               VALUES ('{SESSION}', 'spawn-preview-caller', 'a4400000-0000-4000-8000-000000000001', 'claude', '{PROJECT}', 1, 'active', 0),
                      ('{OTHER_SESSION}', 'spawn-preview-other', 'a4400000-0000-4000-8000-000000000001', 'claude', '{OTHER_PROJECT}', 1, 'active', 5);"
        ))
        .await
        .expect("seed caller and project");
    let body = json!({
        "name": "synthetic-ag1-model",
        "provider": "claude",
        "model": "claude-sonnet-4-5",
        "surfaces": ["spawn", "persona"],
        "prompts": {"agent": "Synthetic AG-1 model seat.", "persona": "Synthetic AG-1 persona."},
        "workflows": {"rule_selectors": {"include": ["name:synthetic-agents-mcp-*"], "exclude": []}},
    });
    client
        .execute(
            "INSERT INTO agent_definitions (id, name, enabled, definition_json, source)
             VALUES ('a4500000-0000-4000-8000-000000000001', $1, true, $2, 'custom')",
            &[&"synthetic-ag1-model", &body],
        )
        .await
        .expect("seed the recorded synthetic agent definition");
}

async fn spawn_state(pool: &Pool) -> Value {
    pool.get()
        .await
        .expect("spawn state connection")
        .query_one(
            "SELECT jsonb_build_object(
                'sessions', (SELECT jsonb_agg(to_jsonb(s) ORDER BY s.id) FROM sessions s),
                'session_variables', (SELECT jsonb_agg(to_jsonb(v) ORDER BY to_jsonb(v)) FROM session_variables v),
                'agent_runs', (SELECT jsonb_agg(to_jsonb(r) ORDER BY r.id) FROM agent_runs r),
                'dispatch_leases', (SELECT jsonb_agg(to_jsonb(l) ORDER BY to_jsonb(l)) FROM task_dispatch_mutex l),
                'worktrees', (SELECT jsonb_agg(to_jsonb(w) ORDER BY w.id) FROM worktrees w),
                'clones', (SELECT jsonb_agg(to_jsonb(c) ORDER BY c.id) FROM clones c),
                'terminals', (SELECT jsonb_agg(to_jsonb(t) ORDER BY t.id) FROM terminals t)
            )",
            &[],
        )
        .await
        .expect("read spawn state")
        .get(0)
}
