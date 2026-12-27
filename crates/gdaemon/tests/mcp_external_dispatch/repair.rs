use std::sync::atomic::AtomicBool;

use super::*;

const SPEC: &str = include_str!("../../../../tests/contracts/fixtures/mcp/openapi_spec.json");

#[derive(Default)]
struct AfterReplies(std::sync::Mutex<Vec<Value>>);

impl PostDispatch for AfterReplies {
    fn after<'a>(
        &'a self,
        _context: &'a CallContext,
        _call: &'a CanonicalCall,
        result: &'a Value,
    ) -> BoxFut<'a, ()> {
        Box::pin(async move { self.0.lock().unwrap().push(result.clone()) })
    }
}

#[tokio::test]
async fn the_gateway_repairs_only_declared_successful_replies() -> Result<()> {
    let (log, _subscriber) = capture_daemon_log();
    let world = World::new().await?;
    let peer = Arc::new(Peer::default());
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let origin = format!("http://{}", listener.local_addr()?);
    let url = format!("{origin}/rpc");
    let slow_seen = Arc::new(AtomicBool::new(false));
    let slow = axum::routing::get({
        let slow_seen = slow_seen.clone();
        move || {
            slow_seen.store(true, Ordering::Relaxed);
            std::future::pending::<StatusCode>()
        }
    });
    let app = Router::new()
        .route("/slow-spec", slow)
        .fallback(handle)
        .with_state(peer);
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let spec = world.home.path().join("response-spec.json");
    tokio::fs::write(&spec, SPEC).await?;
    let bad_spec = world.home.path().join("bad-response-spec.json");
    let marker = "synthetic-private-spec-file-content";
    tokio::fs::write(&bad_spec, format!("{{\"{marker}\": ")).await?;
    let template = Uuid::from_u128(904);
    let id = world.server(SERVER, "http", Some(&url)).await?;
    let pool = world.db.get().await?;
    pool.execute(
        "INSERT INTO mcp_server_templates (id, name, project_id, definition, definition_hash) \
         VALUES ($1, 'repair-fixture', $2, $3, 'repair-fixture')",
        &[&template, &PROJECT, &json!({"output_repair": true})],
    )
    .await?;
    pool.execute(
        "UPDATE mcp_servers SET template_id = $1 WHERE id = $2",
        &[&template, &id],
    )
    .await?;
    drop(pool);
    let after = Arc::new(AfterReplies::default());
    let entry = world.entry_with_post_dispatch(true, after.clone());
    let mut replies = Vec::new();
    for (mode, null_policy, source, tool) in [
        ("off", "drop", spec.as_path(), "get_item"),
        ("strict", "drop", spec.as_path(), "get_item"),
        ("repair", "drop", spec.as_path(), "get_item"),
        ("repair", "empty", spec.as_path(), "get_item"),
        ("repair", "drop", spec.as_path(), "get_item_failure"),
        ("repair", "drop", bad_spec.as_path(), "get_item"),
    ] {
        let values = json!({
            "output_validation": mode,
            "repair_null_policy": null_policy,
            "spec_path": source,
        });
        world
            .db
            .get()
            .await?
            .execute(
                "UPDATE mcp_servers SET template_values = $1 WHERE id = $2",
                &[&values, &id],
            )
            .await?;
        let answer = call(
            &entry,
            PROJECT,
            SERVER,
            tool,
            json!({}),
            None,
            WAIT.as_secs_f64(),
        )
        .await;
        assert!(matches!(answer.form, RestForm::ToolResult));
        replies.push(answer.result);
    }
    let slow_values = json!({
        "output_validation": "repair",
        "repair_null_policy": "drop",
        "spec_url": format!("{origin}/slow-spec"),
    });
    world
        .db
        .get()
        .await?
        .execute(
            "UPDATE mcp_servers SET template_values = $1 WHERE id = $2",
            &[&slow_values, &id],
        )
        .await?;
    let slow_reply = tokio::time::timeout(
        WAIT * 2,
        call(&entry, PROJECT, SERVER, "get_item", json!({}), None, 2.0),
    )
    .await?;
    assert!(slow_seen.load(Ordering::Relaxed));
    assert!(matches!(slow_reply.form, RestForm::ToolResult));
    assert_eq!(slow_reply.result, replies[0]);
    world.backend.shutdown().await;
    server.abort();
    let [off, strict, dropped, empty, error, fall_open] = replies.as_slice() else {
        unreachable!("test collects one reply per case");
    };
    assert_eq!(serde_json::to_vec(off)?, serde_json::to_vec(strict)?);
    assert_eq!(serde_json::to_vec(off)?, serde_json::to_vec(fall_open)?);
    assert!(!serde_json::to_string(&replies)?.contains(marker));
    assert!(!String::from_utf8_lossy(&log.0.lock().unwrap()).contains(marker));
    let peer_log = tokio::fs::read_to_string(world.home.path().join("servers.log"))
        .await
        .unwrap_or_default();
    assert!(!peer_log.contains(marker));
    assert_eq!(error["isError"], true);
    assert_eq!(error["structuredContent"], off["structuredContent"]);
    assert!(
        dropped["structuredContent"].get("label").is_none(),
        "declared repair did not drop a null string"
    );
    assert_eq!(empty["structuredContent"]["label"], "");
    assert_eq!(
        dropped["structuredContent"]["schema_deviations"][0]["path"],
        "$.label"
    );
    replies.push(slow_reply.result);
    assert_eq!(*after.0.lock().unwrap(), replies);
    Ok(())
}
