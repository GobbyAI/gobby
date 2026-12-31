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
use crate::nodes::reported_panes::ReportedPaneStore;

const USER: Uuid = Uuid::from_u128(1);
const MACHINE: Uuid = Uuid::from_u128(2);
const PROJECT: Uuid = Uuid::from_u128(3);
const PARENT: Uuid = Uuid::from_u128(4);
const RUNNING: Uuid = Uuid::from_u128(5);
const CAPTURED: Uuid = Uuid::from_u128(6);
const CAPTURE: Uuid = Uuid::from_u128(7);
const COMPLETED: Uuid = Uuid::from_u128(8);
const TERMINAL: Uuid = Uuid::from_u128(9);
const RESULT_CAPTURE: Uuid = Uuid::from_u128(10);
const REMOTE_MACHINE: Uuid = Uuid::from_u128(11);
const REMOTE_CHILD: Uuid = Uuid::from_u128(12);
const REMOTE_RUN: Uuid = Uuid::from_u128(13);
const REMOTE_TERMINAL: Uuid = Uuid::from_u128(14);
const NOW: &str = "2100-01-01T00:00:00+00:00";

const CAPTURE_CASES: &str =
    include_str!("../../../../tests/contracts/agents_launch/cases/agent_capture.json");
const OUTPUT_CASES: &str =
    include_str!("../../../../tests/contracts/agents_launch/cases/live_output_edges.json");
const REMOTE_OUTPUT_CASES: &str =
    include_str!("../../../../tests/contracts/agents_launch/cases/live_output.json");
const RESULT_CASES: &str =
    include_str!("../../../../tests/contracts/agents_launch/cases/agent_result.json");
const QUERY_RECORDINGS: &str = include_str!("../../../../tests/contracts/agent_read_tools.json");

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

fn recording(tool: &str, arguments: &Value) -> Result<Value> {
    let recordings: Value = serde_json::from_str(QUERY_RECORDINGS)?;
    recordings["cases"]
        .as_array()
        .context("recorded queries")?
        .iter()
        .find(|case| case["tool"] == tool && case["arguments"] == *arguments)
        .map(|case| case["response"].clone())
        .context("recorded response")
}

struct Fixture {
    registry: ToolRegistry,
    database: RunDatabase,
}

impl Fixture {
    async fn open() -> Result<Self> {
        Self::with_remote(None).await
    }

    async fn with_remote(reported_run: Option<Uuid>) -> Result<Self> {
        tokio::task::spawn_blocking(move || {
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
                "INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id, project_id, agent_run_id)
                   VALUES ('{TERMINAL}', 'native', 'gobby', 'pending', 'local-fixture', '{MACHINE}',
                           '{PROJECT}', '{RUNNING}');
                 UPDATE agent_runs SET terminal_id = '{TERMINAL}' WHERE id = '{RUNNING}';
                 UPDATE agent_runs SET terminal_reason = 'user_cancelled', completed_at = '{NOW}'
                     WHERE id = '{COMPLETED}';"
            ))?;
            let result = case(RESULT_CASES, "local-agent-result-prefers-stored-report")?;
            let result = result["expect"]["rows"]["agent_runs"][0]["result"].as_str()
                .context("stored result")?.replace("@capture@", &RESULT_CAPTURE.to_string());
            client.execute(
                "UPDATE agent_runs SET result = $1, capture_id = $2 WHERE id = $3",
                &[&result, &RESULT_CAPTURE.to_string(), &COMPLETED],
            )?;
            let pool = Arc::new(Pool::build(database.url(), PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-agent-read-mcp-test".into(),
                acquire_timeout: Duration::from_secs(5),
            })?);
            let mut extensions = Extensions::default();
            if let Some(reported_run) = reported_run {
                client.batch_execute(&format!(
                    "INSERT INTO machines (id, owner_user_id) VALUES ('{REMOTE_MACHINE}', '{USER}');
                     INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, last_activity)
                       VALUES ('{REMOTE_CHILD}', 'remote-child', '{REMOTE_MACHINE}', 'claude', '{PROJECT}', 'active', '{NOW}');
                     INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id, provider, status,
                                             prompt, started_at, created_at, updated_at)
                       VALUES ('{REMOTE_RUN}', '{REMOTE_MACHINE}', '{PARENT}', '{REMOTE_CHILD}', 'claude', 'running',
                               'Fixture prompt.', '{NOW}', '{NOW}', '{NOW}');
                     INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id, project_id, agent_run_id)
                       VALUES ('{REMOTE_TERMINAL}', 'native', 'gobby', 'pending', 'remote-fixture', '{REMOTE_MACHINE}',
                               '{PROJECT}', '{REMOTE_RUN}');
                     UPDATE agent_runs SET terminal_id = '{REMOTE_TERMINAL}' WHERE id = '{REMOTE_RUN}';"
                ))?;
                let store = ReportedPaneStore::default();
                store.record_tail(
                    &REMOTE_TERMINAL.to_string(),
                    &REMOTE_MACHINE.to_string(),
                    &reported_run.to_string(),
                    "synthetic remote line one\nsynthetic remote line two\n".to_owned(),
                );
                extensions.insert(store);
            }
            let registry = ToolRegistry::new(vec![family(
                pool, None, None, &extensions, None, PreviewCapabilities::default(),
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
async fn get_agent_live_output_matches_reported_remote_tail() -> Result<()> {
    let fixture = Fixture::with_remote(Some(REMOTE_RUN)).await?;
    let vector = case(REMOTE_OUTPUT_CASES, "remote-live-output-stored-tail")?;
    let mut expected = vector["expect"]["result"].clone();
    expected["run_id"] = json!(REMOTE_RUN);
    expected["last_progress_at"] = json!(NOW);
    let actual = fixture
        .call("get_agent_live_output", json!({"run_id": REMOTE_RUN}))
        .await?;
    assert_eq!(actual, expected);
    fixture.close()
}

#[tokio::test]
async fn get_agent_live_output_omits_tail_reported_for_another_run() -> Result<()> {
    let fixture = Fixture::with_remote(Some(CAPTURED)).await?;
    let actual = fixture
        .call("get_agent_live_output", json!({"run_id": REMOTE_RUN}))
        .await?;
    assert_eq!(actual["run_id"], json!(REMOTE_RUN));
    assert_eq!(actual["live_output"]["available"], true);
    assert_eq!(actual["live_output"]["content"], "");
    assert_eq!(actual["live_output"]["char_count"], 0);
    fixture.close()
}

#[tokio::test]
async fn get_agent_result_matches_python() -> Result<()> {
    let fixture = Fixture::open().await?;
    let vector = case(RESULT_CASES, "local-agent-result-prefers-stored-report")?;
    let actual = fixture
        .call("get_agent_result", json!({"run_id": COMPLETED}))
        .await?;
    let mut expected = vector["expect"]["result"].clone();
    expected["run_id"] = json!(COMPLETED);
    for timestamp in [
        "last_progress_at",
        "started_at",
        "completed_at",
        "result_at",
    ] {
        expected[timestamp] = json!(NOW);
    }
    expected["capture"]["capture_id"] = json!(RESULT_CAPTURE);
    assert_eq!(actual, expected);
    fixture.close()
}

#[tokio::test]
async fn get_agent_result_skips_checkouts_owned_by_another_machine() -> Result<()> {
    const TASK: Uuid = Uuid::from_u128(15);
    const WORKTREE: Uuid = Uuid::from_u128(16);
    const CLONE: Uuid = Uuid::from_u128(17);

    let fixture = Fixture::open().await?;
    let checkout_parent = tempfile::tempdir()?;
    let checkout_path = checkout_parent.path().join("unavailable-checkout");
    let database_url = fixture.database.url().to_owned();
    tokio::task::spawn_blocking(move || -> Result<()> {
        let path = checkout_path.to_str().context("fixture path")?;
        let mut client = connect_readwrite_without_grant(&database_url)?;
        client.batch_execute(&format!(
            "INSERT INTO machines (id, owner_user_id) VALUES ('{REMOTE_MACHINE}', '{USER}');
             INSERT INTO tasks (id, project_id, title, seq_num)
               VALUES ('{TASK}', '{PROJECT}', 'Fixture task', 1);"
        ))?;
        client.execute(
            "INSERT INTO worktrees (id, project_id, machine_id, branch_name, worktree_path, status)
             VALUES ($1, $2, $3, 'fixture-worktree', $4, 'active')",
            &[&WORKTREE, &PROJECT, &REMOTE_MACHINE, &path],
        )?;
        client.execute(
            "INSERT INTO clones (id, project_id, machine_id, branch_name, clone_path, status)
             VALUES ($1, $2, $3, 'fixture-clone', $4, 'active')",
            &[&CLONE, &PROJECT, &REMOTE_MACHINE, &path],
        )?;
        client.batch_execute(&format!(
            "UPDATE agent_runs SET task_id = '{TASK}', worktree_id = '{WORKTREE}' WHERE id = '{CAPTURED}';
             UPDATE agent_runs SET task_id = '{TASK}', clone_id = '{CLONE}' WHERE id = '{COMPLETED}';"
        ))?;
        Ok(())
    }).await??;

    for run_id in [CAPTURED, COMPLETED] {
        let actual = fixture
            .call("get_agent_result", json!({"run_id": run_id}))
            .await?;
        assert_eq!(actual["success"], true, "{run_id}");
        assert_eq!(actual["dirty_paths"], json!([]), "{run_id}");
    }
    fixture.close()
}

#[tokio::test]
async fn get_running_agent_matches_python() -> Result<()> {
    let fixture = Fixture::open().await?;
    let args = json!({"run_id": RUNNING});
    let expected = recording("get_running_agent", &args)?;
    let actual = fixture.call("get_running_agent", args).await?;
    assert_eq!(actual["success"], expected["success"]);
    for field in ["run_id", "status"] {
        assert_eq!(actual["agent"][field], expected["agent"][field], "{field}");
    }
    assert!(actual["agent"].get("resume_metadata_json").is_none());
    let args = json!({"run_id": "none"});
    let expected = recording("get_running_agent", &args)?;
    let invalid = fixture.call("get_running_agent", args).await?;
    assert_eq!(invalid, expected);
    fixture.close()
}

#[tokio::test]
async fn list_agent_runs_matches_python() -> Result<()> {
    let fixture = Fixture::open().await?;
    let args = json!({"status": "running", "limit": 1});
    let expected = recording("list_agent_runs", &args)?;
    let actual = fixture.call("list_agent_runs", args).await?;
    assert_eq!(actual, expected);
    fixture.close()
}

#[tokio::test]
async fn list_running_agents_matches_python() -> Result<()> {
    let fixture = Fixture::open().await?;
    let args = json!({"scope": "build_wide", "status": "running"});
    let expected = recording("list_running_agents", &args)?;
    let actual = fixture.call("list_running_agents", args).await?;
    assert_eq!(actual, expected);
    fixture.close()
}

#[tokio::test]
async fn running_agent_stats_matches_python() -> Result<()> {
    let fixture = Fixture::open().await?;
    let args = json!({});
    let expected = recording("running_agent_stats", &args)?;
    let actual = fixture.call("running_agent_stats", args).await?;
    assert_eq!(actual, expected);
    fixture.close()
}
