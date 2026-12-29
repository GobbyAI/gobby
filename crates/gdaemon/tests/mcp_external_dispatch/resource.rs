use gobby_core::family::Extensions;
use gobby_daemon::mcp::cancel::EntryCall;
use gobby_daemon::mcp::registry_hook::{ServeDeps, production_registry};
use gobby_daemon::mcp::routing::{Backend, ToolKey};

use super::*;

const TOOL: &str = "read_mcp_resource";
const URI: &str = "fixture://hello";

struct ResourceSessions(Arc<Pool>);

impl CallerSessions for ResourceSessions {
    fn resolve<'a>(
        &'a self,
        incoming: &'a Parts,
        session: &'a str,
        project: Option<&'a str>,
    ) -> BoxFut<'a, Option<CallContext>> {
        Box::pin(async move {
            let authority = EffectAuthority::from_verified(incoming, &self.0)
                .await
                .ok()?;
            Some(CallContext::new(session, project.map(str::to_owned)).with_authority(authority))
        })
    }
}

fn resource_entry(world: &World) -> Result<FixtureEntry> {
    let mut services = Extensions::new();
    services.insert_shared(Arc::clone(&world.backend));
    let registry = production_registry(&mut ServeDeps {
        pool: Arc::clone(&world.db),
        services: &mut services,
        composer_release: None,
        #[cfg(unix)]
        worker_ops: gobby_daemon::lifecycle::worker_ops::WorkerOps::new(
            tokio::sync::watch::channel(None).1,
        ),
    })?;
    assert_eq!(
        BackendTable::compiled_default(&registry).backend("gobby", TOOL),
        Backend::Proxy
    );
    let table = BackendTable::new(
        [(ToolKey::new("gobby", TOOL), Backend::Native)],
        Some(world.policy.clone()),
    )?;
    let tools = NativeTools::new(
        registry,
        table,
        Arc::new(ResourceSessions(world.db.clone())),
    )
    .with_external(world.backend.clone());
    Ok(FixtureEntry {
        entry: CallEntry::new(Arc::new(tools), world.cancel.clone(), Arc::new(Unused)),
        db: world.db.clone(),
    })
}

fn resource_call(server: &str, uri: &str) -> CanonicalCall {
    CanonicalCall {
        server: "gobby".into(),
        tool: TOOL.into(),
        arguments: json!({"server_name": server, "resource_uri": uri})
            .as_object()
            .unwrap()
            .clone(),
    }
}

async fn rest_resource(entry: &FixtureEntry, project: Uuid, server: &str, uri: &str) -> Value {
    let request = resource_call(server, uri);
    call(
        entry,
        project,
        &request.server,
        &request.tool,
        Value::Object(request.arguments),
        None,
        4.0,
    )
    .await
    .result
}

/// Python's `ReadResourceResult` for the fixture's contents, as its MCP server writes the model.
fn python_payload() -> Value {
    json!({
        "_meta": null,
        "ttlMs": 0,
        "cacheScope": "private",
        "resultType": "complete",
        "contents": [{"uri": URI, "mimeType": null, "_meta": null, "text": "hello"}],
    })
}

#[tokio::test]
async fn resource_read_fills_the_payload_over_the_old_handshake() -> Result<()> {
    let world = World::new().await?;
    let id = world.server(SERVER, "stdio", None).await?;
    let env = json!({"GDAEMON_MCP_FIXTURE_LEGACY": "1"});
    world
        .db
        .get()
        .await?
        .execute(
            "UPDATE mcp_servers SET env = env || $1 WHERE id = $2",
            &[&env, &id],
        )
        .await?;
    let entry = resource_entry(&world)?;
    assert_eq!(
        rest_resource(&entry, PROJECT, SERVER, URI).await,
        python_payload()
    );
    world.backend.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn resource_read_preserves_the_payload_at_both_gateway_entries() -> Result<()> {
    let world = World::new().await?;
    world.server(SERVER, "stdio", None).await?;
    let entry = resource_entry(&world)?;
    let expected = python_payload();
    assert_eq!(rest_resource(&entry, PROJECT, SERVER, URI).await, expected);

    let project = PROJECT.to_string();
    let (mut incoming, ()) = Request::new(()).into_parts();
    let mut bound = HeaderMap::new();
    bound.insert("x-gobby-session-id", HeaderValue::from_static(SESSION));
    incoming.extensions.insert(VerifiedCredential::Bearer {
        authorization: HeaderValue::from_static("fixture-only"),
        bound,
    });
    incoming
        .extensions
        .insert(Admission::Admitted(Caller::Agent(AgentClaims {
            kind: "session".into(),
            session_id: SESSION.into(),
            project_id: project.clone(),
            machine_id: Uuid::from_u128(903).to_string(),
            agent_run_id: None,
            managed_execution_id: None,
            iat: 0,
            exp: i64::MAX,
        })));
    let common = entry
        .entry
        .call(EntryCall {
            inbound: &incoming,
            scope: None,
            call_id: None,
            session_ref: SESSION,
            project: Some(&project),
            call: resource_call(SERVER, URI),
        })
        .await;
    assert_eq!(common, Some(expected));
    world.backend.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn resource_read_refuses_foreign_and_missing_servers_identically() -> Result<()> {
    let world = World::new().await?;
    let id = world.server(SERVER, "stdio", None).await?;
    let entry = resource_entry(&world)?;
    let missing = rest_resource(&entry, FOREIGN, "absent-fixture", URI).await;
    assert_eq!(missing["error_code"], "SERVER_NOT_FOUND");
    assert_eq!(rest_resource(&entry, FOREIGN, SERVER, URI).await, missing);
    assert_eq!(
        rest_resource(&entry, FOREIGN, &id.to_string(), URI).await,
        missing
    );
    assert!(!world.home.path().join("launches").exists());
    Ok(())
}

#[tokio::test]
async fn resource_read_sanitizes_upstream_failure_details() -> Result<()> {
    let world = World::new().await?;
    world.server(SERVER, "stdio", None).await?;
    let entry = resource_entry(&world)?;
    let uri = "fixture://synthetic-private-error-marker";
    let reply = rest_resource(&entry, PROJECT, SERVER, uri).await;
    assert_eq!(reply["error_code"], "SERVER_ERROR");
    assert!(!reply.to_string().contains(uri));
    world.backend.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn resource_read_refuses_missing_credentials_before_launch() -> Result<()> {
    let world = World::new().await?;
    let id = world.server(SERVER, "stdio", None).await?;
    let env = json!({"MUX_FIXTURE": "$secret:missing_resource_fixture"});
    world
        .db
        .get()
        .await?
        .execute(
            "UPDATE mcp_servers SET env = env || $1 WHERE id = $2",
            &[&env, &id],
        )
        .await?;
    let entry = resource_entry(&world)?;
    let reply = rest_resource(&entry, PROJECT, SERVER, URI).await;
    assert_eq!(reply["error_code"], "NEEDS_CONFIGURATION");
    assert!(!reply.to_string().contains("missing_resource_fixture"));
    assert!(!world.home.path().join("launches").exists());
    Ok(())
}
