use std::sync::Arc;

use super::*;
use axum::routing::post;
use axum::{Json, Router, http::StatusCode};
use gobby_core::config::FalkorConfig;
use gobby_core::falkor::GraphClient;
use gobby_daemon::lifecycle::worker_handshake::RunnerMode;
use gobby_daemon::mcp::routing::ToolKey;
use gobby_daemon::mcp::surface::GatewayMount;
use gobby_daemon::startup::StartForm;
use gobby_daemon::startup::readiness::{ProbeError, ReadinessConfig, ReadinessProbes};
use gobby_runtime::config_write::{ConfigWrite, commit};
use gobby_runtime::secrets::SecretStore;
use gobby_runtime::validation::candidate::{ConfigPatch, SecretUpdate};
use gobby_test_support::credentials::mint_session_token;
use gobby_test_support::falkor_store::{isolated_falkor, unique_graph_name};
use gobby_test_support::http_sender::{Credentials, agent, send_case};

const CHILD: &str = "startup_no_worker::memory_reads::serve_child";
const MARKER: &str = ".memory-read-fixture";
const SERVER: &str = "gobby-memory";
const GET: &str = "get_memory";
const RELATED: &str = "get_related_memories";
const GRAPH: &str = "search_knowledge_graph";
const PROTOCOL: &str = "2025-06-18";
const SIGNING_KEY: [u8; 32] = [0x4d; 32];

struct FixtureProbes;

impl ReadinessProbes for FixtureProbes {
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
#[ignore = "spawned by the isolated memory read tests"]
fn serve_child() -> Result<()> {
    anyhow::ensure!(std::env::var("GOBBY_TEST_PROTECT").as_deref() == Ok("1"));
    anyhow::ensure!(
        std::env::var_os("GOBBY_HOME").as_deref() == Some(std::env::current_dir()?.as_os_str())
    );
    let selection = std::fs::read_to_string(MARKER)?;
    let native_tools = match selection.as_str() {
        "native" => [GET, RELATED, GRAPH]
            .map(|tool| ToolKey::new(SERVER, tool))
            .to_vec(),
        "proxy" => Vec::new(),
        _ => anyhow::bail!("invalid isolated memory tool selection"),
    };
    gobby_daemon::logging::install_pre_config();
    gobby_daemon::serve::run_form_with_native_tools(
        StartForm::NoWorker,
        RunnerMode::Rust,
        GatewayMount::Native,
        &native_tools,
        |_| FixtureProbes,
    )?;
    Ok(())
}

fn serve(
    run: &RunDatabase,
    database: &mut postgres::Client,
    hub: bool,
    native: bool,
    configure: impl FnOnce(&FixtureRoot, &mut postgres::Client) -> Result<()>,
) -> Result<(Boot, FixtureRoot)> {
    let root = memory_fixture_root(run.url(), true)?;
    let path = root.bootstrap_path();
    let mut bootstrap: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    bootstrap["hub"] = json!(hub);
    bootstrap["front_door"]["routes"]["auth"] = json!("native");
    bootstrap["front_door"]["routes"]["hooks"] = json!("native");
    std::fs::write(path, serde_json::to_vec(&bootstrap)?)?;
    std::fs::write(root.path().join("machine_id"), MACHINE_ID)?;
    std::fs::write(
        root.path().join(MARKER),
        if native { "native" } else { "proxy" },
    )?;
    write_capability_signing_key(root.path(), &SIGNING_KEY)?;
    configure(&root, database)?;
    let mut boot = boot_with(
        &root,
        "memory-reads",
        &std::env::current_exe()?,
        |command| {
            command.args(["--exact", CHILD, "--ignored"]);
        },
    );
    wait_for_row_matching(&mut boot, root.ports.http, BOOT_WAIT, |row| {
        row["done"] == true && row["restart_recovery_pending"] != true
    })
    .map_err(anyhow::Error::msg)?;
    assert!(!root.path().join("backend-started").exists());
    let backend = SocketAddr::from(([127, 0, 0, 1], root.ports.http_backend()));
    assert!(TcpStream::connect_timeout(&backend, Duration::from_millis(500)).is_err());
    Ok((boot, root))
}

fn no_graph(root: &FixtureRoot, database: &mut postgres::Client) -> Result<()> {
    let mut epoch = memory_fixture_epoch();
    epoch["active_values"]["databases.falkordb.graph_search"] = json!(false);
    persist_fixture_epoch(database, root, &epoch)
}

struct Session {
    id: Uuid,
    project: Option<Uuid>,
    token: String,
}

fn seed_session(database: &mut postgres::Client, project: Uuid) -> Result<Session> {
    let session = Uuid::new_v4();
    let machine = id(MACHINE_ID);
    database.execute(
        "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status)
         VALUES ($1, $2, $3, 'codex', $4, 'active')",
        &[&session, &session.to_string(), &machine, &project],
    )?;
    let now = i64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())?;
    let token = mint_session_token(
        &SIGNING_KEY,
        &session.to_string(),
        &project.to_string(),
        MACHINE_ID,
        now,
        600,
    );
    Ok(Session {
        id: session,
        project: Some(project),
        token,
    })
}

#[derive(Clone, Copy, Debug)]
enum Entry {
    Http,
    Mcp,
}

fn call(
    root: &FixtureRoot,
    entry: Entry,
    session: &Session,
    tool: &str,
    args: Value,
) -> Result<(u16, Value)> {
    let base = format!("http://127.0.0.1:{}", root.ports.http);
    let client = agent();
    let credential = format!("Bearer {}", session.token);
    let session_id = session.id.to_string();
    let arguments = json!({
        "server_name": SERVER, "tool_name": tool, "arguments": args, "session_id": session_id,
    });
    let mut headers = json!({
        "Authorization": credential,
        "X-Gobby-Session-Id": session_id,
    });
    if let Some(project) = session.project {
        headers["X-Gobby-Caller-Project-Id"] = json!(project);
    }
    let (path, body) = match entry {
        Entry::Http => ("/api/mcp/tools/call", arguments),
        Entry::Mcp => {
            let url = format!("{base}/mcp");
            let project = session.project.context("MCP session project")?.to_string();
            let request = || {
                client
                    .post(&url)
                    .timeout(Duration::from_secs(5))
                    .set("Authorization", &credential)
                    .set("X-Gobby-Session-Id", &session_id)
                    .set("X-Gobby-Caller-Project-Id", &project)
                    .set("Accept", "application/json, text/event-stream")
                    .set("Mcp-Protocol-Version", PROTOCOL)
                    .set("Content-Type", "application/json")
            };
            let initialize = json!({
                "jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": {
                    "protocolVersion": PROTOCOL, "capabilities": {},
                    "clientInfo": {"name": "memory-read-fixture", "version": "1"},
                },
            });
            let initialized = request().send_string(&initialize.to_string())?;
            let mcp_id = initialized
                .header("Mcp-Session-Id")
                .context("MCP session ID")?;
            request()
                .set("Mcp-Session-Id", mcp_id)
                .send_string(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)?;
            headers["Accept"] = json!("application/json, text/event-stream");
            headers["Mcp-Protocol-Version"] = json!(PROTOCOL);
            headers["Mcp-Session-Id"] = json!(mcp_id);
            let body = json!({
                "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                "params": {"name": "call_tool", "arguments": arguments},
            });
            ("/mcp", body)
        }
    };
    let captured = send_case(
        &client,
        &base,
        &json!({
            "name": tool, "request": {
                "method": "POST", "path": path, "query": {}, "headers": headers, "body": body,
            },
        }),
        &Credentials::default(),
    )?;
    let response = &captured["response"];
    let status = u16::try_from(response["status"].as_u64().context("HTTP status")?)?;
    let body = &response["body"];
    if !matches!(entry, Entry::Mcp) || status != 200 {
        return Ok((status, body.clone()));
    }
    let message = match body.as_str() {
        Some(sse) => {
            let data = sse
                .lines()
                .find_map(|line| line.strip_prefix("data: "))
                .context("MCP response event")?;
            serde_json::from_str(data)?
        }
        None => body.clone(),
    };
    let result = &message["result"];
    let shaped = if let Some(structured) = result.get("structuredContent") {
        structured.clone()
    } else if let Some(text) = result["content"][0]["text"].as_str() {
        if result["isError"] == true {
            json!({"error": text})
        } else {
            serde_json::from_str(text)?
        }
    } else {
        message
    };
    Ok((status, shaped))
}

fn seed_projects(database: &mut postgres::Client) -> Result<(Uuid, Uuid)> {
    let project = Uuid::new_v4();
    let foreign = Uuid::new_v4();
    database.execute(
        "INSERT INTO projects (id, name) VALUES ($1, 'Memory reads'), ($2, 'Private neighbors')",
        &[&project, &foreign],
    )?;
    Ok((project, foreign))
}

fn initialize_database() -> Result<(RunDatabase, postgres::Client)> {
    let run = ready_database().context("memory reads require an isolated test hub")?;
    let mut database = client(run.url())?;
    seed(&mut database, true)?;
    Ok((run, database))
}

fn access(database: &mut postgres::Client, memory: Uuid, session: Uuid) -> Result<(i32, Value)> {
    let row = database.query_one(
        "SELECT m.access_count, coalesce(s.variables->'accessed_memory_ids', '[]')::text
         FROM memories m LEFT JOIN session_variables s ON s.session_id = $2 WHERE m.id = $1",
        &[&memory, &session],
    )?;
    Ok((row.get(0), serde_json::from_str(row.get(1))?))
}

#[test]
fn scoped_get_memory_records_access_without_python() -> Result<()> {
    for hub in [true, false] {
        let (run, mut database) = initialize_database()?;
        let (project, foreign) = seed_projects(&mut database)?;
        let memory = Uuid::new_v4();
        database.execute(
            "INSERT INTO memories (id, project_id, content) VALUES ($1, $2, 'Scoped memory')",
            &[&memory, &project],
        )?;
        let (_boot, root) = serve(&run, &mut database, hub, true, no_graph)?;
        let outsider = seed_session(&mut database, foreign)?;
        for (previous, entry) in [Entry::Http, Entry::Mcp].into_iter().enumerate() {
            let owner = seed_session(&mut database, project)?;
            let previous = i32::try_from(previous)?;
            let args = |session: &Session| json!({"memory_id": memory, "session_id": session.id});
            let reply = call(&root, entry, &owner, GET, args(&owner))?;
            assert_eq!(reply.0, 200, "{hub}/{entry:?}: {reply:?}");
            assert_eq!(reply.1["memory"]["id"], json!(memory), "{reply:?}");
            assert_eq!(reply.1["memory"]["content"], "Scoped memory", "{reply:?}");
            assert_eq!(reply.1["memory"]["access_count"], previous, "{reply:?}");
            assert_eq!(
                access(&mut database, memory, owner.id)?,
                (
                    previous + 1,
                    json!([{"memory_id": memory, "task_id": null}])
                ),
            );

            let denied = call(&root, entry, &outsider, GET, args(&outsider))?;
            assert!(denied.1.get("memory").is_none(), "{denied:?}");
            assert!(
                denied.1["error"]
                    .as_str()
                    .is_some_and(|e| e.contains("not found")),
                "{denied:?}",
            );
            assert_eq!(
                access(&mut database, memory, outsider.id)?,
                (previous + 1, json!([]))
            );
        }
    }
    Ok(())
}

#[test]
fn native_related_memories_reads_project_visible_crossrefs_without_python() -> Result<()> {
    for hub in [true, false] {
        let (run, mut database) = initialize_database()?;
        let (project, foreign) = seed_projects(&mut database)?;
        let [source, own, private, global] = std::array::from_fn(|_| Uuid::new_v4());
        database.execute(
            "INSERT INTO memories (id, project_id, content, is_global) VALUES
             ($1, $5, 'Source', false), ($2, $5, 'Own', false),
             ($3, $6, 'Foreign', false), ($4, $6, 'Shared', true)",
            &[&source, &own, &private, &global, &project, &foreign],
        )?;
        database.execute(
            "INSERT INTO memory_crossrefs (source_id, target_id, similarity)
             VALUES ($1, $2, 0.9), ($1, $3, 0.85), ($1, $4, 0.8)",
            &[&source, &own, &private, &global],
        )?;
        let (_boot, root) = serve(&run, &mut database, hub, true, no_graph)?;
        let owner = seed_session(&mut database, project)?;
        let outsider = seed_session(&mut database, foreign)?;
        for entry in [Entry::Http, Entry::Mcp] {
            let args = json!({"memory_id": source});
            let reply = call(&root, entry, &owner, RELATED, args.clone())?;
            assert_eq!(reply.0, 200, "{hub}/{entry:?}: {reply:?}");
            assert_eq!(reply.1["memory_id"], json!(source), "{reply:?}");
            assert_eq!(reply.1["count"], 2, "{reply:?}");
            let related = reply.1["related"].as_array().context("related rows")?;
            let observed: Vec<_> = related
                .iter()
                .map(|row| (&row["id"], &row["content"]))
                .collect();
            assert_eq!(
                observed,
                [
                    (&json!(own), &json!("Own")),
                    (&json!(global), &json!("Shared"))
                ]
            );
            for (row, expected) in related.iter().zip([0.9, 0.8]) {
                let similarity = row["similarity"]
                    .as_f64()
                    .context("cross-reference similarity")?;
                assert!((similarity - expected).abs() < 1e-6, "{row:?}");
            }
            let denied = call(&root, entry, &outsider, RELATED, args)?;
            assert!(denied.1.get("related").is_none(), "{denied:?}");
            assert!(
                denied.1["error"]
                    .as_str()
                    .is_some_and(|e| e.contains("not found")),
                "{denied:?}",
            );
        }
        let no_project = Session {
            id: owner.id,
            project: None,
            token: owner.token,
        };
        for (tool, args) in [
            (RELATED, json!({"memory_id": source})),
            (GRAPH, json!({"query": "Archive"})),
        ] {
            let refusal = call(&root, Entry::Http, &no_project, tool, args)?;
            assert_eq!(refusal.0, 401, "{hub}/{tool}: {refusal:?}");
            assert_eq!(refusal.1["code"], "identity_mismatch", "{refusal:?}");
            assert!(refusal.1.get("related").is_none(), "{refusal:?}");
            assert!(refusal.1.get("results").is_none(), "{refusal:?}");
        }
    }
    Ok(())
}

struct ReadGraph {
    config: FalkorConfig,
    name: String,
    client: GraphClient,
}

impl ReadGraph {
    fn seed(project: Uuid, foreign: Uuid) -> Result<Self> {
        let store = isolated_falkor()?.context("memory graph reads require the isolated graph")?;
        let config = FalkorConfig {
            host: store.host,
            port: store.port,
            password: Some(store.password),
        };
        let name = unique_graph_name("served_memory_reads");
        let client = GraphClient::from_config(&config, &name)?;
        let mut graph = Self {
            config,
            name,
            client,
        };
        for (id, project, name, vector) in [
            ("semantic", project, "Blue Heron", [1.0, 0.0, 0.0]),
            ("text", project, "Archive Ledger", [0.0, 1.0, 0.0]),
            (
                "foreign",
                foreign,
                "Archive Ledger Private",
                [1.0, 0.0, 0.0],
            ),
        ] {
            graph.client.query(
                "CREATE (e:_Entity {entity_key: $id, project_id: $project, name: $name,
                    is_global: false, entity_type: 'concept', embedding_dim: 3})
                 SET e.embedding = vecf32($vector)",
                Some(
                    [
                        ("id".to_owned(), json!(id).to_string()),
                        ("project".to_owned(), json!(project).to_string()),
                        ("name".to_owned(), json!(name).to_string()),
                        ("vector".to_owned(), json!(vector).to_string()),
                    ]
                    .into_iter()
                    .collect(),
                ),
            )?;
        }
        Ok(graph)
    }
}

impl Drop for ReadGraph {
    fn drop(&mut self) {
        let _ = self.client.delete_graph();
    }
}

async fn embedding_fixture(body: Json<Value>) -> (StatusCode, Json<Value>) {
    let inputs = &body["input"];
    if inputs == "shoreline marker" || inputs == &json!(["shoreline marker"]) {
        (
            StatusCode::OK,
            Json(json!({"data": [{"index": 0, "embedding": [1.0, 0.0, 0.0]}]})),
        )
    } else {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "embedding unavailable"})),
        )
    }
}

fn configure_graph(
    url: &str,
    database: &mut postgres::Client,
    root: &FixtureRoot,
    graph: &ReadGraph,
    port: u16,
    embedding_url: Option<&str>,
    runtime: &tokio::runtime::Runtime,
) -> Result<()> {
    let pool = Arc::new(Pool::build(
        url,
        PoolSettings {
            max_size: 2,
            application_name: "memory-read-config-fixture".to_owned(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?);
    let secrets = SecretStore::new(Arc::clone(&pool), root.path().to_owned());
    let revision = database
        .query_one("SELECT revision FROM config_state WHERE id = true", &[])?
        .get(0);
    let mut settings = json!({
        "databases.falkordb.host": graph.config.host,
        "databases.falkordb.port": port,
        "databases.falkordb.graph_name": graph.name,
        "databases.falkordb.graph_search": true,
    });
    if let Some(url) = embedding_url {
        settings["databases.qdrant.url"] = json!(url);
        settings["ai.embeddings.api_base"] = json!(format!("{url}/v1"));
        settings["ai.embeddings.model"] = json!("fixture-embedding");
        settings["ai.embeddings.dim"] = json!(3);
    }
    let patch = ConfigPatch {
        values: settings
            .as_object()
            .context("graph settings")?
            .iter()
            .map(|(key, value)| (key.clone(), gobby_core::json::Json::from(value)))
            .collect(),
        unset: BTreeSet::new(),
        secrets: vec![(
            "databases.falkordb.password".to_owned(),
            SecretUpdate {
                plaintext: graph
                    .config
                    .password
                    .clone()
                    .context("isolated graph credential")?,
                name: Some("memory_read_graph".to_owned()),
                category: "integration".to_owned(),
                description: None,
            },
        )],
    };
    runtime.block_on(commit(
        &pool,
        &secrets,
        &ConfigWrite {
            patch: &patch,
            expected_revision: revision,
            source: "fixture",
            allow_internal: true,
            namespace: None,
        },
    ))?;
    Ok(())
}

#[test]
fn native_graph_search_uses_embedding_and_substring_fallback_without_python() -> Result<()> {
    let runtime = tokio::runtime::Runtime::new()?;
    let listener = runtime.block_on(tokio::net::TcpListener::bind(("127.0.0.1", 0)))?;
    let embedding_url = format!("http://{}", listener.local_addr()?);
    runtime.spawn(async move {
        let app = Router::new().route("/v1/embeddings", post(embedding_fixture));
        axum::serve(listener, app)
            .await
            .expect("serve the isolated embedding response");
    });
    for hub in [true, false] {
        for embedding in [Some(embedding_url.as_str()), None] {
            let (run, mut database) = initialize_database()?;
            let (project, foreign) = seed_projects(&mut database)?;
            let graph = ReadGraph::seed(project, foreign)?;
            let (_boot, root) = serve(&run, &mut database, hub, true, |root, database| {
                configure_graph(
                    run.url(),
                    database,
                    root,
                    &graph,
                    graph.config.port,
                    embedding,
                    &runtime,
                )
            })?;
            let owner = seed_session(&mut database, project)?;
            for entry in [Entry::Http, Entry::Mcp] {
                if embedding.is_some() {
                    let reply = call(
                        &root,
                        entry,
                        &owner,
                        GRAPH,
                        json!({"query": "shoreline marker"}),
                    )?;
                    assert_graph_keys(&reply, &["semantic"])?;
                    assert!(reply.1["results"][0]["score"].is_number(), "{reply:?}");
                }
                let reply = call(&root, entry, &owner, GRAPH, json!({"query": "aRcHiVe"}))?;
                assert_graph_keys(&reply, &["text"])?;
                assert_eq!(reply.1["results"][0]["name"], "Archive Ledger", "{reply:?}");
            }
        }
    }
    Ok(())
}

fn assert_graph_keys(reply: &(u16, Value), expected: &[&str]) -> Result<()> {
    assert_eq!(reply.0, 200, "{reply:?}");
    let keys: Vec<_> = reply.1["results"]
        .as_array()
        .with_context(|| format!("graph results: {reply:?}"))?
        .iter()
        .map(|row| row["entity_key"].as_str().context("graph entity key"))
        .collect::<Result<_>>()?;
    assert_eq!(keys, expected, "{reply:?}");
    Ok(())
}

#[test]
fn native_graph_search_returns_empty_when_graph_is_unavailable() -> Result<()> {
    let runtime = tokio::runtime::Runtime::new()?;
    for hub in [true, false] {
        for configured in [false, true] {
            let (run, mut database) = initialize_database()?;
            let (project, foreign) = seed_projects(&mut database)?;
            let graph = configured
                .then(|| ReadGraph::seed(project, foreign))
                .transpose()?;
            let closed_port = ephemeral_port()?;
            let (_boot, root) = serve(
                &run,
                &mut database,
                hub,
                true,
                |root, database| match graph.as_ref() {
                    Some(graph) => configure_graph(
                        run.url(),
                        database,
                        root,
                        graph,
                        closed_port,
                        None,
                        &runtime,
                    ),
                    None => no_graph(root, database),
                },
            )?;
            let owner = seed_session(&mut database, project)?;
            for entry in [Entry::Http, Entry::Mcp] {
                let reply = call(&root, entry, &owner, GRAPH, json!({"query": "Archive"}))?;
                assert_graph_keys(&reply, &[])?;
            }
        }
    }
    Ok(())
}

#[test]
fn memory_reads_stay_on_proxy_by_default() -> Result<()> {
    let (run, mut database) = initialize_database()?;
    let (project, _) = seed_projects(&mut database)?;
    let (_boot, root) = serve(&run, &mut database, true, false, no_graph)?;
    let session = seed_session(&mut database, project)?;
    let memory = Uuid::new_v4();
    for (tool, arguments) in [
        (GET, json!({"memory_id": memory, "session_id": session.id})),
        (RELATED, json!({"memory_id": memory})),
        (GRAPH, json!({"query": "Archive"})),
    ] {
        let (status, body) = call(&root, Entry::Http, &session, tool, arguments)?;
        assert_eq!(status, 503, "{tool}: {body}");
        assert_eq!(body["backend"]["state"], "down", "{tool}: {body}");
    }
    Ok(())
}
