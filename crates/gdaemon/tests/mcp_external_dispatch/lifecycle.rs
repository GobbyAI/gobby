use axum::middleware::{Next, from_fn};
use gobby_core::admission::Confinement;
use gobby_core::family::{ConfigEpoch, ContextParts, Extensions, FamilyContext, config_channel};
use gobby_daemon::front_door::FrontDoorState;
use gobby_daemon::front_door::admission::scope_refusal;
use gobby_daemon::front_door::auth::AuthState;
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::routes::FAMILIES;
use tower_service::Service;

use super::*;

const COLLECTION: &str = "/api/mcp/servers";

#[path = "lifecycle/description.rs"]
mod description;

fn management_router(world: &World) -> Result<Router> {
    management_router_with(world, Extensions::new(), ConfigEpoch::unpublished())
}

fn management_router_with(
    world: &World,
    mut extensions: Extensions,
    epoch: ConfigEpoch,
) -> Result<Router> {
    let auth = Arc::new(AuthState::new(
        "unserved-lifecycle-fixture".into(),
        None,
        Default::default(),
    )?);
    let mut state = FrontDoorState::new("127.0.0.1:0".parse()?, BackendState::Down, auth);
    extensions.insert_shared(Arc::clone(&world.backend));
    let (config_publisher, config) = config_channel(epoch);
    state.context = Arc::new(FamilyContext::new(ContextParts {
        publisher: state.context.publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(Arc::clone(&world.db)),
        config,
        home: world.home.path().to_owned(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions,
    }));
    let family = FAMILIES
        .iter()
        .find(|family| family.name() == "mcp-registry")
        .context("native MCP registry family missing")?;
    Ok(family
        .router()
        .layer(from_fn(move |request: Request, next: Next| async move {
            // The fixture supplies verified admission. Apply the same family scope
            // check as the front door before entering the native handler.
            if let Some(refusal) = scope_refusal(
                family.browser_scope(),
                request.method(),
                request.uri().path(),
                request.extensions(),
            ) {
                return refusal.into_response();
            }
            next.run(request).await
        }))
        .with_state(state))
}

async fn send(
    router: &mut Router,
    caller: Caller,
    method: Method,
    path: &str,
    body: Value,
) -> Result<(StatusCode, Value)> {
    let request = Request::builder()
        .method(method)
        .uri(format!("{path}?project_id={PROJECT}"))
        .header("content-type", "application/json")
        .extension(Admission::Admitted(caller))
        .body(Body::from(serde_json::to_vec(&body)?))?;
    let response = router.call(request).await?;
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 128 * 1024).await?;
    Ok((status, serde_json::from_slice(&bytes)?))
}

#[tokio::test]
async fn admitted_add_warms_the_committed_server_and_reports_health() -> Result<()> {
    let world = World::new().await?;
    let mut router = management_router(&world)?;
    let peer = Arc::new(Peer::default());
    peer.list_released.notify_one();
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/rpc", listener.local_addr()?);
    let app = Router::new().fallback(handle).with_state(peer.clone());
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let (status, body) = send(
        &mut router,
        Caller::BreakGlass,
        Method::POST,
        COLLECTION,
        json!({"name": SERVER, "transport": "http", "url": url, "description": "Fixture"}),
    )
    .await?;
    let (list_status, listed) = send(
        &mut router,
        Caller::BreakGlass,
        Method::GET,
        COLLECTION,
        Value::Null,
    )
    .await?;
    let connected = world.backend.status().into_iter().any(|row| row.connected);
    world.backend.shutdown().await;
    server.abort();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["success"], true);
    assert_eq!(body["connected"], true, "add did not report warm health");
    assert_eq!(body["needs_configuration"], false);
    assert_eq!(list_status, StatusCode::OK);
    let servers = listed["servers"].as_array().context("MCP registry list")?;
    let entry = servers
        .iter()
        .find(|entry| entry["id"] == body["id"])
        .context("added server in MCP registry list")?;
    assert_eq!(entry["state"], "connected");
    assert_eq!(entry["connected"], true);
    assert_eq!(listed["connected"], 1);
    assert!(connected, "warm-up did not leave a usable connection");
    tokio::time::timeout(WAIT, peer.list_started.notified()).await?;
    Ok(())
}

#[tokio::test]
async fn direct_add_keeps_warmup_secret_names_in_list_health() -> Result<()> {
    let world = World::new().await?;
    let mut router = management_router_with(
        &world,
        Extensions::new(),
        ConfigEpoch {
            revision: 1,
            active_values: Arc::new(serde_json::Map::from_iter([
                ("mcp_client_proxy.connect_timeout".into(), json!(45.0)),
                ("mcp_client_proxy.tool_timeout".into(), json!(35.0)),
            ])),
        },
    )?;
    let (status, body) = send(
        &mut router,
        Caller::BreakGlass,
        Method::POST,
        COLLECTION,
        json!({
            "name": SERVER,
            "transport": "http",
            "url": "http://127.0.0.1:1/rpc",
            "headers": {"Fixture-Header": "$secret:mux_fixture_absent"}
        }),
    )
    .await?;
    let (list_status, listed) = send(
        &mut router,
        Caller::BreakGlass,
        Method::GET,
        COLLECTION,
        Value::Null,
    )
    .await?;
    world.backend.shutdown().await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["success"], true);
    assert_eq!(body["connected"], false);
    assert_eq!(body["needs_configuration"], true);
    assert_eq!(body["missing_secrets"], json!([]));
    assert_eq!(
        body["configure"],
        json!(["gobby secrets set mux_fixture_absent"])
    );
    assert_eq!(list_status, StatusCode::OK);
    let rows = listed["servers"].as_array().context("MCP registry rows")?;
    let row = rows
        .iter()
        .find(|row| row["id"] == body["id"])
        .context("added server")?;
    assert_eq!(row["state"], "needs_configuration");
    assert_eq!(row["missing_secrets"], json!(["mux_fixture_absent"]));
    assert_eq!(row["discovery_timeout"], json!(75.0));
    Ok(())
}

#[tokio::test]
async fn disabled_template_add_reports_only_required_missing_parameters() -> Result<()> {
    template_add_reports_only_required_missing_parameters(false).await
}

#[tokio::test]
async fn enabled_template_add_with_missing_required_parameters_does_not_warm() -> Result<()> {
    template_add_reports_only_required_missing_parameters(true).await
}

async fn template_add_reports_only_required_missing_parameters(enabled: bool) -> Result<()> {
    use gobby_daemon::mcp::registry::lifecycle::{LifecycleEffect, ServerHealth};

    type LifecyclePort =
        Arc<dyn Fn(Uuid, Uuid, LifecycleEffect) -> BoxFut<'static, ServerHealth> + Send + Sync>;

    let world = World::new().await?;
    let warmed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let observed = Arc::clone(&warmed);
    let lifecycle: LifecyclePort = Arc::new(move |_, _, effect| {
        if matches!(effect, LifecycleEffect::Warm { .. }) {
            observed.store(true, Ordering::Relaxed);
        }
        Box::pin(async { ServerHealth::default() })
    });
    let mut extensions = Extensions::new();
    extensions.insert(lifecycle);
    let mut router = management_router_with(&world, extensions, ConfigEpoch::unpublished())?;
    let template = json!({
        "name": "registry-secret-fixture",
        "transport": "stdio",
        "command": "fixture-command",
        "params": [
            {"name": "required_token", "secret": true, "required": true, "env": "FIXTURE_REQUIRED"},
            {"name": "optional_token", "secret": true, "env": "FIXTURE_OPTIONAL"}
        ]
    });
    world
        .db
        .get()
        .await?
        .execute(
            "INSERT INTO mcp_server_templates
         (id, name, project_id, owner, enabled, definition, definition_hash)
         VALUES (gen_random_uuid(), 'registry-secret-fixture', $1, 'gobby', true, $2, 'fixture')",
            &[&PROJECT, &template],
        )
        .await?;
    let (status, body) = send(
        &mut router,
        Caller::BreakGlass,
        Method::POST,
        COLLECTION,
        json!({"name": SERVER, "template": "registry-secret-fixture", "enabled": enabled,
            "values": {"required_token": "$secret:mux_fixture_required", "optional_token": "$secret:mux_fixture_optional"}}),
    )
    .await?;
    let row = world
        .db
        .get()
        .await?
        .query_one(
            "SELECT enabled FROM mcp_servers WHERE project_id = $1 AND name = $2",
            &[&PROJECT, &SERVER],
        )
        .await?;
    world.backend.shutdown().await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["success"], true);
    assert_eq!(body["connected"], false);
    assert_eq!(body["needs_configuration"], true);
    assert_eq!(body["missing_secrets"], json!(["mux_fixture_required"]));
    assert_eq!(row.get::<_, bool>(0), enabled);
    assert!(!warmed.load(Ordering::Relaxed));
    assert_eq!(
        body["configure"],
        json!(["gobby secrets set mux_fixture_required"])
    );
    Ok(())
}

#[tokio::test]
async fn add_persists_the_server_when_the_fake_warmup_fails() -> Result<()> {
    let world = World::new().await?;
    let mut router = management_router(&world)?;
    let peer = Arc::new(Peer::default());
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/wire-auth", listener.local_addr()?);
    let app = Router::new().fallback(handle).with_state(peer.clone());
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let (status, body) = send(
        &mut router,
        Caller::BreakGlass,
        Method::POST,
        COLLECTION,
        json!({"name": SERVER, "transport": "http", "url": url, "connect_timeout": 1}),
    )
    .await?;
    let row = world
        .db
        .get()
        .await?
        .query_one(
            "SELECT enabled FROM mcp_servers WHERE project_id = $1 AND name = $2",
            &[&PROJECT, &SERVER],
        )
        .await?;
    world.backend.shutdown().await;
    server.abort();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["success"], true);
    assert_eq!(body["connected"], false);
    assert!(row.get::<_, bool>(0));
    assert!(
        peer.calls.load(Ordering::Relaxed) > 0,
        "add did not attempt warm-up"
    );
    Ok(())
}

#[tokio::test]
async fn enabling_a_disabled_server_warms_its_connection() -> Result<()> {
    let world = World::new().await?;
    let mut router = management_router(&world)?;
    let peer = Arc::new(Peer::default());
    peer.list_released.notify_one();
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/rpc", listener.local_addr()?);
    let app = Router::new().fallback(handle).with_state(peer.clone());
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let id = world.server(SERVER, "http", Some(&url)).await?;
    world
        .db
        .get()
        .await?
        .execute(
            "UPDATE mcp_servers SET enabled = false WHERE id = $1",
            &[&id],
        )
        .await?;
    let (status, body) = send(
        &mut router,
        Caller::BreakGlass,
        Method::PATCH,
        &format!("{COLLECTION}/{SERVER}"),
        json!({"enabled": true}),
    )
    .await?;
    let connected = world.backend.status().into_iter().any(|row| row.connected);
    world.backend.shutdown().await;
    server.abort();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["success"], true);
    assert!(connected, "enable did not warm the connection");
    tokio::time::timeout(WAIT, peer.list_started.notified()).await?;
    Ok(())
}

#[tokio::test]
async fn agent_and_confined_callers_cannot_trigger_registry_writes_or_connections() -> Result<()> {
    let world = World::new().await?;
    let mut router = management_router(&world)?;
    let peer = Arc::new(Peer::default());
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/rpc", listener.local_addr()?);
    let app = Router::new().fallback(handle).with_state(peer.clone());
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let id = world.server(SERVER, "http", Some(&url)).await?;
    world
        .db
        .get()
        .await?
        .execute(
            "UPDATE mcp_servers SET enabled = false WHERE id = $1",
            &[&id],
        )
        .await?;
    let callers = [
        Caller::Agent(AgentClaims {
            kind: "session".into(),
            session_id: SESSION.into(),
            project_id: PROJECT.to_string(),
            machine_id: Uuid::from_u128(903).to_string(),
            agent_run_id: None,
            managed_execution_id: None,
            iat: 0,
            exp: i64::MAX,
        }),
        Caller::BrowserConfined(Confinement {
            user_id: Uuid::from_u128(905).to_string(),
            project_id: PROJECT.to_string(),
            session_id: Some(SESSION.into()),
            run_id: None,
            expires_at: i64::MAX,
        }),
    ];
    let item = format!("{COLLECTION}/{SERVER}");
    for caller in callers {
        for (method, path, body) in [
            (
                Method::POST,
                COLLECTION,
                json!({"name": "unauthorized-fixture", "transport": "http", "url": url}),
            ),
            (Method::PATCH, &item, json!({"enabled": true})),
            (
                Method::PUT,
                &item,
                json!({"template_values": {"output_validation": "repair"}}),
            ),
            (Method::PUT, &item, json!({"spec_path": "unserved-fixture"})),
            (Method::DELETE, &item, json!({})),
        ] {
            let (status, _) = send(&mut router, caller.clone(), method, path, body).await?;
            assert_eq!(status, StatusCode::FORBIDDEN);
        }
    }
    let rows = world
        .db
        .get()
        .await?
        .query(
            "SELECT id, enabled, template_values FROM mcp_servers WHERE project_id = $1",
            &[&PROJECT],
        )
        .await?;
    world.backend.shutdown().await;
    server.abort();
    assert_eq!(peer.initialized.load(Ordering::Relaxed), 0);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].get::<_, Uuid>(0), id);
    assert!(!rows[0].get::<_, bool>(1));
    assert_eq!(rows[0].get::<_, Option<Value>>(2), None);
    Ok(())
}

#[tokio::test]
async fn disable_retires_a_running_call_and_refuses_subsequent_calls() -> Result<()> {
    retire_during_call(Method::PATCH, json!({"enabled": false})).await
}

#[tokio::test]
async fn remove_retires_a_running_call_and_refuses_subsequent_calls() -> Result<()> {
    retire_during_call(Method::DELETE, Value::Null).await
}

async fn retire_during_call(method: Method, body: Value) -> Result<()> {
    let world = World::new().await?;
    let mut router = management_router(&world)?;
    let peer = Arc::new(Peer::default());
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/rpc", listener.local_addr()?);
    let app = Router::new().fallback(handle).with_state(peer.clone());
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    world.server(SERVER, "http", Some(&url)).await?;
    let entry = world.entry(true);
    let budget = (WAIT * 2).as_secs_f64();
    let running = call(&entry, PROJECT, SERVER, "hang", json!({}), None, budget);
    let mutate = async {
        tokio::time::timeout(WAIT, peer.call_started.notified()).await?;
        let (status, reply) = send(
            &mut router,
            Caller::BreakGlass,
            method,
            &format!("{COLLECTION}/{SERVER}"),
            body,
        )
        .await?;
        let connected = world.backend.status().into_iter().any(|row| row.connected);
        let next = call(&entry, PROJECT, SERVER, "echo", json!({}), None, budget).await;
        Ok::<_, anyhow::Error>((status, reply, connected, next))
    };
    let (running, changed) = tokio::join!(tokio::time::timeout(WAIT, running), mutate);
    let (status, body, connected, next) = changed?;
    world.backend.shutdown().await;
    server.abort();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["success"], true);
    assert!(!connected, "registry mutation left the old connection open");
    let running = running.context("registry mutation did not retire the running call")?;
    assert!(!matches!(running.form, RestForm::ToolResult));
    assert!(!matches!(next.form, RestForm::ToolResult));
    assert_eq!(peer.calls.load(Ordering::Relaxed), 1);
    Ok(())
}

#[tokio::test]
async fn connection_change_retires_the_sent_call_and_reconnects_once() -> Result<()> {
    let world = World::new().await?;
    let mut router = management_router(&world)?;
    let peer = Arc::new(Peer::default());
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/rpc", listener.local_addr()?);
    let app = Router::new().fallback(handle).with_state(peer.clone());
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    world.server(SERVER, "http", Some(&url)).await?;
    let entry = world.entry(true);
    let budget = (WAIT * 2).as_secs_f64();
    let running = call(&entry, PROJECT, SERVER, "hang", json!({}), None, budget);
    let change_and_call = async {
        tokio::time::timeout(WAIT, peer.call_started.notified()).await?;
        let (status, reply) = send(
            &mut router,
            Caller::BreakGlass,
            Method::PUT,
            &format!("{COLLECTION}/{SERVER}"),
            json!({"url": format!("{url}-next")}),
        )
        .await?;
        let connected = world.backend.status().into_iter().any(|row| row.connected);
        let next = call(
            &entry,
            PROJECT,
            SERVER,
            "echo",
            json!({"text": "new connection"}),
            None,
            budget,
        )
        .await;
        Ok::<_, anyhow::Error>((status, reply, connected, next))
    };
    let (running, changed) = tokio::join!(tokio::time::timeout(WAIT, running), change_and_call);
    let (status, body, connected, next) = changed?;
    world.backend.shutdown().await;
    server.abort();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["success"], true);
    assert!(!connected, "registry change left the old connection open");
    let running = running.context("registry change did not retire the running call")?;
    assert!(!matches!(running.form, RestForm::ToolResult));
    echo(next, "new connection");
    assert_eq!(peer.initialized.load(Ordering::Relaxed), 2);
    assert_eq!(peer.calls.load(Ordering::Relaxed), 2);
    Ok(())
}

#[tokio::test]
async fn a_late_connection_cannot_submit_to_the_old_endpoint_after_switch() -> Result<()> {
    let world = World::new().await?;
    let mut router = management_router(&world)?;
    let old = Arc::new(Peer::default());
    let new = Arc::new(Peer::default());
    let old_listener = TcpListener::bind("127.0.0.1:0").await?;
    let new_listener = TcpListener::bind("127.0.0.1:0").await?;
    let old_url = format!("http://{}/delayed-connect", old_listener.local_addr()?);
    let new_url = format!("http://{}/rpc", new_listener.local_addr()?);
    let old_app = Router::new().fallback(handle).with_state(old.clone());
    let new_app = Router::new().fallback(handle).with_state(new.clone());
    let old_server = tokio::spawn(async move { axum::serve(old_listener, old_app).await });
    let new_server = tokio::spawn(async move { axum::serve(new_listener, new_app).await });
    let id = world.server(SERVER, "http", Some(&old_url)).await?;
    let entry = world.entry(true);
    let budget = (WAIT * 2).as_secs_f64();
    let old_call = call(
        &entry,
        PROJECT,
        SERVER,
        "echo",
        json!({"text": "old"}),
        None,
        budget,
    );
    let switch = async {
        tokio::time::timeout(WAIT, old.connect_started.notified()).await?;
        let item = format!("{COLLECTION}/{SERVER}");
        let change = send(
            &mut router,
            Caller::BreakGlass,
            Method::PUT,
            &item,
            json!({"url": new_url}),
        );
        let during_switch = async {
            tokio::time::timeout(WAIT, async {
                let db = world.db.get().await?;
                loop {
                    let row = db
                        .query_one("SELECT url FROM mcp_servers WHERE id = $1", &[&id])
                        .await?;
                    if row.get::<_, Option<String>>(0).as_deref() == Some(new_url.as_str()) {
                        return Ok::<_, anyhow::Error>(());
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .context("registry switch never committed")??;
            let next = call(
                &entry,
                PROJECT,
                SERVER,
                "echo",
                json!({"text": "new"}),
                None,
                budget,
            );
            tokio::pin!(next);
            let early = tokio::select! {
                biased;
                reply = &mut next => Some(reply),
                _ = std::future::ready(()) => None,
            };
            old.connect_released.notify_one();
            Ok::<_, anyhow::Error>(match early {
                Some(reply) => reply,
                None => next.await,
            })
        };
        let (changed, next) = tokio::join!(change, during_switch);
        Ok::<_, anyhow::Error>((changed?, next?))
    };
    let (old_reply, result) = tokio::join!(old_call, tokio::time::timeout(WAIT * 2, switch));
    let ((status, body), next) = result.context("registry switch did not finish")??;
    world.backend.shutdown().await;
    old_server.abort();
    new_server.abort();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["success"], true);
    assert_eq!(
        old.calls.load(Ordering::Relaxed),
        0,
        "late connection submitted to the retired endpoint"
    );
    assert_eq!(old_reply.result["error_code"], "SERVER_UNAVAILABLE");
    echo(next, "new");
    assert_eq!(new.calls.load(Ordering::Relaxed), 1);
    Ok(())
}
