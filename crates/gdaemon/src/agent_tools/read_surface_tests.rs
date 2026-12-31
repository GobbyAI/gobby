use std::{sync::Arc, time::Duration};

use anyhow::{Context, Result};
use gobby_core::{
    family::Extensions,
    mcp::{ToolCaller, ToolContext, ToolRegistry},
    postgres::connect_readwrite_without_grant,
    postgres_pool::{Pool, PoolSettings},
    schema::{SchemaRunner, schema_identity},
};
use gobby_test_support::{
    database::{RunDatabase, start_migrated_run_database},
    hub_guard::{check_test_hub, database_url_for_tests},
};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{PreviewCapabilities, family};

const USER: Uuid = Uuid::from_u128(1);
const MACHINE: Uuid = Uuid::from_u128(2);
const PROJECT: Uuid = Uuid::from_u128(3);
const PARENT: Uuid = Uuid::from_u128(4);
const RUNNING: Uuid = Uuid::from_u128(5);
const CAPTURED: Uuid = Uuid::from_u128(6);
const CAPTURE: Uuid = Uuid::from_u128(7);
const COMPLETED: Uuid = Uuid::from_u128(8);
const TERMINAL: Uuid = Uuid::from_u128(9);
const NOW: &str = "2100-01-01T00:00:00+00:00";

const CAPTURE_CASES: &str =
    include_str!("../../../../tests/contracts/agents_launch/cases/agent_capture.json");
const OUTPUT_CASES: &str =
    include_str!("../../../../tests/contracts/agents_launch/cases/live_output_edges.json");
const RESULT_CASES: &str =
    include_str!("../../../../tests/contracts/agents_launch/cases/agent_result.json");

fn case(corpus: &str, name: &str) -> Result<Value> {
    let corpus: Value = serde_json::from_str(corpus)?;
    corpus["cases"]
        .as_array()
        .context("recorded cases")?
        .iter()
        .find(|case| case["id"] == name)
        .cloned()
        .context("recorded case")
}

struct Fixture {
    registry: ToolRegistry,
    database: RunDatabase,
}

impl Fixture {
    async fn open() -> Result<Self> {
        tokio::task::spawn_blocking(|| {
            let url = database_url_for_tests()?;
            let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
            let identity = schema_identity();
            let database = start_migrated_run_database(
                &guard, identity.runner_protocol_version, &identity.root_hash, |url| {
                    let mut client = connect_readwrite_without_grant(url)?;
                    SchemaRunner::new(&mut client, "public")?.apply()?;
                    Ok(())
                },
            )?;
            let mut client = connect_readwrite_without_grant(database.url())?;
            client.batch_execute(&format!(
                "INSERT INTO users (id, email, name, password_hash)
                   VALUES ('{USER}', 'agent-read@example.invalid', 'Fixture', 'fixture');
                 INSERT INTO machines (id, owner_user_id) VALUES ('{MACHINE}', '{USER}');
                 INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'agent-read-fixture');
                 INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
                   VALUES ('{PARENT}', 'parent-fixture', '{MACHINE}', 'claude', '{PROJECT}', 1, 'active');
                 INSERT INTO agent_runs (id, machine_id, parent_session_id, agent_name, provider,
                                         status, prompt, created_at, updated_at, started_at)
                   VALUES ('{RUNNING}', '{MACHINE}', '{PARENT}', 'synthetic-agent', 'claude',
                           'running', 'Fixture prompt.', '{NOW}', '{NOW}', '{NOW}'),
                          ('{CAPTURED}', '{MACHINE}', '{PARENT}', 'synthetic-agent', 'claude',
                           'cancelled', 'Fixture prompt.', '{NOW}', '{NOW}', '{NOW}'),
                          ('{COMPLETED}', '{MACHINE}', '{PARENT}', 'synthetic-agent', 'claude',
                           'cancelled', 'Fixture prompt.', '{NOW}', '{NOW}', '{NOW}');"
            ))?;
            let vector = case(CAPTURE_CASES, "local-agent-capture-page")?;
            let stored = vector["expect"]["rows"]["agent_runs"][0]["result"]
                .as_str().context("stored capture")?.replace("@uuid:1@", &CAPTURE.to_string());
            client.execute(
                "UPDATE agent_runs SET result = $1, capture_id = $2 WHERE id = $3",
                &[&stored, &CAPTURE.to_string(), &CAPTURED],
            )?;
            client.batch_execute(&format!(
                "UPDATE agent_runs SET terminal_id = '{TERMINAL}' WHERE id = '{RUNNING}';
                 UPDATE agent_runs SET result = 'Partial synthetic worker result.',
                     terminal_reason = 'user_cancelled', completed_at = '{NOW}'
                     WHERE id = '{COMPLETED}';"
            ))?;
            let pool = Arc::new(Pool::build(database.url(), PoolSettings {
                max_size: 2,
                application_name: "gobby-agent-read-mcp-test".into(),
                acquire_timeout: Duration::from_secs(5),
            })?);
            let registry = ToolRegistry::new(vec![family(
                pool, None, None, &Extensions::default(), None, PreviewCapabilities::default(),
                #[cfg(unix)]
                crate::lifecycle::worker_ops::WorkerOps::new(tokio::sync::watch::channel(None).1),
            )])?;
            Ok(Self { registry, database })
        }).await?
    }

    async fn call(&self, tool: &str, arguments: Value) -> Result<Value> {
        let context = ToolContext {
            session_id: Some(PARENT.to_string()),
            project_id: Some(PROJECT.to_string()),
            caller_machine: Some(MACHINE.to_string()),
            machine_id: Some(MACHINE.to_string()),
            caller: Some(ToolCaller::ApiKey {
                user_id: USER.to_string(),
            }),
            ..ToolContext::default()
        };
        Ok(self
            .registry
            .call("gobby-agents", tool, context, arguments)
            .await?)
    }

    fn close(self) -> Result<()> {
        drop(self.registry);
        self.database.teardown()?;
        Ok(())
    }
}

#[tokio::test]
async fn get_agent_capture_matches_python() -> Result<()> {
    let fixture = Fixture::open().await?;
    let vector = case(CAPTURE_CASES, "local-agent-capture-page")?;
    let mut expected = vector["expect"]["result"]["pages"][0].clone();
    expected["run_id"] = json!(CAPTURED);
    expected["capture_id"] = json!(CAPTURE);
    let actual = fixture
        .call("get_agent_capture", json!({"run_id": CAPTURED}))
        .await?;
    assert_eq!(actual, expected);
    fixture.close()
}

#[tokio::test]
async fn get_agent_live_output_matches_python() -> Result<()> {
    let fixture = Fixture::open().await?;
    let vector = case(OUTPUT_CASES, "local-live-output-services-unavailable")?;
    let mut expected = vector["expect"]["result"].clone();
    expected["run_id"] = json!(RUNNING);
    expected["last_progress_at"] = json!(NOW);
    let actual = fixture
        .call("get_agent_live_output", json!({"run_id": RUNNING}))
        .await?;
    assert_eq!(actual, expected);
    fixture.close()
}

#[tokio::test]
async fn get_agent_result_matches_python() -> Result<()> {
    let fixture = Fixture::open().await?;
    let vector = case(RESULT_CASES, "local-agent-result-prefers-stored-report")?;
    let actual = fixture
        .call("get_agent_result", json!({"run_id": COMPLETED}))
        .await?;
    let expected = &vector["expect"]["result"];
    for field in [
        "success",
        "recovery_pending",
        "status",
        "result",
        "error",
        "provider",
        "terminal_reason",
        "live_output",
    ] {
        assert_eq!(actual[field], expected[field], "{field}");
    }
    assert!(actual.get("prompt").is_none());
    fixture.close()
}

#[tokio::test]
async fn get_running_agent_matches_python() -> Result<()> {
    let fixture = Fixture::open().await?;
    let actual = fixture
        .call("get_running_agent", json!({"run_id": RUNNING}))
        .await?;
    assert_eq!(actual["success"], true);
    assert_eq!(actual["agent"]["run_id"], json!(RUNNING));
    assert_eq!(actual["agent"]["status"], "running");
    assert!(actual["agent"].get("resume_metadata_json").is_none());
    let invalid = fixture
        .call("get_running_agent", json!({"run_id": "none"}))
        .await?;
    assert_eq!(
        invalid["error"],
        "run_id must be a UUID or a hexadecimal prefix of at least 8 characters"
    );
    fixture.close()
}

#[tokio::test]
async fn list_agent_runs_matches_python() -> Result<()> {
    let fixture = Fixture::open().await?;
    let actual = fixture
        .call("list_agent_runs", json!({"status": "running", "limit": 1}))
        .await?;
    assert_eq!(actual["success"], true);
    assert_eq!(actual["count"], 1);
    assert_eq!(actual["runs"][0]["run_id"], json!(RUNNING));
    assert_eq!(actual["runs"][0]["seat"], Value::Null);
    fixture.close()
}

#[tokio::test]
async fn list_running_agents_matches_python() -> Result<()> {
    let fixture = Fixture::open().await?;
    let actual = fixture
        .call(
            "list_running_agents",
            json!({"scope": "build_wide", "status": "running"}),
        )
        .await?;
    assert_eq!(actual["success"], true);
    assert_eq!(actual["scope"], "all");
    assert_eq!(actual["status"], "running");
    assert_eq!(actual["count"], 1);
    assert_eq!(actual["agents"][0]["run_id"], json!(RUNNING));
    fixture.close()
}

#[tokio::test]
async fn running_agent_stats_matches_python() -> Result<()> {
    let fixture = Fixture::open().await?;
    let actual = fixture.call("running_agent_stats", json!({})).await?;
    assert_eq!(
        actual,
        json!({"success": true, "total": 1, "by_parent_count": 1})
    );
    fixture.close()
}
