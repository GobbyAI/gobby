use super::*;
use gobby_daemon::lifecycle::worker_handshake::RunnerMode;
use gobby_daemon::mcp::surface::GatewayMount;
use gobby_daemon::startup::StartForm;
use gobby_daemon::startup::readiness::{ProbeError, ReadinessConfig, ReadinessProbes};
use gobby_test_support::credentials::mint_session_token;
use gobby_test_support::http_sender::{Credentials, agent, send_case};

const CHILD: &str = "startup_no_worker::memory_reads::serve_child";
const SERVER: &str = "gobby-memory";
const GET: &str = "get_memory";
const RELATED: &str = "get_related_memories";
const GRAPH: &str = "search_knowledge_graph";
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
    gobby_daemon::logging::install_pre_config();
    gobby_daemon::serve::run_form_with_native_tools(
        StartForm::NoWorker,
        RunnerMode::Rust,
        GatewayMount::Native,
        &[],
        |_| FixtureProbes,
    )?;
    Ok(())
}

fn serve(
    run: &RunDatabase,
    database: &mut postgres::Client,
    configure: impl FnOnce(&FixtureRoot, &mut postgres::Client) -> Result<()>,
) -> Result<(Boot, FixtureRoot)> {
    let root = memory_fixture_root(run.url(), true)?;
    let path = root.bootstrap_path();
    let mut bootstrap: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    bootstrap["hub"] = json!(true);
    bootstrap["front_door"]["routes"]["auth"] = json!("native");
    bootstrap["front_door"]["routes"]["hooks"] = json!("native");
    std::fs::write(path, serde_json::to_vec(&bootstrap)?)?;
    std::fs::write(root.path().join("machine_id"), MACHINE_ID)?;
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

fn call(root: &FixtureRoot, session: &Session, tool: &str, args: Value) -> Result<(u16, Value)> {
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
    let captured = send_case(
        &client,
        &base,
        &json!({
            "name": tool, "request": {
                "method": "POST", "path": "/api/mcp/tools/call", "query": {}, "headers": headers, "body": arguments,
            },
        }),
        &Credentials::default(),
    )?;
    let response = &captured["response"];
    let status = u16::try_from(response["status"].as_u64().context("HTTP status")?)?;
    Ok((status, response["body"].clone()))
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

#[test]
fn memory_reads_stay_on_proxy_by_default() -> Result<()> {
    let (run, mut database) = initialize_database()?;
    let (project, _) = seed_projects(&mut database)?;
    let (_boot, root) = serve(&run, &mut database, no_graph)?;
    let session = seed_session(&mut database, project)?;
    let memory = Uuid::new_v4();
    for (tool, arguments) in [
        (GET, json!({"memory_id": memory, "session_id": session.id})),
        (RELATED, json!({"memory_id": memory})),
        (GRAPH, json!({"query": "Archive"})),
    ] {
        let (status, body) = call(&root, &session, tool, arguments)?;
        assert_eq!(status, 503, "{tool}: {body}");
        assert_eq!(body["backend"]["state"], "down", "{tool}: {body}");
    }
    Ok(())
}
