//! `GET /api/mcp/status` and `POST /api/mcp/refresh` over the real external backend.

use std::collections::BTreeMap;
use std::sync::Mutex;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, StatusCode};
use gobby_core::admission::Confinement;
use gobby_core::family::{ConfigEpoch, ContextParts, Extensions, FamilyContext, config_channel};
use gobby_core::mcp::{ToolDefinition, ToolFamily, ToolServer};
use gobby_core::project::GLOBAL_PROJECT_ID;
use gobby_core::route_family::RouteFamily;
use gobby_daemon::front_door::FrontDoorState;
use gobby_daemon::front_door::auth::AuthState;
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::routes::FAMILIES;
use gobby_daemon::mcp::external::ToolVectors;
use gobby_daemon::mcp::routing::{Backend, ToolKey};
use gobby_daemon::mcp::runtime;
use gobby_daemon::mcp::surface::{GatewayMount, GatewaySurface, McpTransport};
use gobby_daemon::startup::StartForm;
use gobby_runtime::secrets::SecretStore;
use tower_service::Service as _;

use super::*;
const STATUS: &str = "/api/mcp/status";
const REFRESH: &str = "/api/mcp/refresh";
const PENDING: &str = include_str!("../../../../tests/contracts/v3/mux_status_pending.json");
const CONNECTED: &str =
    include_str!("../../../../tests/contracts/v3/mux_status_after_first_connect.json");
const REFRESHED: &str = include_str!("../../../../tests/contracts/v3/mux_refresh_stdio.json");
const INTERNAL: &str = "gobby-synthetic";
const TOOLS: &str = "/api/mcp/tools";
const SCHEMA: &str = "/api/mcp/tools/schema";
const INVENTORY_MACHINE: Uuid = Uuid::from_u128(903);

async fn inventory_state(world: &World) -> Result<FrontDoorState> {
    let session = Uuid::parse_str(SESSION)?;
    let user = Uuid::from_u128(904);
    let client = world.db.get().await?;
    client
        .execute(
            "INSERT INTO users (id, email, name, password_hash)
         VALUES ($1, 'inventory@example.test', 'Fixture', 'fixture')",
            &[&user],
        )
        .await?;
    client
        .execute(
            "INSERT INTO machines (id, owner_user_id) VALUES ($1, $2)",
            &[&INVENTORY_MACHINE, &user],
        )
        .await?;
    client.execute(
        "INSERT INTO sessions (id, machine_id, external_id, source, project_id, status, session_type)
         VALUES ($1, $2, $3, 'codex', $4, 'active', 'terminal')",
        &[&session, &INVENTORY_MACHINE, &SESSION, &PROJECT],
    ).await?;
    drop(client);
    let auth = Arc::new(AuthState::new(
        "unserved-inventory-fixture".into(),
        None,
        Default::default(),
    )?);
    let mut state = FrontDoorState::new("127.0.0.1:0".parse()?, BackendState::Down, auth);
    state.client = gobby_daemon::front_door::proxy::client_for(StartForm::NoWorker);
    let table = BackendTable::new(
        [(ToolKey::new(INTERNAL, "synthetic_tool"), Backend::Native)],
        Some(world.policy.clone()),
    )?;
    let registry = ToolRegistry::new(vec![Box::new(Internal)])?;
    let mut extensions = Extensions::new();
    extensions.insert(McpTransport::Native);
    extensions.insert_shared(world.backend.clone());
    extensions.insert(
        NativeTools::new(registry, table, Arc::new(Unused)).with_external(world.backend.clone()),
    );
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let context = |extensions| {
        FamilyContext::new(ContextParts {
            publisher: state.context.publisher(),
            backend: None,
            lease: None,
            budget: None,
            serve_pool: Some(world.db.clone()),
            config: config.clone(),
            home: world.home.path().to_owned(),
            degraded: Default::default(),
            config_publisher: config_publisher.clone(),
            startup: None,
            extensions,
        })
    };
    let native = runtime::start(
        &context(extensions.clone()),
        "127.0.0.1",
        GatewayMount::Native,
        Arc::new(|| None),
    )
    .await;
    extensions.insert(native);
    state.context = Arc::new(context(extensions));
    Ok(state)
}

async fn inventory_request(
    state: &FrontDoorState,
    caller: Caller,
    path: &str,
    spoofed_project: Option<Uuid>,
    body: Option<Value>,
) -> Result<(StatusCode, Value)> {
    let mut builder = Request::builder().uri(path);
    if let Some(project) = spoofed_project {
        builder = builder.header("x-gobby-project-id", project.to_string());
    }
    let request = match body {
        Some(body) => builder
            .method(Method::POST)
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body)?))?,
        None => builder.method(Method::GET).body(Body::empty())?,
    };
    inventory_response(state, caller, request).await
}

async fn inventory_response(
    state: &FrontDoorState,
    caller: Caller,
    mut request: Request<Body>,
) -> Result<(StatusCode, Value)> {
    if !matches!(caller, Caller::BreakGlass) {
        request.extensions_mut().insert(VerifiedCredential::Bearer {
            authorization: HeaderValue::from_static("fixture-only"),
            bound: HeaderMap::new(),
        });
    }
    request.extensions_mut().insert(Admission::Admitted(caller));
    let response = match GatewaySurface
        .serve_claim(state, "127.0.0.1:4000".parse()?, request)
        .await
    {
        Err(response) => response,
        Ok(_) => anyhow::bail!("inventory request fell through the native gateway"),
    };
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1 << 20).await?;
    Ok((status, serde_json::from_slice(&bytes)?))
}

#[tokio::test]
async fn native_rest_inventory_is_passive_and_filters_before_cold_discovery() -> Result<()> {
    let world = World::new().await?;
    let local = Uuid::from_u128(920);
    let foreign = Uuid::from_u128(921);
    world.place(local, PROJECT, "local-inventory").await?;
    world.place(foreign, FOREIGN, "foreign-inventory").await?;
    world.offer(&[tool("cached_tool", "Discovered")])?;
    let state = inventory_state(&world).await?;

    let (status, body) = inventory_request(&state, agent(PROJECT), TOOLS, None, None).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["success"], true);
    assert_eq!(body["tools"][INTERNAL][0]["name"], "synthetic_tool");
    assert_eq!(body["tools"]["local-inventory"], json!([]));
    assert!(body["tools"].get("foreign-inventory").is_none());
    assert!(!world.launched());

    let marked = |method, path| {
        Request::builder()
            .method(method)
            .uri(path)
            .header("x-gobby-project-id", PROJECT.to_string())
            .header("x-gobby-mcp-wrapper-protocol-version", "1")
    };
    let (status, body) = inventory_response(
        &state,
        Caller::BreakGlass,
        marked(Method::GET, TOOLS).body(Body::empty())?,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["tools"]["local-inventory"], json!([]));
    let per_server = marked(Method::GET, "/api/mcp/local-inventory/tools").body(Body::empty())?;
    let schema = marked(Method::POST, SCHEMA).body(Body::from(
        json!({"server_name": "local-inventory", "tool_name": "cached_tool"}).to_string(),
    ))?;
    for request in [per_server, schema] {
        let (status, body) = inventory_response(&state, Caller::BreakGlass, request).await?;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["detail"]["error_code"], "SESSION_REQUIRED");
        assert_eq!(body["detail"]["terminal_context_seen"], false);
    }
    assert!(!world.launched());

    let (status, body) = inventory_request(
        &state,
        agent(PROJECT),
        "/api/mcp/tools?server_filter=foreign-inventory",
        Some(FOREIGN),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({"success": true, "tools": {}}));
    assert!(!world.launched());
    assert!(world.tool_ids(foreign).await?.is_empty());

    let (status, body) = inventory_request(
        &state,
        agent(PROJECT),
        "/api/mcp/tools?server_filter=local-inventory",
        Some(FOREIGN),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json!({"success": true, "tools": {"local-inventory": [
            {"name": "cached_tool", "brief": "Discovered"}
        ]}})
    );
    assert!(world.launched());
    assert_eq!(world.tool_ids(local).await?.len(), 1);
    assert!(world.tool_ids(foreign).await?.is_empty());
    let (status, body) =
        inventory_request(&state, Caller::BreakGlass, TOOLS, Some(PROJECT), None).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["tools"]["local-inventory"],
        json!([{
            "name": "cached_tool", "brief": "Discovered"
        }])
    );
    assert!(body["tools"].get("foreign-inventory").is_none());
    let (status, body) = inventory_request(
        &state,
        agent(PROJECT),
        "/api/mcp/tools?include_metrics=true",
        None,
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["tools"]["local-inventory"],
        json!([{
            "name": "cached_tool", "brief": "Discovered", "call_count": 0,
            "success_rate": null, "avg_latency_ms": null
        }])
    );
    world.backend.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn native_rest_server_list_refreshes_and_schema_uses_the_cache() -> Result<()> {
    let world = World::new().await?;
    let id = Uuid::from_u128(922);
    world.place(id, PROJECT, "inventory-cache").await?;
    world.offer(&[tool("first_tool", "First inventory")])?;
    let state = inventory_state(&world).await?;
    let (status, body) = inventory_request(
        &state,
        agent(PROJECT),
        SCHEMA,
        None,
        Some(json!({"server_name": "inventory-cache", "tool_name": "first_tool"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json!({"success": true, "server": "inventory-cache", "name": "first_tool",
        "description": "First inventory", "inputSchema": {"type": "object"}})
    );
    assert_eq!(world.tool_ids(id).await?.len(), 1);

    world.offer(&[tool("second_tool", "Refreshed inventory")])?;
    let (status, body) = inventory_request(
        &state,
        agent(PROJECT),
        "/api/mcp/inventory-cache/tools",
        None,
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json!({"success": true, "tool_count": 1, "tools": [
            tool("second_tool", "Refreshed inventory")
        ]})
    );
    let cached = world.tool_ids(id).await?;
    assert_eq!(
        cached.keys().map(String::as_str).collect::<Vec<_>>(),
        ["second_tool"]
    );

    world.offer(&[tool("third_tool", "Must stay undiscovered")])?;
    let (status, body) = inventory_request(
        &state,
        agent(PROJECT),
        SCHEMA,
        None,
        Some(json!({"server_id": id, "tool_name": "second_tool"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json!({"success": true, "server": "inventory-cache", "name": "second_tool",
        "description": "Refreshed inventory", "inputSchema": {"type": "object"}})
    );

    let (status, body) = inventory_request(
        &state,
        agent(PROJECT),
        SCHEMA,
        None,
        Some(json!({"server_id": id, "tool_name": "third_tool"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json!({"success": false, "error":
        "Failed to get schema for third_tool on inventory-cache: Tool third_tool not found on server inventory-cache"})
    );
    assert_eq!(world.tool_ids(id).await?, cached);
    world.backend.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn native_rest_inventory_refuses_unknown_disabled_and_confined_cold_requests() -> Result<()> {
    let world = World::new().await?;
    let disabled = Uuid::from_u128(923);
    world.place(disabled, PROJECT, "disabled-inventory").await?;
    world
        .place(Uuid::from_u128(924), PROJECT, "cold-inventory")
        .await?;
    world
        .db
        .get()
        .await?
        .execute(
            "UPDATE mcp_servers SET enabled = false WHERE id = $1",
            &[&disabled],
        )
        .await?;
    let state = inventory_state(&world).await?;

    let (status, body) = inventory_request(
        &state,
        agent(PROJECT),
        "/api/mcp/unknown-inventory/tools",
        None,
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        body,
        json!({"detail": {"success": false,
        "error": "Unknown MCP server: 'unknown-inventory'"}})
    );

    let (status, body) = inventory_request(
        &state,
        agent(PROJECT),
        "/api/mcp/tools?server_filter=disabled-inventory",
        None,
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json!({"success": true, "tools": {"disabled-inventory": []}})
    );

    let (status, body) = inventory_request(
        &state,
        confined(PROJECT),
        "/api/mcp/tools?server_filter=cold-inventory",
        None,
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json!({"success": true, "tools": {"cold-inventory": []}})
    );
    let (status, _) = inventory_request(
        &state,
        confined(PROJECT),
        SCHEMA,
        None,
        Some(json!({"server_name": "cold-inventory", "tool_name": "any"})),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(!world.launched());
    world.backend.shutdown().await;
    Ok(())
}

/// Records each requested vector and refuses while `refuse` is set.
#[derive(Default)]
struct Vectors {
    written: Mutex<Vec<(Uuid, Uuid)>>,
    refuse: bool,
}

impl ToolVectors for Vectors {
    fn write(&self, project: Uuid, tool: Uuid) -> BoxFut<'_, Result<()>> {
        Box::pin(async move {
            self.written.lock().unwrap().push((project, tool));
            anyhow::ensure!(!self.refuse, "synthetic refusal of the vector writer");
            Ok(())
        })
    }
}

impl Vectors {
    fn take(&self) -> Vec<(Uuid, Uuid)> {
        let mut written = std::mem::take(&mut *self.written.lock().unwrap());
        written.sort_unstable();
        written
    }
}

/// One compiled-in server with one tool.
struct Internal;

impl ToolFamily for Internal {
    fn server(&self) -> ToolServer {
        let tool = ToolDefinition::from_input_schema(
            "synthetic_tool",
            "Synthetic tool",
            json!({"type": "object"}),
            |_, _| async { Ok(Value::Null) },
        );
        ToolServer::new(INTERNAL, "Synthetic server", vec![tool])
    }
}

struct Door {
    state: FrontDoorState,
}

impl Door {
    fn new(
        world: &World,
        vectors: Arc<Vectors>,
        families: Vec<Box<dyn ToolFamily>>,
    ) -> Result<Self> {
        let auth = Arc::new(AuthState::new(
            "unserved-operations-fixture".into(),
            None,
            Default::default(),
        )?);
        let mut state = FrontDoorState::new("127.0.0.1:0".parse()?, BackendState::Down, auth);
        let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
        let registry = ToolRegistry::new(families)?;
        let table = BackendTable::compiled_default(&registry);
        let mut extensions = Extensions::new();
        extensions.insert_shared(world.backend.clone());
        extensions.insert(NativeTools::new(registry, table, Arc::new(Unused)));
        extensions.insert(vectors as Arc<dyn ToolVectors>);
        state.context = Arc::new(FamilyContext::new(ContextParts {
            publisher: state.context.publisher(),
            backend: None,
            lease: None,
            budget: None,
            serve_pool: Some(world.db.clone()),
            config,
            home: world.home.path().to_owned(),
            degraded: Default::default(),
            config_publisher,
            startup: None,
            extensions,
        }));
        Ok(Self { state })
    }

    /// Calls the family's route as an already admitted caller. An empty body reads as null.
    async fn send(
        &self,
        caller: Option<Caller>,
        method: Method,
        path: &str,
        project_header: Option<Uuid>,
        body: Value,
    ) -> Result<(StatusCode, Value)> {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header("content-type", "application/json");
        if let Some(project) = project_header {
            request = request.header("x-gobby-project-id", project.to_string());
        }
        let mut request = request.body(Body::from(serde_json::to_vec(&body)?))?;
        if let Some(caller) = caller {
            request.extensions_mut().insert(Admission::Admitted(caller));
        }
        let mut router = FAMILIES
            .iter()
            .find(|family| family.name() == "mcp-operations")
            .map_or_else(Router::new, |family| {
                family.router().with_state(self.state.clone())
            });
        let response = router.call(request).await?;
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 1 << 20).await?;
        let body = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes)?
        };
        Ok((status, body))
    }

    async fn status(&self) -> Result<Value> {
        let (status, body) = self
            .send(
                Some(Caller::BreakGlass),
                Method::GET,
                STATUS,
                None,
                Value::Null,
            )
            .await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        Ok(body)
    }

    async fn refresh(&self, body: Value) -> Result<Value> {
        let (status, body) = self
            .send(Some(Caller::BreakGlass), Method::POST, REFRESH, None, body)
            .await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        Ok(body)
    }
}

fn global() -> Uuid {
    Uuid::parse_str(GLOBAL_PROJECT_ID).expect("global project id")
}

fn confined(project: Uuid) -> Caller {
    Caller::BrowserConfined(Confinement {
        user_id: Uuid::from_u128(904).to_string(),
        project_id: project.to_string(),
        session_id: None,
        run_id: None,
        expires_at: i64::MAX,
    })
}

fn agent(project: Uuid) -> Caller {
    Caller::Agent(AgentClaims {
        kind: "session".into(),
        session_id: SESSION.into(),
        project_id: project.to_string(),
        machine_id: INVENTORY_MACHINE.to_string(),
        agent_run_id: None,
        managed_execution_id: None,
        iat: 0,
        exp: i64::MAX,
    })
}

fn response_body(recording: &str) -> Result<Value> {
    let mut fixture: Value = serde_json::from_str(recording)?;
    Ok(fixture["response"]["body"].take())
}

/// A recorded status without the internal servers of the daemon that was recorded.
fn external_status(recording: &str) -> Result<Value> {
    let mut body = response_body(recording)?;
    let servers = body["server_health"]
        .as_object_mut()
        .context("recorded servers")?;
    let all = servers.len();
    servers.retain(|name, _| name.starts_with("mux-"));
    let internal = u64::try_from(all - servers.len())?;
    for total in ["total_servers", "connected_servers"] {
        body[total] = json!(body[total].as_u64().context("recorded total")? - internal);
    }
    // Both implementations count only the tools of internal servers here.
    body["cached_tools"] = json!(0);
    Ok(body)
}

fn tool(name: &str, description: &str) -> Value {
    json!({"name": name, "description": description, "inputSchema": {"type": "object"}})
}

impl World {
    /// A stdio fixture server under a chosen ID and project.
    async fn place(&self, id: Uuid, project: Uuid, name: &str) -> Result<()> {
        let env = json!({"GDAEMON_MCP_FIXTURE_DIR": self.home.path()});
        self.db
            .get()
            .await?
            .execute(
                "INSERT INTO mcp_servers (id, project_id, name, transport, command, env, enabled)
                 VALUES ($1, $2, $3, 'stdio', $4, $5, true)",
                &[&id, &project, &name, &FIXTURE, &env],
            )
            .await?;
        Ok(())
    }

    /// The tool list the fixture answers from now on.
    fn offer(&self, tools: &[Value]) -> Result<()> {
        std::fs::write(
            self.home.path().join("tools.json"),
            serde_json::to_vec(tools)?,
        )?;
        Ok(())
    }

    async fn tool_ids(&self, server: Uuid) -> Result<BTreeMap<String, Uuid>> {
        let rows = self
            .db
            .get()
            .await?
            .query(
                "SELECT name, id FROM tools WHERE mcp_server_id = $1",
                &[&server],
            )
            .await?;
        Ok(rows.iter().map(|row| (row.get(0), row.get(1))).collect())
    }

    /// The journalled tool changes as (tool ID, tombstone), sorted, and the journal emptied.
    async fn take_changes(&self) -> Result<Vec<(String, bool)>> {
        let rows = self
            .db
            .get()
            .await?
            .query(
                "DELETE FROM embedding_projection_changes WHERE source_kind = 'tool'
                 RETURNING source_id, is_tombstone",
                &[],
            )
            .await?;
        let mut changes: Vec<_> = rows.iter().map(|row| (row.get(0), row.get(1))).collect();
        changes.sort_unstable();
        Ok(changes)
    }

    fn launched(&self) -> bool {
        self.home.path().join("launches").exists()
    }
}

#[tokio::test]
async fn status_matches_the_recordings_before_and_after_a_connect() -> Result<()> {
    let world = World::new().await?;
    let door = Door::new(&world, Arc::default(), Vec::new())?;
    let pending = external_status(PENDING)?;
    for name in pending["server_health"]
        .as_object()
        .context("servers")?
        .keys()
    {
        // The transport does not reach the status, so every fixture server runs over stdio.
        world.place(Uuid::new_v4(), global(), name).await?;
    }
    assert_eq!(door.status().await?, pending);
    assert!(!world.launched(), "reading the status connects nothing");

    for name in ["mux-http", "mux-stdio"] {
        // Each connect launches a process, which is slow on a busy host.
        world
            .backend
            .refresh(global(), name, Duration::from_secs(30))
            .await?;
    }
    assert_eq!(door.status().await?, external_status(CONNECTED)?);

    let internal = Door::new(&world, Arc::default(), vec![Box::new(Internal)])?;
    let body = internal.status().await?;
    assert_eq!(body["cached_tools"], 1);
    assert_eq!(
        body["server_health"][INTERNAL],
        json!({"state": "connected", "health": "healthy", "failures": 0})
    );
    world.backend.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn refresh_matches_the_recording_and_a_repeat_changes_nothing() -> Result<()> {
    let world = World::new().await?;
    let vectors = Arc::new(Vectors::default());
    let door = Door::new(&world, vectors.clone(), vec![Box::new(Internal)])?;
    let recorded = response_body(REFRESHED)?;
    let key = recorded["stats"]["by_server"]
        .as_object()
        .and_then(|servers| servers.keys().next())
        .context("recorded server")?
        .clone();
    let server = Uuid::parse_str(&key)?;
    world.place(server, global(), "mux-stdio").await?;
    world.offer(&["one", "two", "three", "four"].map(|name| tool(name, "Synthetic")))?;

    // The recorded daemon had no embedding service; the stored vectors are counted here.
    let mut expected = recorded.clone();
    expected["stats"]["embeddings_generated"] = json!(4);
    expected["stats"]["by_server"][&key]["embeddings"] = json!(4);
    assert_eq!(
        door.refresh(json!({"server": "mux-stdio"})).await?,
        expected
    );
    let ids = world.tool_ids(server).await?;
    assert_eq!(ids.len(), 4);
    let mut stored: Vec<_> = ids.values().map(|id| (global(), *id)).collect();
    stored.sort_unstable();
    assert_eq!(vectors.take(), stored);
    assert_eq!(world.take_changes().await?.len(), 4);

    let repeat = door.refresh(json!({"server_id": key})).await?;
    assert_eq!(
        repeat["stats"]["by_server"][&key],
        json!({"new": 0, "changed": 0, "unchanged": 4, "removed": 0, "embeddings": 0,
            "name": "mux-stdio", "scope": "global"})
    );
    assert_eq!(
        world.tool_ids(server).await?,
        ids,
        "unchanged tools keep their IDs"
    );
    assert!(world.take_changes().await?.is_empty());
    assert!(vectors.take().is_empty());

    // Without a filter the compiled-in server is reported too, and nothing is embedded for it.
    let forced = door.refresh(json!({"force": true})).await?;
    assert_eq!(forced["force"], true);
    assert_eq!(forced["stats"]["servers_processed"], 2);
    assert_eq!(forced["stats"]["by_server"][&key]["new"], 4);
    assert_eq!(
        forced["stats"]["by_server"][INTERNAL],
        json!({"new": 1, "changed": 0, "unchanged": 0, "removed": 0, "embeddings": 0,
            "name": INTERNAL, "scope": "project"})
    );
    assert_eq!(
        vectors.take(),
        stored,
        "force writes every external vector again"
    );
    assert_eq!(world.tool_ids(server).await?, ids);
    let all = door.refresh(json!({})).await?;
    assert_eq!(all["stats"]["by_server"][INTERNAL]["unchanged"], 1);
    world.backend.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn refresh_reports_and_journals_only_real_changes() -> Result<()> {
    let world = World::new().await?;
    let vectors = Arc::new(Vectors::default());
    let door = Door::new(&world, vectors.clone(), Vec::new())?;
    let server = Uuid::new_v4();
    let key = server.to_string();
    world.place(server, global(), SERVER).await?;
    world.offer(&["kept", "edited", "dropped"].map(|name| tool(name, "Before")))?;
    door.refresh(json!({"server": SERVER})).await?;
    let before = world.tool_ids(server).await?;
    assert_eq!(before.len(), 3);
    world.take_changes().await?;
    vectors.take();

    world.offer(&[
        tool("kept", "Before"),
        tool("edited", "After"),
        tool("added", "After"),
    ])?;
    let body = door.refresh(json!({"server": SERVER})).await?;
    assert_eq!(
        body["stats"]["by_server"][&key],
        json!({"new": 1, "changed": 1, "unchanged": 1, "removed": 1, "embeddings": 2,
            "name": SERVER, "scope": "global"})
    );
    let after = world.tool_ids(server).await?;
    assert_eq!(after.len(), 3);
    assert_eq!(after["kept"], before["kept"]);
    assert_eq!(after["edited"], before["edited"]);
    let mut changes = vec![
        (after["edited"].to_string(), false),
        (after["added"].to_string(), false),
        (before["dropped"].to_string(), true),
    ];
    changes.sort_unstable();
    assert_eq!(world.take_changes().await?, changes);
    let mut written = vec![(global(), after["edited"]), (global(), after["added"])];
    written.sort_unstable();
    assert_eq!(vectors.take(), written);
    let description: String = world
        .db
        .get()
        .await?
        .query_one(
            "SELECT description FROM tools WHERE id = $1",
            &[&after["edited"]],
        )
        .await?
        .get(0);
    assert_eq!(description, "After");
    world.backend.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn a_caller_reaches_only_its_own_projects_servers() -> Result<()> {
    let world = World::new().await?;
    let door = Door::new(&world, Arc::default(), Vec::new())?;
    for (project, name) in [
        (PROJECT, "own-server"),
        (FOREIGN, "foreign-server"),
        (global(), "global-server"),
    ] {
        world.place(Uuid::new_v4(), project, name).await?;
    }
    let names = |body: &Value| -> Vec<String> {
        body["server_health"]
            .as_object()
            .map(|servers| servers.keys().cloned().collect())
            .unwrap_or_default()
    };

    for caller in [confined(PROJECT), agent(PROJECT)] {
        for header in [None, Some(PROJECT)] {
            let (status, body) = door
                .send(
                    Some(caller.clone()),
                    Method::GET,
                    STATUS,
                    header,
                    Value::Null,
                )
                .await?;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(names(&body), ["global-server", "own-server"]);
        }
        let query = format!("{STATUS}?project_id={FOREIGN}");
        for (path, header) in [(STATUS, Some(FOREIGN)), (query.as_str(), None)] {
            let (status, body) = door
                .send(Some(caller.clone()), Method::GET, path, header, Value::Null)
                .await?;
            assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        }
    }
    let target = json!({"server": "foreign-server"});
    let (status, body) = door
        .send(
            Some(confined(PROJECT)),
            Method::POST,
            REFRESH,
            None,
            target.clone(),
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body,
        json!({"success": false, "error_code": "unknown_server", "error": format!(
            "Unknown MCP server: 'foreign-server' (searched project {PROJECT} and global scope)"
        )})
    );
    let named = json!({"server": "foreign-server", "project_id": FOREIGN});
    for (header, body) in [(None, named.clone()), (Some(FOREIGN), target.clone())] {
        let (status, body) = door
            .send(Some(confined(PROJECT)), Method::POST, REFRESH, header, body)
            .await?;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    }
    for method in [Method::GET, Method::POST] {
        let path = if method == Method::GET {
            STATUS
        } else {
            REFRESH
        };
        let (status, body) = door.send(None, method, path, None, json!({})).await?;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    }

    // An operator starts from the global scope and may name one existing project.
    assert_eq!(names(&door.status().await?), ["global-server"]);
    assert_eq!(door.refresh(target).await?["error_code"], "unknown_server");
    for project in ["not-a-project".to_owned(), Uuid::from_u128(905).to_string()] {
        let request = json!({"server": "foreign-server", "project_id": project});
        let (status, body) = door
            .send(
                Some(Caller::BreakGlass),
                Method::POST,
                REFRESH,
                None,
                request,
            )
            .await?;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["detail"]["error_code"], "project_scope_unresolved");
    }
    assert!(!world.launched(), "no refused refresh starts a server");

    let (status, body) = door
        .send(
            Some(Caller::BreakGlass),
            Method::GET,
            STATUS,
            Some(FOREIGN),
            Value::Null,
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(names(&body), ["foreign-server", "global-server"]);
    assert_eq!(door.refresh(named).await?["stats"]["servers_processed"], 1);
    let (_, body) = door
        .send(
            Some(confined(PROJECT)),
            Method::POST,
            REFRESH,
            None,
            json!({"server": "own-server"}),
        )
        .await?;
    assert_eq!(body["stats"]["servers_processed"], 1, "{body}");
    world.backend.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn a_missing_secret_shows_as_needs_configuration_until_it_is_set() -> Result<()> {
    let world = World::new().await?;
    let door = Door::new(&world, Arc::default(), Vec::new())?;
    let server = Uuid::new_v4();
    let key = server.to_string();
    world.place(server, global(), SERVER).await?;
    let env = json!({"MUX_FIXTURE": "$secret:operations_fixture"});
    world
        .db
        .get()
        .await?
        .execute(
            "UPDATE mcp_servers SET env = env || $1 WHERE id = $2",
            &[&env, &server],
        )
        .await?;

    let refused = door.refresh(json!({"server": SERVER})).await?;
    assert_eq!(
        refused["stats"]["by_server"][&key],
        json!({"error": "External MCP server has a missing secret",
            "name": SERVER, "scope": "global"})
    );
    assert_eq!(refused["stats"]["servers_processed"], 0);
    let status = door.status().await?;
    assert_eq!(
        status["server_health"][SERVER],
        json!({"state": "needs_configuration", "health": "unknown", "failures": 0})
    );
    for body in [&refused, &status] {
        assert!(!body.to_string().contains("operations_fixture"));
    }
    assert!(!world.launched());

    SecretStore::new(world.db.clone(), world.home.path().to_path_buf())
        .set_in(
            "operations_fixture",
            "synthetic-operations-value",
            "mcp_server",
            None,
            Some(global()),
        )
        .await?;
    let refreshed = door.refresh(json!({"server": SERVER})).await?;
    assert_eq!(refreshed["stats"]["servers_processed"], 1, "{refreshed}");
    assert_eq!(
        door.status().await?["server_health"][SERVER],
        json!({"state": "connected", "health": "healthy", "failures": 0})
    );
    world.backend.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn a_refresh_that_cannot_finish_reports_what_was_stored() -> Result<()> {
    let world = World::new().await?;
    let vectors = Arc::new(Vectors {
        refuse: true,
        ..Vectors::default()
    });
    let door = Door::new(&world, vectors.clone(), Vec::new())?;
    let server = Uuid::new_v4();
    let key = server.to_string();
    world.place(server, global(), SERVER).await?;
    world.offer(&["one", "two"].map(|name| tool(name, "Synthetic")))?;
    let request = json!({"server": SERVER});

    let body = door.refresh(request.clone()).await?;
    assert_eq!(body["stats"]["by_server"][&key]["new"], 2);
    assert_eq!(body["stats"]["by_server"][&key]["embeddings"], 0);
    assert!(!body.to_string().contains("synthetic refusal"));
    assert_eq!(
        vectors.take().len(),
        2,
        "one refusal does not skip the next tool"
    );
    let stored = world.tool_ids(server).await?;
    assert_eq!(stored.len(), 2);

    world.offer(&[tool("three", "Synthetic")])?;
    world.db.revoke_fence();
    let body = door.refresh(request.clone()).await?;
    assert_eq!(
        body["stats"]["by_server"][&key],
        json!({"error": "External MCP dispatch authority is unavailable",
            "name": SERVER, "scope": "global"})
    );
    assert!(vectors.take().is_empty());
    assert_eq!(
        world.tool_ids(server).await?,
        stored,
        "a lost lease stores nothing"
    );

    world.hold_epoch(2).await?;
    world
        .db
        .get()
        .await?
        .execute(
            "UPDATE mcp_servers SET enabled = false WHERE id = $1",
            &[&server],
        )
        .await?;
    let body = door.refresh(request).await?;
    assert_eq!(body["success"], true);
    assert_eq!(
        body["stats"]["by_server"][&key],
        json!({"error": "server_disabled", "name": SERVER, "scope": "global"})
    );
    assert_eq!(world.tool_ids(server).await?, stored);
    world.backend.shutdown().await;
    Ok(())
}
