use gobby_runtime::secrets::SecretStore;
use sha2::{Digest, Sha256};

use super::*;

const FAKE_ACCESS: &str = "test-only-oauth-access-value";
pub(super) const FAKE_BEARER: &str = "Bearer test-only-oauth-access-value";

async fn operator_call(entry: &FixtureEntry) -> RestAnswer {
    call_with_admission(
        entry,
        PROJECT,
        Caller::Browser {
            user_id: Uuid::from_u128(905).to_string(),
        },
        CanonicalCall {
            server: SERVER.into(),
            tool: "echo".into(),
            arguments: json!({"text": "oauth fixture"})
                .as_object()
                .unwrap()
                .clone(),
        },
        None,
        WAIT.as_secs_f64(),
    )
    .await
}

async fn seed_record(world: &World, id: Uuid, url: &str) -> Result<()> {
    let identity = format!("{PROJECT}\n{id}\n{url}");
    let name = format!("mcp_oauth_{:x}", Sha256::digest(identity.as_bytes()));
    let record = json!({
        "resource": {"resource": url},
        "tokens": {"access_token": FAKE_ACCESS, "token_type": "Bearer"},
    });
    SecretStore::new(Arc::clone(&world.db), world.home.path().to_owned())
        .set_in(&name, &record.to_string(), "general", None, Some(PROJECT))
        .await?;
    Ok(())
}

#[tokio::test]
async fn operator_refuses_legacy_websocket_before_oauth_or_connect() -> Result<()> {
    let world = World::new().await?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let stale_url = format!("https://{}/oauth-fixture", listener.local_addr()?);
    let id = world.server(SERVER, "websocket", Some(&stale_url)).await?;
    world
        .db
        .get()
        .await?
        .execute(
            "UPDATE mcp_servers SET requires_oauth = true WHERE id = $1",
            &[&id],
        )
        .await?;

    let entry = world.entry(true);
    let answer = operator_call(&entry).await;
    let attempted_connection = tokio::time::timeout(Duration::from_millis(100), listener.accept())
        .await
        .is_ok();
    world.backend.shutdown().await;

    // With no stored record, reaching the bearer lookup yields AUTHORIZATION_REQUIRED.
    assert_eq!(answer.result["error_code"], "SERVER_UNAVAILABLE");
    assert!(
        !attempted_connection,
        "unsupported transport reached the connector"
    );
    Ok(())
}

#[tokio::test]
async fn oauth_uses_stored_consent_only_for_an_operator_and_the_bound_origin() -> Result<()> {
    let (captured, _logs) = capture_daemon_log();
    let world = World::new().await?;
    let peer = Arc::new(Peer::default());
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/oauth-fixture", listener.local_addr()?);
    let app = Router::new().fallback(handle).with_state(peer.clone());
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let id = world.server(SERVER, "http", Some(&url)).await?;
    world
        .db
        .get()
        .await?
        .execute(
            "UPDATE mcp_servers SET requires_oauth = true WHERE id = $1",
            &[&id],
        )
        .await?;
    let entry = world.entry(true);
    let missing = operator_call(&entry).await;
    let missing_requests = peer.oauth_requests.load(Ordering::Relaxed);

    seed_record(&world, id, &url).await?;
    let untrusted = call(
        &entry,
        PROJECT,
        SERVER,
        "echo",
        json!({"text": "denied"}),
        None,
        WAIT.as_secs_f64(),
    )
    .await;
    let untrusted_requests = peer.oauth_requests.load(Ordering::Relaxed);
    let connected = operator_call(&entry).await;

    let other = Arc::new(Peer::default());
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let moved_url = format!("http://{}/oauth-fixture", listener.local_addr()?);
    let app = Router::new().fallback(handle).with_state(other.clone());
    let moved_server = tokio::spawn(async move { axum::serve(listener, app).await });
    world
        .db
        .get()
        .await?
        .execute(
            "UPDATE mcp_servers SET url = $1 WHERE id = $2",
            &[&moved_url, &id],
        )
        .await?;
    let moved = operator_call(&entry).await;
    let health = world.backend.status();
    world.backend.shutdown().await;
    server.abort();
    moved_server.abort();

    assert_eq!(missing_requests, 0);
    assert_eq!(untrusted_requests, 0);
    assert!(!matches!(untrusted.form, RestForm::ToolResult));
    assert!(
        missing.result.to_string().contains("needs authorization"),
        "missing consent did not return the Python authorization hint"
    );
    echo(connected, "oauth fixture");
    assert!(!matches!(moved.form, RestForm::ToolResult));
    assert_eq!(other.oauth_requests.load(Ordering::Relaxed), 0);
    assert!(!moved.result.to_string().contains(FAKE_ACCESS));
    assert!(!format!("{health:?}").contains(FAKE_ACCESS));
    assert!(!String::from_utf8_lossy(&captured.0.lock().unwrap()).contains(FAKE_ACCESS));
    Ok(())
}

#[tokio::test]
async fn oauth_redirect_does_not_forward_the_token_to_another_origin() -> Result<()> {
    let world = World::new().await?;
    let other = Arc::new(Peer::default());
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let destination = format!("http://{}/oauth-fixture", listener.local_addr()?);
    let app = Router::new().fallback(handle).with_state(other.clone());
    let destination_server = tokio::spawn(async move { axum::serve(listener, app).await });

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/redirect", listener.local_addr()?);
    let source_requests = Arc::new(AtomicUsize::new(0));
    let requests = Arc::clone(&source_requests);
    let app = Router::new().fallback(move |request: Request| async move {
        if request
            .headers()
            .get("authorization")
            .is_some_and(|value| value == FAKE_BEARER)
        {
            requests.fetch_add(1, Ordering::Relaxed);
        }
        Response::builder()
            .status(StatusCode::TEMPORARY_REDIRECT)
            .header("location", destination)
            .body(Body::empty())
            .unwrap()
    });
    let source_server = tokio::spawn(async move { axum::serve(listener, app).await });
    let id = world.server(SERVER, "http", Some(&url)).await?;
    world
        .db
        .get()
        .await?
        .execute(
            "UPDATE mcp_servers SET requires_oauth = true WHERE id = $1",
            &[&id],
        )
        .await?;
    seed_record(&world, id, &url).await?;

    let answer = operator_call(&world.entry(true)).await;
    world.backend.shutdown().await;
    source_server.abort();
    destination_server.abort();
    assert!(
        source_requests.load(Ordering::Relaxed) > 0,
        "the bound origin never received its stored token"
    );
    assert!(!matches!(answer.form, RestForm::ToolResult));
    assert_eq!(other.oauth_requests.load(Ordering::Relaxed), 0);
    assert!(!answer.result.to_string().contains(FAKE_ACCESS));
    Ok(())
}
