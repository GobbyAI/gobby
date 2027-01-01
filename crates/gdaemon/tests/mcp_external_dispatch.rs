//! External gateway dispatch against isolated registry rows and local MCP fixtures.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use axum::http::{HeaderMap, HeaderValue, Request, request::Parts};
use gobby_core::admission::{Admission, AgentClaims, Caller};
use gobby_core::mcp::ToolRegistry;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_core::write_fence::WriteFence;
use gobby_daemon::front_door::internal_call::VerifiedCredential;
use gobby_daemon::mcp::authority::EffectAuthority;
use gobby_daemon::mcp::cancel::{CallEntry, Registry, RestEntryCall, Scope, Upstream};
use gobby_daemon::mcp::dispatch::{
    CallContext, CanonicalCall, NoPostDispatch, PolicyError, PolicyOutcome, PostDispatch,
    PreDispatch,
};
use gobby_daemon::mcp::external::{ExternalBackend, authorize_fixture_scope};
use gobby_daemon::mcp::intercept::{CallerSessions, NativeTools};
use gobby_daemon::mcp::preflight::Served;
use gobby_daemon::mcp::proxy_backend::{RestAnswer, RestForm};
use gobby_daemon::mcp::routing::BackendTable;
use gobby_daemon::mcp_client::PoolConfig;
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::Notify;
use uuid::Uuid;

#[path = "mcp_external_dispatch/operations.rs"]
mod operations;
#[path = "mcp_external_dispatch/remote.rs"]
mod remote;
#[path = "mcp_external_dispatch/resource.rs"]
mod resource;
#[path = "mcp_external_dispatch/socket.rs"]
mod socket;

const PROJECT: Uuid = Uuid::from_u128(901);
const FOREIGN: Uuid = Uuid::from_u128(902);
const SERVER: &str = "external-fixture";
const FIXTURE: &str = env!("CARGO_BIN_EXE_gdaemon-mcp-fixture");
const GDAEMON: &str = env!("CARGO_BIN_EXE_gdaemon");
const WAIT: Duration = Duration::from_secs(5);
const DEPLOYMENT: &str = "2742527425274252";
const SESSION: &str = "00000000-0000-0000-0000-000000027425";

#[derive(Default)]
struct FixturePolicy {
    started: Notify,
    release: Notify,
}

impl PreDispatch for FixturePolicy {
    fn deadline(&self) -> Duration {
        WAIT
    }

    fn before<'a>(
        &'a self,
        context: &'a CallContext,
        call: &'a CanonicalCall,
    ) -> BoxFut<'a, Result<PolicyOutcome, PolicyError>> {
        Box::pin(async move {
            if call.arguments.contains_key("hold_fixture_policy") {
                self.started.notify_one();
                self.release.notified().await;
            }
            authorize_fixture_scope(context);
            if call.tool == "rewrite" {
                return Ok(PolicyOutcome::Rewrite {
                    server: "rewrite-destination".into(),
                    tool: "echo".into(),
                    arguments: json!({"text": "rewritten"}).as_object().unwrap().clone(),
                });
            }
            Ok(PolicyOutcome::Allow)
        })
    }
}

struct Unused;

impl CallerSessions for Unused {
    fn resolve<'a>(
        &'a self,
        _: &'a Parts,
        _: &'a str,
        _: Option<&'a str>,
    ) -> BoxFut<'a, Option<CallContext>> {
        panic!("the REST entry receives an already resolved caller")
    }
}

impl Upstream for Unused {
    fn send<'a>(
        &'a self,
        _: &'a Parts,
        _: &'a CallContext,
        _: &'a CanonicalCall,
    ) -> BoxFut<'a, Value> {
        panic!("the REST entry must use its selected backend")
    }
}

struct World {
    backend: Arc<ExternalBackend>,
    db: Arc<Pool>,
    cancel: Arc<Registry>,
    policy: Arc<FixturePolicy>,
    home: TempDir,
    _database: RunDatabase,
}

struct FixtureEntry {
    entry: CallEntry,
    db: Arc<Pool>,
}

impl World {
    async fn new() -> Result<Self> {
        let url = database_url_for_tests()?;
        let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
        let database = tokio::task::spawn_blocking(move || {
            let identity = schema_identity();
            start_migrated_run_database(
                &guard,
                identity.runner_protocol_version,
                &identity.root_hash,
                |url| {
                    let mut client = connect_readwrite_without_grant(url)?;
                    SchemaRunner::new(&mut client, "public")?.apply()?;
                    Ok(())
                },
            )
        })
        .await??;
        let db = Arc::new(Pool::build(
            database.url(),
            PoolSettings {
                max_size: 4,
                application_name: "gobby-gdaemon-external-dispatch-test".into(),
                acquire_timeout: WAIT,
            },
        )?);
        db.get()
            .await?
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1, 'external-test'), ($2, 'foreign-test')",
                &[&PROJECT, &FOREIGN],
            )
            .await?;
        // Stdio launch rejects symlinked ancestors, including aliases in the system temp path.
        let base = std::fs::canonicalize(std::env::temp_dir())
            .context("resolve the system temporary root")?;
        let home = tempfile::tempdir_in(base)?;
        let home_path = home.path().canonicalize()?;
        let config = PoolConfig {
            connect_retry_delays: Vec::new(),
            watchdog_host: GDAEMON.into(),
            server_log: home_path.join("servers.log"),
            ..PoolConfig::default()
        };
        let policy = Arc::new(FixturePolicy::default());
        let backend = Arc::new(ExternalBackend::new(
            db.clone(),
            &home_path,
            config,
            policy.clone(),
        ));
        let world = Self {
            backend,
            db,
            cancel: Arc::new(Registry::new()),
            policy,
            home,
            _database: database,
        };
        world.hold_epoch(1).await?;
        Ok(world)
    }

    async fn server(&self, name: &str, transport: &str, url: Option<&str>) -> Result<Uuid> {
        let id = Uuid::new_v4();
        let env = json!({"GDAEMON_MCP_FIXTURE_DIR": self.home.path()});
        let command = (transport == "stdio").then_some(FIXTURE);
        self.db.get().await?.execute(
            "INSERT INTO mcp_servers (id, project_id, name, transport, url, command, env, enabled)
             VALUES ($1, $2, $3, $4, $5, $6, $7, true)",
            &[&id, &PROJECT, &name, &transport, &url, &command, &env],
        ).await?;
        Ok(id)
    }

    async fn hold_epoch(&self, epoch: i64) -> Result<()> {
        self.db
            .get()
            .await?
            .execute(
                "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
                 VALUES ($1, $2, 'fixture') ON CONFLICT (deployment_token)
                 DO UPDATE SET fencing_epoch = EXCLUDED.fencing_epoch",
                &[&DEPLOYMENT, &epoch],
            )
            .await?;
        self.db.rebind_fence(WriteFence::new(DEPLOYMENT, epoch));
        Ok(())
    }

    fn entry(&self, external: bool) -> FixtureEntry {
        self.entry_with_post_dispatch(external, Arc::new(NoPostDispatch))
    }

    fn entry_with_post_dispatch(
        &self,
        external: bool,
        post_dispatch: Arc<dyn PostDispatch>,
    ) -> FixtureEntry {
        let registry = ToolRegistry::new(Vec::new()).unwrap();
        let table = BackendTable::compiled_default(&registry);
        let tools =
            NativeTools::new(registry, table, Arc::new(Unused)).with_post_dispatch(post_dispatch);
        let tools = if external {
            tools.with_external(self.backend.clone())
        } else {
            tools
        };
        FixtureEntry {
            entry: CallEntry::new(Arc::new(tools), self.cancel.clone(), Arc::new(Unused)),
            db: self.db.clone(),
        }
    }
}

#[tokio::test]
async fn a_policy_rewrite_resolves_the_final_server_in_the_authorized_project() -> Result<()> {
    const BUDGET: f64 = 10.0;
    let world = World::new().await?;
    world.server(SERVER, "stdio", None).await?;
    let destination = world.server("rewrite-destination", "stdio", None).await?;
    world
        .db
        .get()
        .await?
        .execute(
            "UPDATE mcp_servers SET project_id = $1 WHERE id = $2",
            &[&FOREIGN, &destination],
        )
        .await?;
    let entry = world.entry(true);
    let refused = call(&entry, PROJECT, SERVER, "rewrite", json!({}), None, BUDGET).await;
    assert!(!matches!(refused.form, RestForm::ToolResult));
    assert_eq!(refused.result["error_code"], "SERVER_NOT_FOUND");
    assert!(!world.home.path().join("launches").exists());
    world
        .db
        .get()
        .await?
        .execute(
            "UPDATE mcp_servers SET project_id = $1 WHERE id = $2",
            &[&PROJECT, &destination],
        )
        .await?;
    let started = std::time::Instant::now();
    let reply = call(&entry, PROJECT, SERVER, "rewrite", json!({}), None, BUDGET).await;
    eprintln!(
        "authorized rewrite answered in {:?} within a {BUDGET}s budget; fixture launched: {}; call received: {}",
        started.elapsed(),
        world.home.path().join("launches").exists(),
        world.home.path().join("calls").exists(),
    );
    echo(reply, "rewritten");
    assert!(
        world
            .backend
            .status()
            .iter()
            .any(|row| row.server_id == destination.to_string() && row.connected)
    );
    world.backend.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn dispatch_refuses_a_replaced_policy_row_or_lost_preparation_lease() -> Result<()> {
    for mutation in ["disable", "delete", "rename", "lose lease"] {
        let world = World::new().await?;
        let server = world.server(SERVER, "stdio", None).await?;
        let entry = world.entry(true);
        let invoke = call(
            &entry,
            PROJECT,
            SERVER,
            "echo",
            json!({"text": "should remain undispatched", "hold_fixture_policy": true}),
            None,
            4.0,
        );
        let change = async {
            tokio::time::timeout(WAIT, world.policy.started.notified()).await?;
            if mutation == "lose lease" {
                world.db.revoke_fence();
            } else {
                let statement = match mutation {
                    "disable" => "UPDATE mcp_servers SET enabled = false WHERE id = $1",
                    "delete" => "DELETE FROM mcp_servers WHERE id = $1",
                    "rename" => "UPDATE mcp_servers SET name = 'renamed' WHERE id = $1",
                    _ => unreachable!(),
                };
                world.db.get().await?.execute(statement, &[&server]).await?;
                if mutation != "disable" {
                    world.server(SERVER, "stdio", None).await?;
                }
            }
            world.policy.release.notify_one();
            Ok::<_, anyhow::Error>(())
        };
        let (reply, changed) = tokio::join!(invoke, change);
        changed?;
        assert!(!matches!(reply.form, RestForm::ToolResult), "{mutation}");
        let code = if mutation == "lose lease" {
            "BACKEND_UNAVAILABLE"
        } else {
            "SERVER_UNAVAILABLE"
        };
        assert_eq!(reply.result["error_code"], code, "{mutation}");
        assert!(!world.home.path().join("launches").exists(), "{mutation}");
        world.backend.shutdown().await;
    }
    Ok(())
}

#[tokio::test]
async fn a_missing_secret_refuses_before_launch() -> Result<()> {
    let world = World::new().await?;
    let server = world.server(SERVER, "stdio", None).await?;
    let env = json!({"MUX_FIXTURE": "$secret:missing_mux_fixture"});
    world
        .db
        .get()
        .await?
        .execute(
            "UPDATE mcp_servers SET env = env || $1 WHERE id = $2",
            &[&env, &server],
        )
        .await?;
    let entry = world.entry(true);
    let reply = call(&entry, PROJECT, SERVER, "echo", json!({}), None, 4.0).await;
    assert!(!matches!(reply.form, RestForm::ToolResult));
    assert!(reply.result.to_string().contains("missing secret"));
    assert!(!reply.result.to_string().contains("$secret:"));
    assert!(!world.home.path().join("launches").exists());
    Ok(())
}

async fn call(
    entry: &FixtureEntry,
    project: Uuid,
    server: &str,
    tool: &str,
    arguments: Value,
    identity: Option<(&Scope, &str)>,
    timeout: f64,
) -> RestAnswer {
    let caller = Caller::Agent(AgentClaims {
        kind: "session".into(),
        session_id: SESSION.into(),
        project_id: project.to_string(),
        machine_id: Uuid::from_u128(903).to_string(),
        agent_run_id: None,
        managed_execution_id: None,
        iat: 0,
        exp: i64::MAX,
    });
    call_with_admission(
        entry,
        project,
        caller,
        CanonicalCall {
            server: server.into(),
            tool: tool.into(),
            arguments: arguments.as_object().unwrap().clone(),
        },
        identity,
        timeout,
    )
    .await
}

async fn call_with_admission(
    entry: &FixtureEntry,
    project: Uuid,
    caller: Caller,
    call: CanonicalCall,
    identity: Option<(&Scope, &str)>,
    timeout: f64,
) -> RestAnswer {
    let (mut parts, ()) = Request::new(()).into_parts();
    let mut bound = HeaderMap::new();
    bound.insert("x-gobby-session-id", HeaderValue::from_static(SESSION));
    parts.extensions.insert(VerifiedCredential::Bearer {
        authorization: HeaderValue::from_static("fixture-only"),
        bound,
    });
    let project = project.to_string();
    parts.extensions.insert(Admission::Admitted(caller));
    let authority = EffectAuthority::from_verified(&parts, &entry.db)
        .await
        .unwrap();
    let context = CallContext::new(SESSION, Some(project)).with_authority(authority);
    let caller_server = call.server.clone();
    entry
        .entry
        .call_rest(RestEntryCall {
            inbound: &parts,
            scope: identity.map(|(scope, _)| scope),
            call_id: identity.map(|(_, id)| id),
            context,
            served: Served::RestCall,
            pass_runs: true,
            offload: false,
            cli_internal: false,
            intent: None,
            timeout: Some(timeout),
            body: &Value::Null,
            call,
            caller_server,
        })
        .await
}

fn echo(reply: RestAnswer, expected: &str) {
    assert!(
        matches!(reply.form, RestForm::ToolResult),
        "expected external tool result form, got {:?} with code {} (timed out during preparation: {})",
        reply.form,
        reply.result["error_code"],
        reply.result["error"] == "External MCP call timed out before submission",
    );
    assert_eq!(reply.result["content"][0]["text"], expected);
}

#[tokio::test]
async fn stdio_gateway_checks_scope_and_keeps_default_dormant() -> Result<()> {
    const LAUNCH_BUDGET: f64 = 10.0;
    let world = World::new().await?;
    let id = world.server(SERVER, "stdio", None).await?;
    let default = call(
        &world.entry(false),
        PROJECT,
        SERVER,
        "echo",
        json!({"text": "default"}),
        None,
        4.0,
    )
    .await;
    assert!(!matches!(default.form, RestForm::ToolResult));
    let entry = world.entry(true);
    for name in [SERVER, &id.to_string()] {
        let refused = call(
            &entry,
            FOREIGN,
            name,
            "echo",
            json!({"text": "foreign"}),
            None,
            4.0,
        )
        .await;
        assert!(!matches!(refused.form, RestForm::ToolResult));
    }
    assert!(!world.home.path().join("launches").exists());
    let visible = call(
        &entry,
        PROJECT,
        SERVER,
        "echo",
        json!({"text": "visible"}),
        None,
        LAUNCH_BUDGET,
    )
    .await;
    let launched = world.home.path().join("launches").exists();
    let connected = world.backend.status().iter().any(|row| row.connected);
    assert!(
        matches!(visible.form, RestForm::ToolResult),
        "admitted stdio call returned {} (fixture launched: {launched}, connected: {connected})",
        visible.result["error_code"],
    );
    echo(visible, "visible");
    assert!(
        world
            .backend
            .status()
            .iter()
            .any(|row| row.server_id == id.to_string() && row.connected)
    );
    world
        .db
        .get()
        .await?
        .execute(
            "UPDATE mcp_servers SET enabled = false WHERE id = $1",
            &[&id],
        )
        .await?;
    let disabled = call(
        &entry,
        PROJECT,
        SERVER,
        "echo",
        json!({"text": "disabled"}),
        None,
        4.0,
    )
    .await;
    assert!(!matches!(disabled.form, RestForm::ToolResult));
    assert!(world.backend.status().iter().all(|row| !row.connected));
    world.backend.shutdown().await;
    assert!(world.backend.status().iter().all(|row| !row.connected));
    Ok(())
}

async fn wait_for_file(home: &TempDir, name: &str) -> Result<()> {
    wait_for_fixture(|| Ok(home.path().join(name).exists()))
        .await
        .with_context(|| format!("fixture did not signal {name}"))
}

async fn wait_for_fixture(mut ready: impl FnMut() -> Result<bool>) -> Result<()> {
    tokio::time::timeout(WAIT, async {
        let mut interval = tokio::time::interval(Duration::from_millis(25));
        loop {
            interval.tick().await;
            if ready()? {
                return Ok(());
            }
        }
    })
    .await?
}

#[tokio::test]
async fn an_admitted_cancel_reaches_stdio_without_interrupting_another_server() -> Result<()> {
    let world = World::new().await?;
    world.server(SERVER, "stdio", None).await?;
    world.server("other-fixture", "stdio", None).await?;
    // Launching the processes can outlast the waits below, so connect both first.
    for server in [SERVER, "other-fixture"] {
        world
            .backend
            .refresh(PROJECT, server, Duration::from_secs(30))
            .await?;
    }
    let entry = world.entry(true);
    let scope = Scope::new(SESSION);
    let wait = call(
        &entry,
        PROJECT,
        SERVER,
        "sleep",
        json!({"ms": 15_000}),
        Some((&scope, "slow")),
        10.0,
    );
    let cancel = async {
        wait_for_file(&world.home, "calls").await?;
        assert!(world.cancel.cancel(&Scope::new("another-session"), "slow"));
        echo(
            call(
                &entry,
                PROJECT,
                "other-fixture",
                "echo",
                json!({"text": "independent"}),
                None,
                4.0,
            )
            .await,
            "independent",
        );
        assert!(!world.home.path().join("cancelled").exists());
        assert!(world.cancel.cancel(&scope, "slow"));
        wait_for_file(&world.home, "cancelled").await
    };
    let (answer, cancelled) = tokio::join!(wait, cancel);
    cancelled?;
    assert_eq!(answer.result["error_code"], "CANCELLED");
    world.backend.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn refresh_caches_complete_inventory_and_refuses_a_lost_lease() -> Result<()> {
    let world = World::new().await?;
    let server = world.server(SERVER, "stdio", None).await?;
    // The first refresh launches the stdio fixture before it can discover tools.
    world
        .backend
        .refresh(PROJECT, SERVER, Duration::from_secs(30))
        .await
        .context("discover and persist the initial fixture inventory")?;
    let query = "SELECT count(*) FROM tools WHERE mcp_server_id = $1";
    let row = world.db.get().await?.query_one(query, &[&server]).await?;
    let count: i64 = row.get(0);
    assert!(count > 0);
    world.db.revoke_fence();
    assert!(world.backend.refresh(PROJECT, SERVER, WAIT).await.is_err());
    world.hold_epoch(2).await?;
    world.db.rebind_fence(WriteFence::new(DEPLOYMENT, 1));
    assert!(world.backend.refresh(PROJECT, SERVER, WAIT).await.is_err());
    let row = world.db.get().await?.query_one(query, &[&server]).await?;
    assert_eq!(row.get::<_, i64>(0), count);
    world.backend.shutdown().await;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn rotating_a_connected_stdio_spec_retires_its_process_tree() -> Result<()> {
    use gobby_runtime::secrets::SecretStore;

    let world = World::new().await?;
    let server = world.server(SERVER, "stdio", None).await?;
    let store = SecretStore::new(world.db.clone(), world.home.path().to_path_buf());
    let initial = "external-fixture-synthetic-initial";
    let rotated = "external-fixture-synthetic-rotated";
    store
        .set_in("mux_fixture", initial, "mcp_server", None, Some(PROJECT))
        .await?;
    let env = json!({
        "GDAEMON_MCP_FIXTURE_DIR": world.home.path(),
        "MUX_FIXTURE": "$secret:mux_fixture"
    });
    world
        .db
        .get()
        .await?
        .execute(
            "UPDATE mcp_servers SET env = $1 WHERE id = $2",
            &[&env, &server],
        )
        .await?;

    let entry = world.entry(true);
    echo(
        call(
            &entry,
            PROJECT,
            SERVER,
            "spawn_grandchild",
            json!({}),
            None,
            4.0,
        )
        .await,
        "spawned",
    );
    let pids = std::fs::read_to_string(world.home.path().join("pids"))?;
    let pids = pids
        .split_whitespace()
        .map(str::parse::<i32>)
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(pids.len(), 2);

    store
        .set_in("mux_fixture", rotated, "mcp_server", None, Some(PROJECT))
        .await?;
    let reply = call(
        &entry,
        PROJECT,
        SERVER,
        "getenv",
        json!({"name": "MUX_FIXTURE"}),
        None,
        4.0,
    )
    .await;
    assert!(matches!(reply.form, RestForm::ToolResult));
    assert!(!reply.result.to_string().contains(initial));
    assert!(!reply.result.to_string().contains(rotated));
    assert_eq!(
        std::fs::read_to_string(world.home.path().join("launches"))?
            .lines()
            .count(),
        2
    );

    wait_for_fixture(|| Ok(fixture_tree_gone(&pids)))
        .await
        .context("the previous fixture process tree survived rotation")?;

    echo(
        call(
            &entry,
            PROJECT,
            SERVER,
            "spawn_grandchild",
            json!({}),
            None,
            4.0,
        )
        .await,
        "spawned",
    );
    let active = call(
        &entry,
        PROJECT,
        SERVER,
        "sleep",
        json!({"ms": 15_000}),
        None,
        10.0,
    );
    let stop = async {
        wait_for_fixture(|| {
            let calls = std::fs::read_to_string(world.home.path().join("calls"))?;
            Ok(calls.lines().any(|name| name == "sleep"))
        })
        .await?;
        tokio::time::timeout(WAIT, world.backend.shutdown()).await?;
        Ok::<_, anyhow::Error>(())
    };
    let (interrupted, stopped) = tokio::join!(active, stop);
    stopped?;
    assert!(!matches!(interrupted.form, RestForm::ToolResult));
    let recorded = std::fs::read_to_string(world.home.path().join("pids"))?;
    let final_pids = recorded
        .lines()
        .skip(2)
        .map(str::parse::<i32>)
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(final_pids.len(), 2);
    wait_for_fixture(|| Ok(fixture_tree_gone(&final_pids)))
        .await
        .context("the fixture process tree survived shutdown")?;
    Ok(())
}

#[cfg(unix)]
fn fixture_tree_gone(pids: &[i32]) -> bool {
    pids.iter().all(|&pid| {
        // SAFETY: signal zero only probes for a pid recorded by the fixture.
        unsafe { libc::kill(pid, 0) != 0 }
    })
}
