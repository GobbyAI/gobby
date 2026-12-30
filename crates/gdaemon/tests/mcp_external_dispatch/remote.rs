use std::convert::Infallible;
use std::io::{self, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{Request, State};
use axum::http::{Method, Response, StatusCode};
use futures_util::stream;
use tokio::net::TcpListener;
use tokio::sync::{Mutex, Notify, mpsc};
use tracing_subscriber::Layer;
use tracing_subscriber::filter::filter_fn;
use tracing_subscriber::layer::SubscriberExt;

use super::*;

/// Refreshes the fixture server and counts the tools it now has.
async fn refreshed_tools(world: &World) -> Result<usize> {
    let changes = world.backend.refresh(PROJECT, SERVER, WAIT).await?;
    Ok(changes.new.len() + changes.changed.len() + changes.unchanged.len())
}

const RAW_DETAIL: &str = "synthetic raw upstream error detail";
const LATE_REPLY: &str = "reply for the retired fake request";
const SYNTHETIC: &str = "synthetic-inventory-and-result-value";
const WIRE_HEADERS: [(&str, &str); 3] = [
    ("set-cookie", "fixture=synthetic-cookie-marker"),
    (
        "www-authenticate",
        "Bearer realm=synthetic-challenge-marker",
    ),
    ("x-fixture-private", "synthetic-custom-header-marker"),
];
const WIRE_MARKERS: [&str; 3] = [
    "synthetic-cookie-marker",
    "synthetic-challenge-marker",
    "synthetic-custom-header-marker",
];

#[derive(Clone, Default)]
struct CapturedLog(Arc<std::sync::Mutex<Vec<u8>>>);

impl Write for CapturedLog {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn capture_daemon_log() -> (CapturedLog, tracing::subscriber::DefaultGuard) {
    let captured = CapturedLog::default();
    let writer = captured.clone();
    let routes = tracing_subscriber::fmt::layer()
        .with_writer(move || writer.clone())
        .with_ansi(false)
        .with_filter(filter_fn(|record| {
            gobby_daemon::logging::classify::surface_for_target(record.target()).is_some()
        }));
    let guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(routes));
    tracing::trace!(target: "gobby.mcp", "MCP fixture log capture started");
    (captured, guard)
}

#[derive(Default)]
struct Peer {
    stream: Mutex<Option<mpsc::Sender<String>>>,
    calls: AtomicUsize,
    call_receipts: Mutex<Vec<(&'static str, String)>>,
    list_started: Notify,
    list_released: Notify,
    call_started: Notify,
    initialized: AtomicUsize,
    oauth_requests: AtomicUsize,
    late_id: Mutex<Option<Value>>,
    late_started: Notify,
    late_sent: Notify,
    connect_started: Notify,
    connect_released: Notify,
}

fn response(status: StatusCode, kind: &str, body: impl Into<Body>) -> Response<Body> {
    Response::builder()
        .status(status)
        .header("content-type", kind)
        .body(body.into())
        .unwrap()
}

fn with_wire_headers(mut response: Response<Body>) -> Response<Body> {
    for (name, marker) in WIRE_HEADERS {
        response
            .headers_mut()
            .insert(name, HeaderValue::from_static(marker));
    }
    response
}

async fn handle(State(peer): State<Arc<Peer>>, request: Request) -> Response<Body> {
    let path = request.uri().path();
    if path == "/api/internal/mcp-compat/tools/context" {
        return response(
            StatusCode::OK,
            "application/json",
            json!({"compat": 1, "session_id": SESSION,
                "project_id": PROJECT, "dispatch_project_id": PROJECT})
            .to_string(),
        );
    }
    if path == "/events" && request.method() == Method::GET {
        let (send, recv) = mpsc::channel(16);
        send.send("event: endpoint\ndata: /messages\n\n".into())
            .await
            .unwrap();
        *peer.stream.lock().await = Some(send);
        let body = stream::unfold(recv, |mut recv| async {
            recv.recv()
                .await
                .map(|item| (Ok::<_, Infallible>(item), recv))
        });
        return response(StatusCode::OK, "text/event-stream", Body::from_stream(body));
    }
    let legacy = path == "/messages";
    let wire_auth = path == "/wire-auth";
    let hang_connect = path == "/held-connect";
    let delay_connect = path == "/delayed-connect";
    let redact = path == "/redact";
    if path == "/oauth-fixture" {
        peer.oauth_requests.fetch_add(1, Ordering::Relaxed);
        if !request
            .headers()
            .get("authorization")
            .is_some_and(|value| value == oauth::FAKE_BEARER)
        {
            return response(
                StatusCode::UNAUTHORIZED,
                "text/plain",
                "fixture token missing",
            );
        }
    }
    if redact
        && !request
            .headers()
            .get("x-fixture-value")
            .is_some_and(|value| value == SYNTHETIC)
    {
        return response(
            StatusCode::BAD_REQUEST,
            "text/plain",
            "fixture value missing",
        );
    }
    if request.method() != Method::POST {
        return response(StatusCode::METHOD_NOT_ALLOWED, "text/plain", "");
    }
    let bytes = to_bytes(request.into_body(), 128 * 1024).await.unwrap();
    let message: Value = serde_json::from_slice(&bytes).unwrap();
    let Some(id) = message.get("id") else {
        if legacy && message["method"] == "notifications/cancelled" {
            let id = peer.late_id.lock().await.take();
            if let Some(id) = id {
                assert_eq!(message["params"]["requestId"], id);
                let answer = json!({
                    "jsonrpc": "2.0", "id": id,
                    "result": {"content": [{"type": "text", "text": LATE_REPLY}]}
                });
                let sender = peer.stream.lock().await.clone().unwrap();
                sender
                    .send(format!("event: message\ndata: {answer}\n\n"))
                    .await
                    .unwrap();
                peer.late_sent.notify_one();
            }
        }
        return response(StatusCode::ACCEPTED, "text/plain", "");
    };
    let mut answer = json!({"jsonrpc": "2.0", "id": id});
    match message["method"].as_str() {
        // This peer knows only the initialize handshake.
        Some("server/discover") => {
            answer["error"] = json!({"code": -32601, "message": "method not found"});
        }
        Some("initialize") if hang_connect => {
            peer.connect_started.notify_one();
            return std::future::pending().await;
        }
        Some("initialize") if wire_auth => {
            peer.calls.fetch_add(1, Ordering::Relaxed);
            return with_wire_headers(response(
                StatusCode::UNAUTHORIZED,
                "text/plain",
                "synthetic private upstream response body",
            ));
        }
        Some("initialize") => {
            if delay_connect {
                peer.connect_started.notify_one();
                peer.connect_released.notified().await;
            }
            peer.initialized.fetch_add(1, Ordering::Relaxed);
            answer["result"] = json!({
                "protocolVersion": message["params"]["protocolVersion"],
                "serverInfo": {"name": "local-test-peer", "version": "0.0.0"},
                "capabilities": {"tools": {}}
            });
        }
        Some("tools/list") if redact => {
            answer["result"] = json!({"tools": [{
                "name": format!("inventory-{SYNTHETIC}"),
                "description": format!("fixture description {SYNTHETIC}"),
                "inputSchema": {"type": "object", "properties": {(SYNTHETIC): {"type": "string"}}}
            }]});
        }
        Some("tools/list") => {
            peer.list_started.notify_one();
            peer.list_released.notified().await;
            answer["result"] = json!({"tools": [{
                "name": "listed-by-fixture",
                "description": "Only this fake peer lists the tool",
                "inputSchema": {"type": "object"}
            }]});
        }
        Some("tools/call") => {
            peer.calls.fetch_add(1, Ordering::Relaxed);
            let tool = message["params"]["name"].as_str();
            let transport = if legacy { "sse" } else { "http" };
            peer.call_receipts
                .lock()
                .await
                .push((transport, tool.unwrap_or_default().to_owned()));
            match tool {
                Some("wire_success") => {
                    answer["result"] = json!({
                        "content": [{"type": "text", "text": "wire-ok"}], "isError": false
                    });
                    return with_wire_headers(response(
                        StatusCode::OK,
                        "application/json",
                        answer.to_string(),
                    ));
                }
                Some("get_item" | "get_item_failure") => {
                    let is_error = message["params"]["name"] == "get_item_failure";
                    answer["result"] = json!({
                        "content": [{"type": "text", "text": "{\"id\": 1, \"label\": null}"}],
                        "structuredContent": {"id": 1, "label": null},
                        "isError": is_error
                    });
                }
                Some("success" | "application_error") if redact => {
                    let is_error = message["params"]["name"] == "application_error";
                    answer["result"] = json!({
                        "content": [{"type": "text", "text": format!("fixture text {SYNTHETIC}")}],
                        "structuredContent": {(SYNTHETIC): SYNTHETIC},
                        "isError": is_error
                    });
                }
                Some("error") => {
                    answer["error"] =
                        json!({"code": -32000, "message": RAW_DETAIL, "data": RAW_DETAIL});
                }
                Some("hang") if legacy => return response(StatusCode::ACCEPTED, "text/plain", ""),
                Some("hang") => {
                    peer.call_started.notify_one();
                    return std::future::pending().await;
                }
                Some("late") if legacy => {
                    *peer.late_id.lock().await = Some(id.clone());
                    peer.late_started.notify_one();
                    return response(StatusCode::ACCEPTED, "text/plain", "");
                }
                _ => {
                    answer["result"] = json!({
                        "content": [{"type": "text", "text": message["params"]["arguments"]["text"]}],
                        "isError": false
                    });
                }
            }
        }
        method => panic!("unexpected fixture RPC method {method:?}"),
    }
    if !legacy {
        let mut reply = response(StatusCode::OK, "application/json", answer.to_string());
        if redact {
            reply.headers_mut().insert(
                "x-fixture-private",
                axum::http::HeaderValue::from_static(SYNTHETIC),
            );
        }
        return reply;
    }
    let sender = peer.stream.lock().await.clone().unwrap();
    let _ = sender
        .send(format!("event: message\ndata: {answer}\n\n"))
        .await;
    response(StatusCode::ACCEPTED, "text/plain", "")
}

#[path = "lifecycle.rs"]
mod lifecycle;
#[path = "oauth.rs"]
mod oauth;
#[path = "repair.rs"]
mod repair;
#[path = "wire.rs"]
mod wire;

#[tokio::test]
async fn shutdown_interrupts_an_unanswered_initialize() -> Result<()> {
    let world = World::new().await?;
    let peer = Arc::new(Peer::default());
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/held-connect", listener.local_addr()?);
    let app = Router::new().fallback(handle).with_state(peer.clone());
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    world.server(SERVER, "http", Some(&url)).await?;
    let entry = world.entry(true);

    let call = call(&entry, PROJECT, SERVER, "echo", json!({}), None, 12.0);
    let shutdown = async {
        tokio::time::timeout(WAIT, peer.connect_started.notified())
            .await
            .context("the fixture did not receive initialize")?;
        tokio::time::timeout(WAIT, world.backend.shutdown())
            .await
            .context("shutdown waited for a hanging initialize")?;
        Ok::<_, anyhow::Error>(())
    };
    let (reply, stopped) = tokio::join!(call, shutdown);
    server.abort();
    stopped?;
    assert!(!matches!(reply.form, RestForm::ToolResult));
    assert!(world.backend.status().iter().all(|row| !row.connected));
    Ok(())
}

#[tokio::test]
async fn known_secret_values_are_removed_from_application_results_and_inventory() -> Result<()> {
    use gobby_runtime::secrets::SecretStore;

    let world = World::new().await?;
    let store = SecretStore::new(world.db.clone(), world.home.path().to_path_buf());
    store
        .set_in("mux_fixture", SYNTHETIC, "mcp_server", None, Some(PROJECT))
        .await?;
    let peer = Arc::new(Peer::default());
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/redact", listener.local_addr()?);
    let app = Router::new().fallback(handle).with_state(peer.clone());
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let id = world.server(SERVER, "http", Some(&url)).await?;
    let headers = json!({"x-fixture-value": "$secret:mux_fixture"});
    world
        .db
        .get()
        .await?
        .execute(
            "UPDATE mcp_servers SET headers = $1 WHERE id = $2",
            &[&headers, &id],
        )
        .await?;

    let entry = world.entry(true);
    for (tool, is_error) in [("success", false), ("application_error", true)] {
        let answer = call(&entry, PROJECT, SERVER, tool, json!({}), None, 4.0).await;
        assert!(matches!(answer.form, RestForm::ToolResult));
        assert_eq!(answer.result["isError"], is_error);
        let rendered = answer.result.to_string();
        assert!(rendered.contains("fixture text"));
        assert!(!rendered.contains(SYNTHETIC));
    }

    assert_eq!(refreshed_tools(&world).await?, 1);
    let row = world
        .db
        .get()
        .await?
        .query_one(
            "SELECT row_to_json(tools)::text FROM tools WHERE mcp_server_id = $1",
            &[&id],
        )
        .await?;
    let saved: String = row.get(0);
    assert!(saved.contains("fixture description"));
    assert!(!saved.contains(SYNTHETIC));
    world.backend.shutdown().await;
    server.abort();
    Ok(())
}

#[tokio::test]
async fn sse_late_answer_does_not_complete_a_cancelled_or_subsequent_call() -> Result<()> {
    let world = World::new().await?;
    let peer = Arc::new(Peer::default());
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/events", listener.local_addr()?);
    let app = Router::new().fallback(handle).with_state(peer.clone());
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    world.server(SERVER, "sse", Some(&url)).await?;
    let entry = world.entry(true);
    let scope = Scope::new(SESSION);
    let cancelled = call(
        &entry,
        PROJECT,
        SERVER,
        "late",
        json!({}),
        Some((&scope, "sse-cancel")),
        4.0,
    );
    let send_cancel = async {
        tokio::time::timeout(WAIT, peer.late_started.notified()).await?;
        assert!(world.cancel.cancel(&scope, "sse-cancel"));
        tokio::time::timeout(WAIT, peer.late_sent.notified()).await
    };

    let (answer, supplied) = tokio::join!(cancelled, send_cancel);
    supplied?;
    assert_eq!(answer.result["error_code"], "CANCELLED");
    assert!(!answer.result.to_string().contains(LATE_REPLY));
    echo(
        call(
            &entry,
            PROJECT,
            SERVER,
            "echo",
            json!({"text": "separate answer"}),
            Some((&scope, "sse-after-cancel")),
            4.0,
        )
        .await,
        "separate answer",
    );
    assert_eq!(peer.calls.load(Ordering::Relaxed), 2);
    world.backend.shutdown().await;
    server.abort();
    Ok(())
}

#[tokio::test]
async fn discovery_cannot_commit_after_the_lease_is_reacquired() -> Result<()> {
    discovery_rejects_old_lease(true).await
}

#[tokio::test]
async fn discovery_cannot_commit_after_local_lease_revocation() -> Result<()> {
    discovery_rejects_old_lease(false).await
}

async fn discovery_rejects_old_lease(replace: bool) -> Result<()> {
    let world = World::new().await?;
    let peer = Arc::new(Peer::default());
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/rpc", listener.local_addr()?);
    let app = Router::new().fallback(handle).with_state(peer.clone());
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let id = world.server(SERVER, "http", Some(&url)).await?;

    let discover = world.backend.refresh(PROJECT, SERVER, WAIT);
    let revoke_lease = async {
        tokio::time::timeout(WAIT, peer.list_started.notified()).await?;
        let idle = tokio::time::timeout(WAIT / 2, async {
            tokio::try_join!(
                world.db.get(),
                world.db.get(),
                world.db.get(),
                world.db.get()
            )
        })
        .await??;
        drop(idle);
        // Revocation and the row write must finish while the transport waits for its response.
        world.db.revoke_fence();
        if replace {
            world.hold_epoch(2).await?;
        }
        world
            .db
            .get()
            .await?
            .execute(
                "UPDATE mcp_servers SET enabled = true WHERE id = $1",
                &[&id],
            )
            .await?;
        peer.list_released.notify_one();
        Ok::<_, anyhow::Error>(())
    };
    let (stale, revoked) = tokio::join!(discover, revoke_lease);
    revoked?;
    let query = "SELECT count(*) FROM tools WHERE mcp_server_id = $1";
    let row = world.db.get().await?.query_one(query, &[&id]).await?;
    let stored_tools = row.get::<_, i64>(0);
    assert!(
        stale.is_err() && stored_tools == 0,
        "an inventory from the old lease was committed (published count: {:?}, stored tools: {stored_tools})",
        stale.ok()
    );

    if !replace {
        world.hold_epoch(2).await?;
    }
    peer.list_released.notify_one();
    assert_eq!(refreshed_tools(&world).await?, 1);
    world.backend.shutdown().await;
    server.abort();
    Ok(())
}

#[tokio::test]
async fn discovery_discards_inventory_after_an_in_place_connection_edit() -> Result<()> {
    discovery_rejects_an_edited_connection(
        "UPDATE mcp_servers SET headers = $1, updated_at = now() WHERE id = $2",
    )
    .await
}

#[tokio::test]
async fn discovery_discards_inventory_with_unchanged_timestamp() -> Result<()> {
    discovery_rejects_an_edited_connection("UPDATE mcp_servers SET headers = $1 WHERE id = $2")
        .await
}

async fn discovery_rejects_an_edited_connection(update: &str) -> Result<()> {
    let world = World::new().await?;
    let peer = Arc::new(Peer::default());
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/rpc", listener.local_addr()?);
    let app = Router::new().fallback(handle).with_state(peer.clone());
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let id = world.server(SERVER, "http", Some(&url)).await?;

    let discover = world.backend.refresh(PROJECT, SERVER, WAIT);
    let edit = async {
        tokio::time::timeout(WAIT, peer.list_started.notified()).await?;
        let headers = json!({"x-fixture-revision": "new"});
        let changed = world
            .db
            .get()
            .await?
            .execute(update, &[&headers, &id])
            .await?;
        peer.list_released.notify_one();
        assert_eq!(changed, 1);
        Ok::<_, anyhow::Error>(())
    };
    let (stale, edited) = tokio::join!(discover, edit);
    edited?;
    let query = "SELECT count(*) FROM tools WHERE mcp_server_id = $1";
    let row = world.db.get().await?.query_one(query, &[&id]).await?;
    world.backend.shutdown().await;
    server.abort();
    assert!(stale.is_err(), "discovery accepted a stale connection spec");
    assert_eq!(row.get::<_, i64>(0), 0, "stale inventory was published");
    Ok(())
}

#[tokio::test]
async fn external_http_and_sse_use_gateway_tool_result_and_failure_forms() -> Result<()> {
    let (captured, _logs) = capture_daemon_log();
    let world = World::new().await?;
    let peer = Arc::new(Peer::default());
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let app = Router::new().fallback(handle).with_state(peer.clone());
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let entry = world.entry(true);
    for (transport, path) in [("http", "/rpc"), ("sse", "/events")] {
        let url = format!("http://{address}{path}");
        world.server(transport, transport, Some(&url)).await?;
        echo(
            call(
                &entry,
                PROJECT,
                transport,
                "echo",
                json!({"text": transport}),
                None,
                4.0,
            )
            .await,
            transport,
        );
        let error = call(&entry, PROJECT, transport, "error", json!({}), None, 4.0).await;
        assert!(!matches!(error.form, RestForm::ToolResult));
        assert!(!error.result.to_string().contains(RAW_DETAIL));
        let elapsed = call(&entry, PROJECT, transport, "hang", json!({}), None, 3.0).await;
        assert!(
            elapsed.result["error"]
                .as_str()
                .is_some_and(|message| message.to_ascii_lowercase().contains("timed out"))
        );
    }
    {
        let receipts = peer.call_receipts.lock().await;
        let receipts: Vec<_> = receipts
            .iter()
            .map(|(transport, tool)| (*transport, tool.as_str()))
            .collect();
        assert_eq!(
            receipts,
            [
                ("http", "echo"),
                ("http", "error"),
                ("http", "hang"),
                ("sse", "echo"),
                ("sse", "error"),
                ("sse", "hang"),
            ]
        );
    }
    world.backend.shutdown().await;
    server.abort();
    let capture = captured.0.lock().unwrap();
    let captured = String::from_utf8_lossy(&capture);
    assert!(captured.contains("MCP fixture log capture started"));
    assert!(!captured.contains(RAW_DETAIL));
    Ok(())
}
