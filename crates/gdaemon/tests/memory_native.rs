//! Real-serve acceptance coverage for the memory family cutover.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::net::{SocketAddr, TcpStream};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use gobby_core::bootstrap::read_hub_database_bootstrap_file;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_daemon::lifecycle::worker_handshake::RunnerMode;
use gobby_daemon::mcp::routing::ToolKey;
use gobby_daemon::mcp::surface::GatewayMount;
use gobby_daemon::startup::StartForm;
use gobby_daemon::startup::readiness::{ProbeError, ReadinessConfig, ReadinessProbes};
use gobby_test_support::http_sender::{Credentials, agent, send_case};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::common::fixture_isolation::{FixtureRoot, assert_fixture_isolation, fixture_command};
use crate::fixture_database::ready_database;

const MEMORY_LEDGER: &str =
    include_str!("../../../docs/contracts/parity-ledger-status.d/memory-skills.json");
const REMAINDER_LEDGER: &str =
    include_str!("../../../docs/contracts/parity-ledger-status.d/remainder.json");
const CHILD_TEST: &str = "memory_native::no_worker_child";
const BOOT_TIMEOUT: Duration = Duration::from_secs(30);
const STOP_TIMEOUT: Duration = Duration::from_secs(10);

const OWNED_ROWS: &[(&str, &[&str])] = &[
    (
        "MEM-1",
        &[
            "HTTP DELETE /api/memories/{memory_id}",
            "HTTP GET /api/memories",
            "HTTP GET /api/memories/search",
            "HTTP GET /api/memories/stats",
            "HTTP GET /api/memories/{memory_id}",
            "HTTP POST /api/memories",
            "HTTP POST /api/memories/{memory_id}/demote",
            "HTTP POST /api/memories/{memory_id}/move",
            "HTTP POST /api/memories/{memory_id}/promote",
            "HTTP POST /api/memories/{memory_id}/restore",
            "HTTP PUT /api/memories/{memory_id}",
            "MCP gobby-memory:backup_memories",
            "MCP gobby-memory:create_memory",
            "MCP gobby-memory:delete_memory",
            "MCP gobby-memory:demote_memory_from_global",
            "MCP gobby-memory:get_memory",
            "MCP gobby-memory:list_memories",
            "MCP gobby-memory:memory_stats",
            "MCP gobby-memory:move_memory",
            "MCP gobby-memory:promote_memory_to_global",
            "MCP gobby-memory:restore_memories",
            "MCP gobby-memory:restore_memory",
            "MCP gobby-memory:search_memories",
            "MCP gobby-memory:update_memory",
        ],
    ),
    (
        "MEM-2",
        &[
            "HTTP GET /api/memories/graph",
            "HTTP GET /api/memories/graph/counts",
            "HTTP GET /api/memories/graph/entities",
            "HTTP GET /api/memories/graph/entities/{entity_key}/neighbors",
            "HTTP GET /api/memories/graph/rebuild/status",
            "HTTP POST /api/memories/crossrefs/rebuild",
            "HTTP POST /api/memories/embeddings/reindex",
            "HTTP POST /api/memories/graph/clear",
            "HTTP POST /api/memories/graph/rebuild",
            "HTTP POST /api/memories/invalidate",
            "HTTP POST /api/memories/reconcile",
            "MCP gobby-memory:densify_knowledge_graph_cooccurrence",
            "MCP gobby-memory:get_related_memories",
            "MCP gobby-memory:rebuild_crossrefs",
            "MCP gobby-memory:rebuild_knowledge_graph",
            "MCP gobby-memory:recluster_knowledge_graph_entities",
            "MCP gobby-memory:reindex_embeddings",
            "MCP gobby-memory:search_knowledge_graph",
        ],
    ),
    (
        "MEM-3",
        &[
            "HTTP GET /memory/dream/{run_id}",
            "HTTP POST /memory/dream",
            "HTTP POST /memory/dream/{run_id}/revert",
            "MCP gobby-memory:memory_dream",
            "MCP gobby-memory:memory_dream_decisions",
            "MCP gobby-memory:memory_dream_revert",
            "MCP gobby-memory:memory_dream_status",
        ],
    ),
    (
        "MEM-4",
        &[
            "MCP gobby-memory:review_task_memories",
            "MCP gobby-memory:surface_memories",
            "MCP gobby-review-learning:list_check_keys",
            "MCP gobby-review-learning:recall_review_context",
            "MCP gobby-review-learning:recall_review_lessons_by_class",
            "MCP gobby-review-learning:recall_review_lessons_for_files",
            "MCP gobby-review-learning:record_review_lesson",
            "MCP gobby-review-learning:retire_review_lesson",
        ],
    ),
];

#[test]
fn cases_cover_the_memory_cutover_ledger() {
    let mut covered = BTreeSet::new();
    for (owner, rows) in OWNED_ROWS {
        for row in *rows {
            assert!(covered.insert(*row), "duplicate {owner} case {row}");
        }
    }

    let memory: Value =
        serde_json::from_str(MEMORY_LEDGER).expect("parse memory and skills ledger");
    let remainder: Value = serde_json::from_str(REMAINDER_LEDGER).expect("parse remainder ledger");
    let expected: BTreeSet<_> = memory
        .as_object()
        .expect("memory and skills ledger rows")
        .keys()
        .chain(remainder.as_object().expect("remainder ledger rows").keys())
        .map(String::as_str)
        .filter(|row| {
            row.starts_with("MCP gobby-memory:")
                || row.starts_with("MCP gobby-review-learning:")
                || (row.starts_with("HTTP ")
                    && (row.contains(" /api/memories") || row.contains(" /memory/dream")))
        })
        .collect();
    assert_eq!(
        covered
            .iter()
            .filter(|row| row.starts_with("HTTP "))
            .count(),
        25
    );
    assert_eq!(
        covered.iter().filter(|row| row.starts_with("MCP ")).count(),
        32
    );
    assert_eq!(covered, expected);
}

struct IsolatedProbes;

impl ReadinessProbes for IsolatedProbes {
    async fn postgres(&self) -> Result<bool, ProbeError> {
        Ok(true)
    }

    async fn qdrant(&self, _url: &str) -> bool {
        true
    }

    async fn falkor(&self, _config: &ReadinessConfig, _graph: &str) -> bool {
        true
    }
}

#[test]
#[ignore = "launched by the isolated memory serve acceptance test"]
fn no_worker_child() -> Result<()> {
    ensure!(std::env::var("GOBBY_TEST_PROTECT").as_deref() == Ok("1"));
    ensure!(
        std::env::var_os("GOBBY_HOME").as_deref() == Some(std::env::current_dir()?.as_os_str())
    );
    ensure!(std::path::Path::new(".memory-no-worker-fixture").is_file());
    gobby_daemon::logging::install_pre_config();
    let native_tools: Vec<_> = OWNED_ROWS
        .iter()
        .flat_map(|(_, rows)| rows.iter())
        .filter_map(|row| row.strip_prefix("MCP "))
        .map(|key| {
            let (server, tool) = key.split_once(':').expect("memory server and tool key");
            ToolKey::new(server, tool)
        })
        .collect();
    gobby_daemon::serve::run_form_with_native_tools(
        StartForm::NoWorker,
        RunnerMode::Rust,
        GatewayMount::Native,
        &native_tools,
        |_| IsolatedProbes,
    )?;
    Ok(())
}

struct NoWorker {
    child: Child,
    root: FixtureRoot,
}

impl NoWorker {
    fn start(database_url: &str, hub: bool) -> Result<Self> {
        let root = FixtureRoot::new(database_url);
        let bootstrap_path = root.bootstrap_path();
        let mut bootstrap: Value = serde_json::from_slice(&fs::read(&bootstrap_path)?)?;
        bootstrap["hub"] = json!(hub);
        bootstrap["front_door"]["routes"]["hooks"] = json!("native");
        bootstrap["front_door"]["routes"]["memory"] = json!("native");
        fs::write(bootstrap_path, serde_json::to_vec(&bootstrap)?)?;
        fs::write(root.path().join(".memory-no-worker-fixture"), [])?;

        let mut command = fixture_command(&std::env::current_exe()?, root.path());
        assert_fixture_isolation(&root, &command);
        let child = command
            .args(["--exact", CHILD_TEST, "--ignored", "--nocapture"])
            .stdin(Stdio::null())
            .stdout(File::create(root.path().join("memory-serve.stdout"))?)
            .stderr(File::create(root.path().join("memory-serve.stderr"))?)
            .spawn()?;
        let mut serve = Self { child, root };
        serve.wait_ready()?;
        serve.assert_backend_off();
        Ok(serve)
    }

    fn wait_ready(&mut self) -> Result<()> {
        let deadline = Instant::now() + BOOT_TIMEOUT;
        let url = self.url("/api/admin/startup-progress");
        let probe = agent();
        while Instant::now() < deadline {
            if let Some(status) = self.child.try_wait()? {
                anyhow::bail!("memory serve child exited during boot: {status}");
            }
            if probe
                .get(&url)
                .timeout(Duration::from_millis(500))
                .call()
                .ok()
                .and_then(|response| {
                    serde_json::from_reader::<_, Value>(response.into_reader()).ok()
                })
                .is_some_and(|progress| progress["done"] == true)
            {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(50));
        }
        anyhow::bail!("memory serve startup did not complete within {BOOT_TIMEOUT:?}");
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.root.ports.http)
    }

    fn assert_backend_off(&self) {
        assert!(!self.root.path().join("backend-started").exists());
        let backend = SocketAddr::from(([127, 0, 0, 1], self.root.ports.http_backend()));
        assert!(TcpStream::connect_timeout(&backend, Duration::from_millis(500)).is_err());
    }

    fn stop(mut self) -> Result<()> {
        ensure!(
            self.child.try_wait()?.is_none(),
            "memory serve exited early"
        );
        let result = Command::new("/bin/kill")
            .args(["-TERM", &self.child.id().to_string()])
            .status()?;
        ensure!(result.success(), "signal the memory serve child");
        let deadline = Instant::now() + STOP_TIMEOUT;
        while Instant::now() < deadline {
            if let Some(status) = self.child.try_wait()? {
                ensure!(status.success(), "memory serve shutdown failed: {status}");
                return Ok(());
            }
            thread::sleep(Duration::from_millis(50));
        }
        anyhow::bail!("memory serve did not shut down within {STOP_TIMEOUT:?}");
    }
}

impl Drop for NoWorker {
    fn drop(&mut self) {
        if self.child.try_wait().ok() == Some(None) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

#[test]
fn lists_native_memory_without_the_worker() -> Result<()> {
    for hub in [true, false] {
        let Some(database) = ready_database() else {
            return Ok(());
        };
        let mut db = connect_readwrite_without_grant(database.url())?;
        let user = Uuid::new_v4();
        db.execute(
            "INSERT INTO users (id, email, name, password_hash) VALUES ($1, $2, 'Fixture', 'fixture')",
            &[&user, &format!("{user}@example.test")],
        )?;
        db.execute(
            "INSERT INTO config_store (key, value) VALUES ('test_mode', 'true') \
             ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
            &[],
        )?;
        drop(db);

        let serve = NoWorker::start(database.url(), hub)?;
        let key = read_hub_database_bootstrap_file(&serve.root.bootstrap_path())?
            .and_then(|bootstrap| bootstrap.api_key)
            .context("the isolated daemon must publish an operator API key")?;
        let case = json!({
            "name": "native_memory_list",
            "credential": "operator",
            "request": {"method": "GET", "path": "/api/memories", "headers": {}},
        });
        let credentials = Credentials {
            operator_key: Some(key),
            ..Credentials::default()
        };
        let capture = send_case(&agent(), &serve.url(""), &case, &credentials);
        serve.assert_backend_off();
        serve.stop()?;

        let capture = capture.context("read the isolated memory route")?;
        let response = &capture["response"];
        let body = &response["body"];
        assert_eq!(
            response["status"], 200,
            "native memory list, hub={hub}: {body}"
        );
        assert_eq!(body["memories"], json!([]), "hub={hub}: {body}");
        assert_eq!(body["total_memories"], 0, "hub={hub}: {body}");
    }
    Ok(())
}
