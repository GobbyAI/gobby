//! The management rows are selectable independently of the external MCP gateway.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::future::Future;
use std::io::{self, Write};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use gobby_core::admission::{Admission, AgentClaims, Caller};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::{ConfigEpoch, ContextParts, Extensions, FamilyContext, config_channel};
use gobby_core::family::{FramePublisher, PublishRefused};
use gobby_core::mcp::{ToolCaller, ToolContext};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::project::GLOBAL_PROJECT_ID;
use gobby_daemon::front_door::FrontDoorState;
use gobby_daemon::front_door::auth::AuthState;
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::routes::{FAMILIES, RouteTable};
use gobby_daemon::mcp::registry::lifecycle::{LifecycleEffect, ServerHealth};
use gobby_daemon::mcp::registry::{ServerRow, resolve};
use gobby_daemon::mcp::registry_hook::{ServeDeps, TemplatesHome, production_registry};
use gobby_daemon::mcp::routing::{Backend, BackendTable};
use gobby_test_support::database::RunDatabase;
use serde_json::{Value, json};
use tower_service::Service;
use tracing::instrument::WithSubscriber;
use uuid::Uuid;

const MANAGEMENT: &str = "mcp-registry";
const ADD_HTTP: &str = include_str!("../../../tests/contracts/v3/mux_servers_add_http.json");
const LIST: &str = include_str!("../../../tests/contracts/v3/mux_servers_list.json");
const UPDATE: &str = include_str!("../../../tests/contracts/v3/mux_servers_update.json");
const PATCH: &str = include_str!("../../../tests/contracts/v3/mux_servers_patch_disable.json");
const IMPORT: &str = include_str!("../../../tests/contracts/v3/mux_servers_import_project.json");
const REMOVE: &str = include_str!("../../../tests/contracts/v3/mux_servers_delete.json");
const PROJECT: Uuid = Uuid::from_u128(420);
const SEED_ID: Uuid = Uuid::from_u128(423);
const FOREIGN: Uuid = Uuid::from_u128(424);
const SOURCE: Uuid = Uuid::from_u128(425);
const SYNTHETIC_SECRET: &str = "fixture-value-that-must-not-be-returned";

fn selected_management() -> Result<(FrontDoorState, RouteTable)> {
    let auth = Arc::new(AuthState::new(
        "unserved-test-fixture".into(),
        None,
        Default::default(),
    )?);
    let state = FrontDoorState::new("127.0.0.1:0".parse()?, BackendState::Down, auth);
    let selected = RouteTable::new(
        FAMILIES,
        &BTreeMap::from([(MANAGEMENT.into(), RouteBackend::Native)]),
        &state,
    );
    Ok((state, selected))
}

fn admitted_management_router(state: &FrontDoorState) -> Router {
    // Exercise the native handler after admission, without minting credentials.
    // Selection and the default proxy route are exercised through RouteTable separately.
    FAMILIES
        .iter()
        .find(|family| family.name() == MANAGEMENT)
        .map_or_else(Router::new, |family| {
            family.router().with_state(state.clone())
        })
}

#[test]
fn recorded_management_rows_default_to_native_and_can_be_proxied() -> Result<()> {
    let (state, _) = selected_management()?;
    let default = RouteTable::new(FAMILIES, &BTreeMap::new(), &state);
    let proxied = RouteTable::new(
        FAMILIES,
        &BTreeMap::from([(MANAGEMENT.into(), RouteBackend::Proxy)]),
        &state,
    );
    for fixture in [LIST, ADD_HTTP, UPDATE, PATCH, IMPORT, REMOVE] {
        let fixture: Value = serde_json::from_str(fixture)?;
        let request = &fixture["request"];
        let method = Method::from_bytes(request["method"].as_str().unwrap().as_bytes())?;
        let path = request["path"].as_str().unwrap();
        assert_eq!(
            default.claim_owner(&method, path, false),
            Some(MANAGEMENT),
            "{method} {path}"
        );
        assert_ne!(
            proxied.claim_owner(&method, path, false),
            Some(MANAGEMENT),
            "{method} {path} must stay on the explicitly proxied path"
        );
    }
    assert_ne!(
        default.claim_owner(&Method::POST, "/api/mcp/tools/call", false),
        Some(MANAGEMENT)
    );
    assert_ne!(
        default.claim_owner(&Method::GET, "/api/mcp/servers/unowned/deeper", false),
        Some(MANAGEMENT)
    );
    let family = FAMILIES
        .iter()
        .find(|family| family.name() == MANAGEMENT)
        .context("MCP registry route family is missing")?;
    assert_eq!(family.default_backend(), RouteBackend::Native);
    Ok(())
}

#[tokio::test]
async fn invalid_management_requests_match_recorded_responses() -> Result<()> {
    let (state, _) = selected_management()?;
    let router = admitted_management_router(&state);
    let fixtures = [
        include_str!("../../../tests/contracts/v3/mux_servers_add_missing_name.json"),
        include_str!("../../../tests/contracts/v3/mux_servers_patch_enabled_not_bool.json"),
        include_str!("../../../tests/contracts/v3/mux_servers_update_rename.json"),
        include_str!("../../../tests/contracts/v3/mux_servers_import_no_source.json"),
    ];
    for fixture in fixtures {
        let fixture: Value = serde_json::from_str(fixture)?;
        let request = recorded_request(&fixture, Some(Caller::BreakGlass))?;
        let response = router.clone().call(request).await?;
        let expected = &fixture["response"];
        assert_eq!(
            u64::from(response.status().as_u16()),
            expected["status"].as_u64().unwrap(),
            "{}",
            fixture["name"],
        );
        let body: Value = serde_json::from_slice(&to_bytes(response.into_body(), 16_384).await?)?;
        assert_eq!(body, expected["body"], "{}", fixture["name"]);
    }
    Ok(())
}

fn recorded_request(fixture: &Value, caller: Option<Caller>) -> Result<Request<Body>> {
    let recorded = &fixture["request"];
    let mut target = recorded["path"]
        .as_str()
        .context("fixture path")?
        .to_owned();
    if let Some(query) = recorded["query"]
        .as_object()
        .filter(|query| !query.is_empty())
    {
        let mut form = form_urlencoded::Serializer::new(String::new());
        for (key, value) in query {
            form.append_pair(key, value.as_str().context("fixture query value")?);
        }
        target.push('?');
        target.push_str(&form.finish());
    }
    let mut request = Request::builder()
        .method(recorded["method"].as_str().context("fixture method")?)
        .uri(target)
        .header("content-type", "application/json")
        .body(Body::from(serde_json::to_vec(&recorded["body"])?))?;
    if let Some(caller) = caller {
        request.extensions_mut().insert(Admission::Admitted(caller));
    }
    Ok(request)
}

fn project_caller(project: Uuid, kind: &str) -> Caller {
    Caller::Agent(AgentClaims {
        kind: kind.into(),
        session_id: Uuid::from_u128(421).to_string(),
        project_id: project.to_string(),
        machine_id: Uuid::from_u128(422).to_string(),
        agent_run_id: None,
        managed_execution_id: None,
        iat: 0,
        exp: i64::MAX,
    })
}

#[tokio::test]
async fn management_authority_precedes_invalid_write_body() -> Result<()> {
    let (state, _) = selected_management()?;
    let router = admitted_management_router(&state);
    let invalid = serde_json::from_str(include_str!(
        "../../../tests/contracts/v3/mux_servers_add_missing_name.json"
    ))?;
    for (caller, expected) in [
        (None, StatusCode::UNAUTHORIZED),
        (Some(project_caller(PROJECT, "run")), StatusCode::FORBIDDEN),
        (
            Some(project_caller(PROJECT, "session")),
            StatusCode::FORBIDDEN,
        ),
    ] {
        let request = recorded_request(&invalid, caller)?;
        let response = router.clone().call(request).await?;
        assert_eq!(response.status(), expected);
    }
    Ok(())
}

type LifecyclePort = Arc<
    dyn Fn(Uuid, Uuid, LifecycleEffect) -> Pin<Box<dyn Future<Output = ServerHealth> + Send>>
        + Send
        + Sync,
>;
type Event = (Uuid, Uuid, LifecycleEffect);

#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl Write for Logs {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[derive(Default)]
struct RegistryFrames(Mutex<Vec<Value>>);

impl FramePublisher for RegistryFrames {
    fn publish_frames(&self, filter: &Value, frames: Vec<String>) -> Result<(), PublishRefused> {
        assert_eq!(frames, [filter.to_string()]);
        self.0.lock().unwrap().push(filter.clone());
        Ok(())
    }
}

struct World {
    state: FrontDoorState,
    router: Router,
    pool: Arc<Pool>,
    lease_owner: tokio_postgres::Client,
    events: Arc<Mutex<Vec<Event>>>,
    frames: Arc<RegistryFrames>,
    lifecycle: LifecyclePort,
    _database: RunDatabase,
    home: tempfile::TempDir,
}

impl World {
    async fn open() -> Result<Self> {
        let database = tokio::task::spawn_blocking(crate::fixture_database::ready_database)
            .await?
            .context("registry RED requires an isolated hub")?;
        let pool = Arc::new(Pool::build(
            database.url(),
            PoolSettings {
                max_size: 4,
                application_name: "gobby-gdaemon-registry-management-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?);
        let lease_owner = crate::ag4_checkouts_fence::arm(&database, &pool).await?;
        let global: Uuid = GLOBAL_PROJECT_ID.parse()?;
        let connection = pool.get().await?;
        connection
            .execute(
                "INSERT INTO projects (id, name) VALUES
                 ($1, 'registry-global'), ($2, 'registry-local'), ($3, 'registry-foreign'),
                 ($4, 'mux_servers_import_project-source') ON CONFLICT (id) DO NOTHING",
                &[&global, &PROJECT, &FOREIGN, &SOURCE],
            )
            .await?;
        for (id, project, name, env) in [
            (
                SEED_ID,
                global,
                "mux-stdio",
                json!({"VISIBLE": "$secret:fixture_reference", "PRIVATE": SYNTHETIC_SECRET}),
            ),
            (Uuid::from_u128(426), SOURCE, "mux-stdio-source", json!({})),
            (Uuid::from_u128(427), FOREIGN, "foreign-registry", json!({})),
        ] {
            connection
                .execute(
                    "INSERT INTO mcp_servers
                     (id, project_id, name, transport, command, env, enabled)
                     VALUES ($1, $2, $3, 'stdio', 'inert-registry-fixture', $4, true)",
                    &[&id, &project, &name, &env],
                )
                .await?;
        }
        drop(connection);
        let (mut state, _) = selected_management()?;
        let events = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::clone(&events);
        let lifecycle: LifecyclePort = Arc::new(move |project, server, effect| {
            record.lock().unwrap().push((project, server, effect));
            Box::pin(async {
                ServerHealth {
                    connected: true,
                    ..Default::default()
                }
            })
        });
        let mut extensions = Extensions::new();
        extensions.insert(Arc::clone(&lifecycle));
        let home = tempfile::tempdir()?;
        let frames = Arc::new(RegistryFrames::default());
        let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
        state.context = Arc::new(FamilyContext::new(ContextParts {
            publisher: frames.clone(),
            backend: None,
            lease: None,
            budget: None,
            serve_pool: Some(Arc::clone(&pool)),
            config,
            home: home.path().to_owned(),
            degraded: Default::default(),
            config_publisher,
            startup: None,
            extensions,
        }));
        let router = admitted_management_router(&state);
        Ok(Self {
            state,
            router,
            pool,
            lease_owner,
            events,
            frames,
            lifecycle,
            _database: database,
            home,
        })
    }

    async fn send(&self, fixture: &Value, caller: Caller) -> Result<(StatusCode, Value)> {
        self.send_as(fixture, Some(caller)).await
    }

    async fn send_as(
        &self,
        fixture: &Value,
        caller: Option<Caller>,
    ) -> Result<(StatusCode, Value)> {
        let logs = Logs::default();
        let sink = logs.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(tracing::Level::TRACE)
            .with_writer(move || sink.clone())
            .finish();
        let response = self
            .router
            .clone()
            .call(recorded_request(fixture, caller)?)
            .with_subscriber(subscriber)
            .await?;
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 128 * 1024).await?;
        assert!(
            !String::from_utf8_lossy(&bytes).contains(SYNTHETIC_SECRET),
            "registry response disclosed a secret value"
        );
        assert!(
            !String::from_utf8_lossy(&logs.0.lock().unwrap()).contains(SYNTHETIC_SECRET),
            "registry log disclosed a secret value"
        );
        let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        Ok((status, body))
    }

    async fn global(&self, name: &str) -> Result<Option<ServerRow>> {
        resolve(&self.pool, GLOBAL_PROJECT_ID.parse()?, name).await
    }
}

fn read_fixture(fixture: &str) -> Result<Value> {
    Ok(serde_json::from_str(fixture)?)
}

fn add_fixture() -> Result<Value> {
    let mut fixture = read_fixture(ADD_HTTP)?;
    fixture["request"]["body"]["url"] = json!("https://registry-test.invalid/mcp");
    Ok(fixture)
}

#[tokio::test]
async fn selected_front_door_refuses_anonymous_write_without_reading_body() -> Result<()> {
    let world = World::open().await?;
    let table = RouteTable::new(
        FAMILIES,
        &BTreeMap::from([(MANAGEMENT.into(), RouteBackend::Native)]),
        &world.state,
    );
    let fixture = add_fixture()?;
    let mut request = recorded_request(&fixture, None)?;
    let body = serde_json::to_vec(&fixture["request"]["body"])?;
    let polled = Arc::new(AtomicBool::new(false));
    let witness = Arc::clone(&polled);
    *request.body_mut() = Body::from_stream(futures_util::stream::once(async move {
        witness.store(true, Ordering::Relaxed);
        Ok::<_, Infallible>(body)
    }));
    let response = table.dispatch(&world.state, request).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert!(!polled.load(Ordering::Relaxed));
    assert!(world.global("mux-http-added").await?.is_none());
    assert!(world.events.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn recorded_management_mutations_match_answers_and_persist_scoped_rows() -> Result<()> {
    let world = World::open().await?;
    let mut add = add_fixture()?;
    add["request"]["body"]["headers"] = json!({"Forwarded-Key": "$secret:fixture_reference"});
    let (status, actual) = world.send(&add, Caller::BreakGlass).await?;
    assert_eq!(status, StatusCode::OK);
    let created = world.global("mux-http-added").await?.context("added row")?;
    assert_eq!(created.transport, "http");
    let mut expected = add["response"]["body"].clone();
    expected["id"] = json!(created.id);
    assert_eq!(actual, expected);

    let mut update = read_fixture(UPDATE)?;
    update["request"]["body"]["command"] = json!("inert-replacement-fixture");
    let (status, actual) = world.send(&update, Caller::BreakGlass).await?;
    assert_eq!(status, StatusCode::OK);
    let mut expected = update["response"]["body"].clone();
    expected["id"] = json!(SEED_ID);
    assert_eq!(actual, expected);
    let updated = world.global("mux-stdio").await?.context("updated row")?;
    assert_eq!(updated.id, SEED_ID);
    assert_eq!(
        updated.description.as_deref(),
        Some("The scripted stdio fixture.")
    );

    let list = read_fixture(LIST)?;
    let (status, listed) = world.send(&list, Caller::BreakGlass).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed["success"], list["response"]["body"]["success"]);
    let servers = listed["servers"].as_array().context("server list")?;
    let projected = servers
        .iter()
        .find(|server| server["id"] == json!(SEED_ID))
        .context("projected seeded server")?;
    let mut expected = list["response"]["body"]["servers"]
        .as_array()
        .and_then(|servers| servers.iter().find(|server| server["name"] == "mux-stdio"))
        .context("recorded external server")?
        .clone();
    expected["id"] = json!(SEED_ID);
    expected["command"] = update["request"]["body"]["command"].clone();
    expected["description"] = update["request"]["body"]["description"].clone();
    expected["env"] = json!({"VISIBLE": "$secret:fixture_reference"});
    assert_eq!(projected, &expected);
    assert_eq!(listed["total"], json!(servers.len()));

    let mut no_match = read_fixture(IMPORT)?;
    no_match["request"]["body"]["servers"] = json!(["unknown-fixture"]);
    let (status, actual) = world.send(&no_match, Caller::BreakGlass).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(actual["success"], false);
    assert_eq!(actual["requested"], json!(["unknown-fixture"]));
    assert!(world.global("mux-stdio-source").await?.is_none());

    for raw in [PATCH, IMPORT, REMOVE] {
        let fixture = read_fixture(raw)?;
        let (status, actual) = world.send(&fixture, Caller::BreakGlass).await?;
        assert_eq!(status, StatusCode::OK, "{}", fixture["name"]);
        assert_eq!(actual, fixture["response"]["body"], "{}", fixture["name"]);
        match fixture["request"]["method"].as_str() {
            Some("PATCH") => {
                assert!(
                    !world
                        .global("mux-stdio")
                        .await?
                        .context("disabled row")?
                        .enabled
                );
            }
            Some("POST") => {
                let imported = world
                    .global("mux-stdio-source")
                    .await?
                    .context("imported row")?;
                assert!(world.events.lock().unwrap().contains(&(
                    imported.project_id,
                    imported.id,
                    LifecycleEffect::Warm { describe: true },
                )));
            }
            Some("DELETE") => assert!(world.global("mux-stdio").await?.is_none()),
            _ => unreachable!("unexpected fixture mutation"),
        }
    }
    let events = world.events.lock().unwrap();
    let disconnects = events
        .iter()
        .filter(|(_, server, effect)| {
            *server == SEED_ID && *effect == LifecycleEffect::Disconnect(SEED_ID)
        })
        .count();
    assert_eq!(
        disconnects, 3,
        "change, disable, and remove invalidate the old connection"
    );
    let frames = world.frames.0.lock().unwrap();
    let observed = frames
        .iter()
        .map(|frame| {
            assert_eq!(frame["type"], "mcp_event");
            assert!(
                frame["timestamp"]
                    .as_str()
                    .is_some_and(|value| chrono::DateTime::parse_from_rfc3339(value).is_ok())
            );
            (frame["event"].as_str(), frame["server_name"].as_str())
        })
        .collect::<Vec<_>>();
    assert_eq!(
        observed,
        [
            (Some("server_added"), Some("mux-http-added")),
            (Some("server_updated"), Some("mux-stdio")),
            (Some("server_updated"), Some("mux-stdio")),
            (Some("server_imported"), Some("bulk")),
            (Some("server_removed"), Some("mux-stdio")),
        ]
    );
    Ok(())
}

#[tokio::test]
async fn revoked_and_superseded_authority_refuse_every_mutation() -> Result<()> {
    for superseded in [false, true] {
        let world = World::open().await?;
        if superseded {
            world
                .lease_owner
                .execute("UPDATE deployment_runtime SET fencing_epoch = 2", &[])
                .await?;
        } else {
            world.pool.revoke_fence();
        }
        for fixture in [
            add_fixture()?,
            read_fixture(UPDATE)?,
            read_fixture(PATCH)?,
            read_fixture(IMPORT)?,
            read_fixture(REMOVE)?,
        ] {
            let (status, body) = world.send(&fixture, Caller::BreakGlass).await?;
            assert!(
                status == StatusCode::SERVICE_UNAVAILABLE || body["success"] == false,
                "write was not explicitly refused for {}",
                fixture["name"]
            );
        }
        assert!(world.global("mux-http-added").await?.is_none());
        assert!(world.global("mux-stdio-source").await?.is_none());
        let unchanged = world.global("mux-stdio").await?.context("retained row")?;
        assert_eq!(unchanged.id, SEED_ID);
        assert!(unchanged.enabled);
        assert_eq!(unchanged.description, None);
        assert!(world.events.lock().unwrap().is_empty());
    }
    Ok(())
}

#[tokio::test]
async fn project_scope_and_write_authority_come_from_the_caller() -> Result<()> {
    let world = World::open().await?;
    let caller = project_caller(PROJECT, "session");
    let mut list = read_fixture(LIST)?;
    list["request"]["query"]["project_id"] = json!(FOREIGN);
    let (status, result) = world.send(&list, caller.clone()).await?;
    if status == StatusCode::OK {
        let listed = result["servers"]
            .as_array()
            .context("visible registry rows")?;
        assert!(
            listed
                .iter()
                .all(|server| server["name"] != "foreign-registry")
        );
    } else {
        assert_eq!(status, StatusCode::FORBIDDEN);
    }
    for fixture in [
        add_fixture()?,
        read_fixture(UPDATE)?,
        read_fixture(PATCH)?,
        read_fixture(IMPORT)?,
        read_fixture(REMOVE)?,
    ] {
        for (caller, expected) in [
            (None, StatusCode::UNAUTHORIZED),
            (Some(project_caller(PROJECT, "run")), StatusCode::FORBIDDEN),
            (Some(caller.clone()), StatusCode::FORBIDDEN),
        ] {
            let (status, _) = world.send_as(&fixture, caller).await?;
            assert_eq!(status, expected, "blocked {}", fixture["name"]);
        }
    }
    for mut fixture in [read_fixture(UPDATE)?, read_fixture(REMOVE)?] {
        fixture["request"]["path"] = json!("/api/mcp/servers/foreign-registry");
        fixture["request"]["query"]["project_id"] = json!(FOREIGN);
        fixture["request"]["body"]["project_id"] = json!(FOREIGN);
        let (status, _) = world.send(&fixture, caller.clone()).await?;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }
    assert!(world.global("mux-http-added").await?.is_none());
    assert!(world.global("mux-stdio-source").await?.is_none());
    let unchanged = world.global("mux-stdio").await?.context("retained row")?;
    assert!(unchanged.enabled);
    assert!(unchanged.description.is_none());
    let private = resolve(&world.pool, FOREIGN, "foreign-registry")
        .await?
        .context("foreign server retained")?;
    assert_eq!(private.description, None);
    assert!(world.events.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn overlapping_partial_updates_preserve_both_changes_on_the_same_row() -> Result<()> {
    let world = World::open().await?;
    let description = read_fixture(UPDATE)?;
    let mut command = read_fixture(UPDATE)?;
    command["request"]["body"] = json!({"command": "inert-replacement-fixture", "scope": "global"});
    let (description_reply, command_reply) = tokio::join!(
        world.send(&description, Caller::BreakGlass),
        world.send(&command, Caller::BreakGlass)
    );
    for reply in [description_reply?, command_reply?] {
        assert_eq!(reply.0, StatusCode::OK);
        assert_eq!(reply.1["id"], json!(SEED_ID));
    }
    let stored = world.global("mux-stdio").await?.context("updated row")?;
    assert_eq!(stored.id, SEED_ID);
    assert_eq!(
        stored.description.as_deref(),
        Some("The scripted stdio fixture.")
    );
    assert!(
        stored.command.as_deref() == Some("inert-replacement-fixture"),
        "replacement command was not persisted"
    );
    Ok(())
}

#[tokio::test]
async fn raw_secret_values_are_refused_without_mutating_a_row() -> Result<()> {
    let world = World::open().await?;
    let mut add = add_fixture()?;
    add["request"]["body"]["headers"] = json!({"Authorization": SYNTHETIC_SECRET});
    let mut update = read_fixture(UPDATE)?;
    update["request"]["body"]["env"] = json!({"PRIVATE": SYNTHETIC_SECRET});
    for fixture in [add, update] {
        let (status, body) = world.send(&fixture, Caller::BreakGlass).await?;
        assert!(
            status == StatusCode::BAD_REQUEST || body["success"] == false,
            "raw secret input did not receive a refusal"
        );
    }
    assert!(world.global("mux-http-added").await?.is_none());
    let retained = world.global("mux-stdio").await?.context("retained row")?;
    assert!(retained.description.is_none());
    assert!(world.events.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn reserved_names_and_daemon_credentials_are_refused_on_save() -> Result<()> {
    let world = World::open().await?;
    let hidden = format!("${{GOBBY_FIXTURE:-{SYNTHETIC_SECRET}}}");
    let before = world.global("mux-stdio").await?.context("seeded row")?;
    for (field, setting) in [
        (
            "GOBBY_FIXTURE",
            json!({"env": {"GOBBY_FIXTURE": "$secret:fixture"}}),
        ),
        (
            "gobby_fixture",
            json!({"env": {"gobby_fixture": "$secret:fixture"}}),
        ),
        ("args", json!({"args": ["${DATABASE_URL}"]})),
        ("args", json!({"args": ["--token", hidden]})),
    ] {
        let mut add = read_fixture(ADD_HTTP)?;
        add["request"]["body"] = json!({
            "name": "reserved-fixture", "transport": "stdio",
            "command": "inert-registry-fixture", "scope": "global",
        });
        let mut update = read_fixture(UPDATE)?;
        for fixture in [&mut add, &mut update] {
            for (key, value) in setting.as_object().context("settings")? {
                fixture["request"]["body"][key] = value.clone();
            }
            // `send` also proves that neither the answer nor the log holds the default's text.
            let (status, body) = world.send(fixture, Caller::BreakGlass).await?;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{field}");
            let error = body["detail"]["error"].as_str().context("error text")?;
            assert!(error.contains(field) && error.contains("GOBBY_"), "{error}");
        }
    }
    assert!(world.global("reserved-fixture").await?.is_none());
    let after = world.global("mux-stdio").await?.context("seeded row")?;
    assert_eq!((after.args, after.env), (before.args, before.env));
    assert!(world.events.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn a_server_saved_earlier_with_a_reserved_name_can_be_disabled_and_removed() -> Result<()> {
    let world = World::open().await?;
    world
        .pool
        .get()
        .await?
        .execute(
            "UPDATE mcp_servers SET env = $1 WHERE id = $2",
            &[&json!({"GOBBY_FIXTURE": "$secret:fixture"}), &SEED_ID],
        )
        .await?;
    let (status, _) = world
        .send(&read_fixture(UPDATE)?, Caller::BreakGlass)
        .await?;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "saving it again is refused"
    );

    let (status, body) = world
        .send(&read_fixture(PATCH)?, Caller::BreakGlass)
        .await?;
    assert_eq!((status, &body["enabled"]), (StatusCode::OK, &json!(false)));
    let kept = world.global("mux-stdio").await?.context("kept row")?;
    assert!(!kept.enabled);

    let (status, body) = world
        .send(&read_fixture(REMOVE)?, Caller::BreakGlass)
        .await?;
    assert_eq!((status, &body["success"]), (StatusCode::OK, &json!(true)));
    assert!(world.global("mux-stdio").await?.is_none());
    Ok(())
}

/// A stored column may hold its value as one JSON text, which the start parses.
#[tokio::test]
async fn settings_stored_as_json_text_are_checked_like_the_start_reads_them() -> Result<()> {
    let world = World::open().await?;
    // In the escaped texts, only the parsed value shows the name.
    for (field, env, args) in [
        (
            "GOBBY_FIXTURE",
            json!(r#"{"GOBBY_FIXTURE": "$secret:fixture"}"#),
            json!(null),
        ),
        (
            "MINE",
            json!(r#"{"MINE": "${DATABASE\u005fURL}"}"#),
            json!(null),
        ),
        ("args", json!(null), json!(r#"["${DATABASE_URL}"]"#)),
        ("args", json!(null), json!(r#"["${DATABASE\u005fURL}"]"#)),
    ] {
        world
            .pool
            .get()
            .await?
            .execute(
                "UPDATE mcp_servers SET env = $1, args = $2 WHERE id = $3 OR project_id = $4",
                &[&env, &args, &SEED_ID, &SOURCE],
            )
            .await?;
        let seeded = world.global("mux-stdio").await?.context("seeded row")?;
        assert_eq!((seeded.env, seeded.args), (Some(env), Some(args)));
        let (status, body) = world
            .send(&read_fixture(UPDATE)?, Caller::BreakGlass)
            .await?;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{field}");
        let error = body["detail"]["error"].as_str().context("error text")?;
        assert!(error.contains(field) && error.contains("GOBBY_"), "{error}");

        let (status, body) = world
            .send(&read_fixture(IMPORT)?, Caller::BreakGlass)
            .await?;
        assert_eq!((status, &body["success"]), (StatusCode::OK, &json!(false)));
        assert_eq!(
            body["failed"],
            json!([{
                "name": "mux-stdio-source",
                "error": "Invalid stored MCP server configuration",
            }])
        );
        assert!(world.global("mux-stdio-source").await?.is_none());
    }
    Ok(())
}

#[tokio::test]
async fn an_import_leaves_out_a_server_with_a_reserved_name() -> Result<()> {
    let world = World::open().await?;
    world
        .pool
        .get()
        .await?
        .execute(
            "UPDATE mcp_servers SET env = $1 WHERE project_id = $2",
            &[&json!({"GOBBY_FIXTURE": "$secret:fixture"}), &SOURCE],
        )
        .await?;
    let (status, body) = world
        .send(&read_fixture(IMPORT)?, Caller::BreakGlass)
        .await?;
    assert_eq!((status, &body["success"]), (StatusCode::OK, &json!(false)));
    assert_eq!(body["failed"][0]["name"], "mux-stdio-source");
    assert!(world.global("mux-stdio-source").await?.is_none());
    Ok(())
}

#[tokio::test]
async fn websocket_transport_is_refused_before_registration_or_warmup() -> Result<()> {
    let world = World::open().await?;
    let mut fixture = add_fixture()?;
    fixture["request"]["body"]["transport"] = json!("websocket");
    fixture["request"]["body"]["url"] = json!("wss://registry-test.invalid/mcp");
    let (status, body) = world.send(&fixture, Caller::BreakGlass).await?;
    assert!(status == StatusCode::BAD_REQUEST || body["success"] == false);
    assert!(world.global("mux-http-added").await?.is_none());
    assert!(world.events.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn registry_tool_adapters_replay_recorded_mcp_results() -> Result<()> {
    let world = World::open().await?;
    world
        .pool
        .get()
        .await?
        .execute(
            "UPDATE projects SET name = 'mux_mcp_import_mcp_server-source' WHERE id = $1",
            &[&SOURCE],
        )
        .await?;

    let mut services = Extensions::new();
    services.insert(Arc::clone(&world.lifecycle));
    services.insert(TemplatesHome(world.home.path().to_owned()));
    let registry = production_registry(&mut ServeDeps {
        pool: Arc::clone(&world.pool),
        services: &mut services,
        composer_release: None,
        #[cfg(unix)]
        worker_ops: gobby_daemon::lifecycle::worker_ops::WorkerOps::new(
            tokio::sync::watch::channel(None).1,
        ),
    })?;
    assert!(
        BackendTable::compiled_default(&registry)
            .entries()
            .all(|(_, backend)| backend == Backend::Proxy)
    );
    let managed_callers = [
        ToolCaller::Session {
            session_id: Uuid::from_u128(421).to_string(),
            user_id: None,
            project_id: PROJECT.to_string(),
        },
        ToolCaller::Agent {
            session_id: Uuid::from_u128(421).to_string(),
            user_id: None,
            project_id: PROJECT.to_string(),
            agent_run_id: Some(Uuid::from_u128(429).to_string()),
        },
    ];
    for raw in [
        include_str!("../../../tests/contracts/v3/mux_mcp_add_mcp_server.json"),
        include_str!("../../../tests/contracts/v3/mux_mcp_import_mcp_server.json"),
        include_str!("../../../tests/contracts/v3/mux_mcp_remove_mcp_server.json"),
    ] {
        let fixture = read_fixture(raw)?;
        let invocation = &fixture["invocation"];
        let tool = invocation["tool"].as_str().context("fixture tool")?;
        for caller in &managed_callers {
            let managed = ToolContext {
                caller: Some(caller.clone()),
                project_id: Some(PROJECT.to_string()),
                ..ToolContext::default()
            };
            let error = registry
                .call("gobby", tool, managed, invocation["arguments"].clone())
                .await
                .expect_err("managed callers cannot mutate the MCP registry");
            assert!(
                error
                    .to_string()
                    .contains("MCP server management requires operator authority"),
                "{tool} must use the same authority refusal as the HTTP route"
            );
        }
    }
    assert!(
        resolve(&world.pool, PROJECT, "mux-stdio-added")
            .await?
            .is_none()
    );
    assert!(
        resolve(&world.pool, PROJECT, "mux-stdio-source")
            .await?
            .is_none()
    );
    let retained = world.global("mux-stdio").await?.context("retained row")?;
    assert_eq!(retained.id, SEED_ID);
    assert!(world.events.lock().unwrap().is_empty());

    let operator = ToolContext {
        caller: Some(ToolCaller::ApiKey {
            user_id: Uuid::from_u128(428).to_string(),
        }),
        project_id: Some(GLOBAL_PROJECT_ID.into()),
        ..ToolContext::default()
    };
    let add = read_fixture(include_str!(
        "../../../tests/contracts/v3/mux_mcp_add_mcp_server.json"
    ))?;
    for key in ["env", "headers"] {
        let mut malformed = add["invocation"]["arguments"].clone();
        malformed[key] = json!(SYNTHETIC_SECRET);
        let result = registry
            .call("gobby", "add_mcp_server", operator.clone(), malformed)
            .await?;
        assert!(
            !result.to_string().contains(SYNTHETIC_SECRET),
            "malformed credential input was reflected"
        );
        assert_eq!(result["success"], false);
        assert!(world.global("mux-stdio-added").await?.is_none());
    }
    assert!(world.events.lock().unwrap().is_empty());

    for raw in [
        include_str!("../../../tests/contracts/v3/mux_mcp_add_mcp_server.json"),
        include_str!("../../../tests/contracts/v3/mux_mcp_list_mcp_servers.json"),
        include_str!("../../../tests/contracts/v3/mux_mcp_import_mcp_server.json"),
        include_str!("../../../tests/contracts/v3/mux_mcp_remove_mcp_server.json"),
    ] {
        let fixture = read_fixture(raw)?;
        let invocation = &fixture["invocation"];
        let server = invocation["server"].as_str().context("fixture server")?;
        let tool = invocation["tool"].as_str().context("fixture tool")?;
        let result = registry
            .call(
                server,
                tool,
                operator.clone(),
                invocation["arguments"].clone(),
            )
            .await?;
        assert!(
            !result.to_string().contains(SYNTHETIC_SECRET),
            "{tool} response disclosed a secret value"
        );
        let mut expected = fixture["response"]["result"]["structuredContent"].clone();
        match tool {
            "add_mcp_server" => {
                let stored = world
                    .global("mux-stdio-added")
                    .await?
                    .context("added row")?;
                expected["id"] = json!(stored.id);
            }
            "list_mcp_servers" => {
                let rows = result["servers"].as_array().context("listed rows")?;
                assert!(rows.iter().any(|row| row["name"] == "mux-stdio-added"));
                assert_eq!(result["success"], expected["success"]);
                assert_eq!(result["total"], json!(rows.len()));
                assert!(result["issues"].is_array());
                assert!(result["templates"].is_array());
                continue;
            }
            "import_mcp_server" => {
                assert!(world.global("mux-stdio-source").await?.is_some());
            }
            "remove_mcp_server" => {
                assert!(world.global("mux-stdio").await?.is_none());
                expected["id"] = json!(SEED_ID);
            }
            _ => unreachable!("unknown fixture tool"),
        }
        assert_eq!(result, expected, "{tool}");
    }
    Ok(())
}
