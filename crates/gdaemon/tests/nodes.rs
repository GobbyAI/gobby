#![cfg(unix)]

use super::common;

use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use anyhow::{Context, Result};
use bytes::Bytes;
use common::{
    TIMEOUT, TestCert, WsCapture, frame, read_exact_into, read_head, self_signed, ws_upgrade,
};
use futures_util::{SinkExt, StreamExt};
use gobby_core::bootstrap::parse_hub_database_bootstrap;
use gobby_core::write_fence::WriteFence;

use gobby_daemon::{
    front_door::routes::{FAMILIES, RouteTable},
    front_door::{
        FrontDoorState,
        auth::{AuthState, KeyResolver, PostgresKeyResolver},
        health::BackendState,
    },
    nodes::{
        HubNodes, NativeRoutes,
        channel::{self, AckOutcome},
        registry::{PersistOutcome, Registry},
    },
};
use gobby_daemon::{
    front_door::{FrontDoor, relay::HubRelay},
    serve::serve_doors,
    state::NodeServices,
};
use http_body_util::{BodyExt, Full};
use hyper::{Request, Response, StatusCode, service::service_fn};
use hyper_util::rt::TokioIo;
use tokio::time::{Duration, Instant, timeout, timeout_at};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{mpsc, oneshot},
    task::JoinHandle,
};
use tokio_rustls::TlsAcceptor;
use tokio_tungstenite::{WebSocketStream, tungstenite::Message as PeerMessage};
use uuid::Uuid;

use common::channel::*;

struct Hub {
    addr: SocketAddr,
    cert: TestCert,
    connections: Arc<AtomicUsize>,
    seen: mpsc::UnboundedReceiver<serde_json::Value>,
    task: JoinHandle<()>,
}

impl Drop for Hub {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn hub() -> Hub {
    let cert = self_signed("127.0.0.1", &[]);
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("hub bind");
    let addr = listener.local_addr().expect("hub address");
    let connections = Arc::new(AtomicUsize::new(0));
    let count = connections.clone();
    let acceptor = TlsAcceptor::from(cert.loaded.config.clone());
    let (sent, seen) = mpsc::unbounded_channel();
    let task = tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.expect("hub accept");
            count.fetch_add(1, Ordering::Relaxed);
            let acceptor = acceptor.clone();
            let sent = sent.clone();
            tokio::spawn(async move {
                let Ok(stream) = acceptor.accept(stream).await else {
                    return;
                };
                let service = service_fn(move |request: Request<hyper::body::Incoming>| {
                    let sent = sent.clone();
                    async move {
                        let path = request.uri().to_string();
                        let headers = request.headers().clone();
                        let body = request
                            .into_body()
                            .collect()
                            .await
                            .expect("hub body")
                            .to_bytes();
                        let value = serde_json::json!({
                            "path": path,
                            "host": headers.get("host").and_then(|v| v.to_str().ok()),
                            "authorization": headers.get("authorization")
                                .and_then(|v| v.to_str().ok()),
                            "break_glass": headers.get("x-gobby-break-glass")
                                .and_then(|v| v.to_str().ok()),
                            "key_id": headers.get("x-gobby-key-id").and_then(|v| v.to_str().ok()),
                            "body": String::from_utf8(body.to_vec()).expect("UTF-8 body"),
                        });
                        sent.send(value.clone()).expect("capture request");
                        Ok::<_, Infallible>(Response::new(Full::new(Bytes::from(
                            value.to_string(),
                        ))))
                    }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    Hub {
        addr,
        cert,
        connections,
        seen,
        task,
    }
}

async fn send(addr: SocketAddr, request: Request<Full<Bytes>>) -> (StatusCode, serde_json::Value) {
    let (status, _, body) = send_response(addr, request).await;
    (
        status,
        serde_json::from_slice(&body).expect("response JSON"),
    )
}

async fn send_response(
    addr: SocketAddr,
    request: Request<Full<Bytes>>,
) -> (StatusCode, hyper::HeaderMap, Bytes) {
    tokio::time::timeout(TIMEOUT, async {
        let stream = TcpStream::connect(addr).await.expect("connect node");
        let (mut client, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .expect("client handshake");
        let task = tokio::spawn(connection);
        let response = client.send_request(request).await.expect("node response");
        let status = response.status();
        let headers = response.headers().clone();
        let body = response
            .into_body()
            .collect()
            .await
            .expect("response body")
            .to_bytes();
        task.abort();
        (status, headers, body)
    })
    .await
    .expect("request deadline")
}

fn get(path: &str) -> Request<Full<Bytes>> {
    Request::get(path)
        .header("host", "node.invalid")
        .header("authorization", format!("Bearer {KEY}"))
        .body(Full::new(Bytes::new()))
        .expect("get request")
}

#[tokio::test]
async fn node_relays_over_pinned_tls() {
    let mut hub = hub().await;
    let origin = format!("https://{}", hub.addr);
    let front = node(
        &origin,
        Some(&hub.cert.dir.path().join("front_door.crt")),
        false,
    )
    .await;
    for path in ["/api/one?x=1", "/api/two?y=2"] {
        let (status, body) = send(front.addr, get(path)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["path"], path);
        assert_eq!(body["authorization"], format!("Bearer {KEY}"));
        assert_eq!(body["host"], hub.addr.to_string());
        assert!(body["key_id"].is_null(), "node authenticated the key");
        let seen = tokio::time::timeout(TIMEOUT, hub.seen.recv())
            .await
            .expect("hub capture deadline")
            .expect("hub request");
        assert_eq!(seen, body);
    }
    assert_eq!(
        hub.connections.load(Ordering::Relaxed),
        1,
        "TLS connection was not reused"
    );
    let refused = common::refused_addr().await;
    let refused_origin = format!("https://{refused}");
    let down = node(
        &refused_origin,
        Some(&hub.cert.dir.path().join("front_door.crt")),
        false,
    )
    .await;
    let (status, body) = send(down.addr, get("/api/health")).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["backend"]["target"], refused_origin);
}

#[tokio::test]
async fn node_refuses_an_unpinned_hub() {
    let mut hub = hub().await;
    let wrong = self_signed("127.0.0.1", &[]);
    let node = node(
        &format!("https://{}", hub.addr),
        Some(&wrong.dir.path().join("front_door.crt")),
        false,
    )
    .await;
    let (status, _) = send(node.addr, get("/api/secret")).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert!(
        hub.seen.try_recv().is_err(),
        "unpinned hub received the request"
    );
}

async fn ws_hub(
    expected: usize,
    reply: Vec<u8>,
) -> (TestCert, SocketAddr, oneshot::Receiver<WsCapture>) {
    let cert = self_signed("127.0.0.1", &[]);
    let acceptor = TlsAcceptor::from(cert.loaded.config.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("WS hub bind");
    let addr = listener.local_addr().expect("WS hub address");
    let (done, capture) = oneshot::channel();
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("WS hub accept");
        let mut stream = acceptor.accept(stream).await.expect("WS hub TLS");
        let (request_head, mut received) = read_head(&mut stream).await;
        stream
            .write_all(
                b"HTTP/1.1 101 Switching Protocols\r\nupgrade: websocket\r\n\
                  connection: Upgrade\r\nsec-websocket-accept: stub\r\n\
                  sec-websocket-extensions: permessage-deflate\r\n\r\n",
            )
            .await
            .expect("WS 101");
        while received.len() < expected {
            let mut chunk = [0u8; 4096];
            let count = stream.read(&mut chunk).await.expect("WS hub read");
            assert_ne!(count, 0, "WS client closed before frames");
            received.extend_from_slice(&chunk[..count]);
        }
        stream.write_all(&reply).await.expect("WS hub reply");
        stream.shutdown().await.expect("WS hub shutdown");
        assert!(
            done.send(WsCapture {
                request_head,
                received
            })
            .is_ok(),
            "WS capture receiver closed"
        );
    });
    (cert, addr, capture)
}

fn corpus_frames(masked: bool) -> Vec<u8> {
    let dir =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/terminal_ws_golden");
    let manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.join("manifest.json")).expect("golden manifest"))
            .expect("manifest JSON");
    let names = manifest["fixtures"].as_array().expect("fixtures");
    assert!(!names.is_empty());
    let mut frames = Vec::new();
    for name in names {
        frames.extend(frame(
            0x81,
            &std::fs::read(dir.join(name.as_str().expect("fixture name"))).expect("golden payload"),
            masked,
        ));
    }
    frames.extend(frame(0x88, &1000u16.to_be_bytes(), masked));
    frames
}

async fn ws_roundtrip(ws_listener: bool, extra: &str) -> String {
    let outgoing = corpus_frames(true);
    let incoming = corpus_frames(false);
    let (cert, addr, capture) = ws_hub(outgoing.len(), incoming.clone()).await;
    let node = node(
        &format!("https://{addr}"),
        Some(&cert.dir.path().join("front_door.crt")),
        ws_listener,
    )
    .await;
    let mut stream = TcpStream::connect(node.addr)
        .await
        .expect("WS node connect");
    let (head, mut received) = tokio::time::timeout(
        TIMEOUT,
        ws_upgrade(
            &mut stream,
            node.addr,
            "/api/terminals/ws?token=opaque",
            extra,
        ),
    )
    .await
    .expect("WS upgrade deadline");
    assert!(head.starts_with("HTTP/1.1 101"), "{head}");
    assert!(
        head.to_ascii_lowercase()
            .contains("sec-websocket-extensions: permessage-deflate")
    );
    stream.write_all(&outgoing).await.expect("send corpus");
    tokio::time::timeout(
        TIMEOUT,
        read_exact_into(&mut stream, &mut received, incoming.len()),
    )
    .await
    .expect("WS read deadline");
    let seen = tokio::time::timeout(TIMEOUT, capture)
        .await
        .expect("WS capture deadline")
        .expect("WS capture result");
    assert_eq!(seen.received, outgoing);
    assert_eq!(received, incoming);
    assert!(
        seen.request_head.contains(&format!("host: {addr}\r\n")),
        "{}",
        seen.request_head
    );
    let path = if ws_listener {
        "/ws?token=opaque"
    } else {
        "/api/terminals/ws?token=opaque"
    };
    assert!(
        seen.request_head
            .starts_with(&format!("GET {path} HTTP/1.1\r\n")),
        "{}",
        seen.request_head
    );
    seen.request_head
}

#[tokio::test]
async fn node_relays_ws_over_pinned_tls() {
    ws_roundtrip(false, "").await;
    ws_roundtrip(true, "").await;
    for (origin, host, dial) in [
        ("https://hub.example", "hub.example", "hub.example:443"),
        ("http://hub.example", "hub.example", "hub.example:80"),
        ("https://[::1]:7443", "::1", "[::1]:7443"),
        ("http://[::1]", "::1", "[::1]:80"),
    ] {
        let cert = self_signed("127.0.0.1", &[]);
        let relay = HubRelay::new(origin, Some(&cert.cert_pem)).expect("origin parse");
        assert_eq!(relay.host, host);
        assert_eq!(relay.dial, dial);
    }
}

#[tokio::test]
async fn node_relays_managed_challenge_and_answers_interactive_natively() {
    let mut hub = hub().await;
    let node = node(
        &format!("https://{}", hub.addr),
        Some(&hub.cert.dir.path().join("front_door.crt")),
        false,
    )
    .await;
    let body = r#"{"nonce":"aGVsbG8","kind":"interactive"}"#;
    let challenge = |body: &str| {
        Request::post("/api/runtime/handshake/challenge")
            .header("host", "node.invalid")
            .body(Full::new(Bytes::copy_from_slice(body.as_bytes())))
            .expect("challenge")
    };
    let (status, proof) = send(node.addr, challenge(body)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        proof["proof"],
        "4163c345e4d8622b215e6153831f84cd9f9f5d1dbac5f27bd3760568c3e3ee73"
    );
    assert_eq!(hub.connections.load(Ordering::Relaxed), 0);
    assert!(hub.seen.try_recv().is_err());
    let body = r#"{"nonce":"aGVsbG8","kind":"managed","claims":{}}"#;
    let (status, response) = send(node.addr, challenge(body)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(response["path"], "/api/runtime/handshake/challenge");
    assert_eq!(response["body"], body);
}

#[tokio::test]
async fn node_startup_requires_a_pinned_hub() {
    let home = tempfile::tempdir().expect("missing pin home");
    let path = write_bootstrap(home.path(), "https://127.0.0.1:1", None, None);
    let bootstrap =
        parse_hub_database_bootstrap(&std::fs::read_to_string(&path).expect("bootstrap read"))
            .expect("parse")
            .expect("bootstrap");
    let error = NodeServices::prepare(&bootstrap, &path, home.path())
        .err()
        .expect("missing pin refusal");
    assert!(error.to_string().contains("gobby node enroll"));
    assert!(
        error
            .to_string()
            .contains("has no hub_cert for an https hub")
    );
    assert!(!home.path().join("gobby.pid.lock").exists());
    let plain = node(
        "http://127.0.0.1:1",
        Some(Path::new("/missing/ignored/pin")),
        false,
    )
    .await;
    let (status, _) = send(plain.addr, get("/api/health")).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);

    let hub = hub().await;
    let home = tempfile::tempdir().expect("spawned node home");
    let first = std::net::TcpListener::bind("127.0.0.1:0").expect("HTTP probe");
    let second = std::net::TcpListener::bind("127.0.0.1:0").expect("WS probe");
    let ports = [
        first.local_addr().expect("HTTP port").port(),
        second.local_addr().expect("WS port").port(),
    ];
    write_bootstrap(
        home.path(),
        &format!("https://{}", hub.addr),
        Some(&hub.cert.dir.path().join("front_door.crt")),
        Some(ports),
    );
    drop((first, second));
    let log_path = home.path().join("serve.log");
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_gdaemon"))
        .kill_on_drop(true)
        .arg("serve")
        .env("GOBBY_HOME", home.path())
        .env_remove("GOBBY_PARENT_FD")
        .env_remove("GOBBY_SERVICE_LAUNCH")
        .env_remove("GOBBY_SERVICE_NONCE")
        .stderr(std::fs::File::create(&log_path).expect("serve log"))
        .spawn()
        .expect("spawn node");
    let stream = tokio::time::timeout(TIMEOUT, async {
        loop {
            assert!(
                child.try_wait().expect("poll serve").is_none(),
                "serve exited: {}",
                std::fs::read_to_string(&log_path).expect("stderr")
            );
            if let Ok(stream) = TcpStream::connect(("127.0.0.1", ports[0])).await {
                break stream;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("serve startup deadline");
    drop(stream);
    let (status, body) = send(
        ([127, 0, 0, 1], ports[0]).into(),
        get("/api/spawned?node=1"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["path"], "/api/spawned?node=1");
    child.kill().await.expect("stop node");
}

#[tokio::test]
async fn node_strips_break_glass_before_the_hub() {
    let hub = hub().await;
    let node = node(
        &format!("https://{}", hub.addr),
        Some(&hub.cert.dir.path().join("front_door.crt")),
        false,
    )
    .await;
    let mut request = get("/api/mcp/servers");
    request
        .headers_mut()
        .insert("x-gobby-break-glass", "privileged".parse().expect("header"));
    let (status, body) = send(node.addr, request).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body["break_glass"].is_null());
    let head = ws_roundtrip(true, "x-gobby-break-glass: privileged\r\n").await;
    assert!(
        !head.to_ascii_lowercase().contains("x-gobby-break-glass"),
        "{head}"
    );
}

#[tokio::test]
async fn key_resolver_checks_out_from_the_injected_pool() -> Result<()> {
    channel_database(async |db| {
        let pool = db.pool()?;
        let resolver = PostgresKeyResolver::new(pool.clone());
        let identity = resolver
            .resolve(&gobby_core::api_key_format::hash(KEY))
            .await;
        assert!(
            matches!(&identity, Ok(Some(found)) if found.key_id == db.key_id.to_string()),
            "resolver did not resolve through the injected pool: {identity:?}"
        );
        assert_eq!(pool.status().size, 1, "resolver used a pool of its own");
        Ok(())
    })
    .await
}

#[tokio::test]
async fn machines_api_lists_rows_with_connection_state() -> Result<()> {
    use gobby_daemon::nodes::release_frames::{Refusal, RefusalReason};

    channel_database(async |db| {
        let user: Uuid = db
            .admin
            .query_one(
                &format!("SELECT user_id FROM {}.api_keys WHERE id=$1", db.schema),
                &[&db.key_id],
            )
            .await?
            .get(0);
        let early = Uuid::from_u128(1);
        let tied = Uuid::from_u128(2);
        let foreign = Uuid::from_u128(3);
        db.admin
            .execute(
                &format!(
                    "UPDATE {}.machines SET owner_user_id=$1, ref=9, \
                hostname='node', os='macos', label='Desk', tailscale_name='desk.test', \
                first_seen='2026-01-03T00:00:00Z', last_seen='2026-01-04T01:02:03+02:00', \
                last_heartbeat_at='2026-01-05T00:00:00Z', node_version='0.4.19' WHERE id=$2",
                    db.schema
                ),
                &[&user, &db.machine],
            )
            .await?;
        db.admin
            .execute(
                &format!(
                    "INSERT INTO {}.machines(id,owner_user_id,first_seen) VALUES \
                ($1,$4,'2026-01-01T00:00:00Z'), ($2,$4,'2026-01-01T00:00:00Z'), \
                ($3,$5,'2025-01-01T00:00:00Z')",
                    db.schema
                ),
                &[&early, &tied, &foreign, &user, &Uuid::new_v4()],
            )
            .await?;
        let hub = channel_hub(db, channel_timing()).await?;
        hub.nodes
            .registry
            .release_target_cache()
            .refresh(async || Ok::<_, anyhow::Error>(Some(semver::Version::new(0, 4, 22))))
            .await?;
        hub.nodes.registry.record_refusal(
            db.machine,
            Refusal {
                reason: RefusalReason::NodeTooOld,
                hub_contract: 5,
                node_contract: Some(4),
                target_release: Some("0.4.21".into()),
                message: "Update the node.".into(),
            },
            "0.4.20".into(),
            "2026-01-06T01:02:03Z".parse()?,
        );
        let (pending, _pending_close, _commands) = hub.nodes.registry.register(tied);
        // An admitted slot must remain disconnected until its acknowledgement.
        let (status, body) = send(hub.addr, get("/api/machines")).await;
        assert_eq!(status, StatusCode::OK);
        let rows = body["machines"].as_array().expect("machine list");
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[2]["target_release"], "0.4.22");
        assert_eq!(
            rows[2]["refusal"],
            serde_json::json!({
                "reason": "node_too_old",
                "message": "Update the node.",
                "at": "2026-01-06T01:02:03Z",
            })
        );
        assert!(rows[0]["refusal"].is_null());
        assert!(rows[1]["refusal"].is_null());
        let machine_path = format!("/api/machines/{}", db.machine);
        let (status, disconnected) = send(hub.addr, get(&machine_path)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(disconnected, rows[2]);
        assert_eq!(
            rows.iter()
                .map(|row| row["id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec![early.to_string(), tied.to_string(), db.machine.to_string()]
        );
        let fields = [
            "id",
            "ref",
            "hostname",
            "os",
            "label",
            "tailscale_name",
            "first_seen",
            "last_seen",
            "last_heartbeat_at",
            "node_version",
            "connected",
            "target_release",
            "refusal",
        ];
        for row in rows {
            let object = row.as_object().expect("machine object");
            assert_eq!(object.len(), fields.len());
            assert!(fields.iter().all(|field| object.contains_key(*field)));
            assert_eq!(row["connected"], false);
            for field in ["first_seen", "last_seen", "last_heartbeat_at"] {
                if let Some(value) = row[field].as_str() {
                    time::OffsetDateTime::parse(
                        value,
                        &time::format_description::well_known::Rfc3339,
                    )?;
                } else {
                    assert!(row[field].is_null());
                }
            }
        }
        for field in [
            "ref",
            "hostname",
            "os",
            "label",
            "tailscale_name",
            "last_seen",
            "last_heartbeat_at",
            "node_version",
        ] {
            assert!(rows[0][field].is_null(), "{field} must preserve null");
        }
        for (field, expected) in [
            ("hostname", "node"),
            ("os", "macos"),
            ("label", "Desk"),
            ("tailscale_name", "desk.test"),
            ("node_version", "0.4.19"),
        ] {
            assert_eq!(rows[2][field], expected);
        }
        assert_eq!(rows[2]["ref"], 9);
        assert_eq!(
            time::OffsetDateTime::parse(
                rows[2]["last_seen"].as_str().unwrap(),
                &time::format_description::well_known::Rfc3339
            )?,
            time::OffsetDateTime::parse(
                "2026-01-03T23:02:03Z",
                &time::format_description::well_known::Rfc3339
            )?
        );
        assert!(hub.nodes.registry.mark_live(tied, pending));
        let path = format!("/api/machines/{tied}");
        let (status, live) = send(hub.addr, get(&path)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(live["id"], tied.to_string());
        assert_eq!(live["connected"], true);
        assert_eq!(live.as_object().unwrap().len(), fields.len());
        let (_, list) = send(hub.addr, get("/api/machines")).await;
        assert_eq!(list["machines"][1], live);
        hub.nodes.registry.remove(tied, pending);
        assert_eq!(send(hub.addr, get(&path)).await.1["connected"], false);
        for id in [
            foreign.to_string(),
            Uuid::new_v4().to_string(),
            "malformed".into(),
        ] {
            let (status, body) = send(hub.addr, get(&format!("/api/machines/{id}"))).await;
            assert_eq!(status, StatusCode::NOT_FOUND);
            assert_eq!(body["code"], "machine_not_found");
        }
        let mut peer = open_channel(hub.addr).await?;
        hello(&mut peer, "inventory-live").await?;
        ack(&mut peer, db.machine).await?;
        let (status, machine) = send(hub.addr, get(&machine_path)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(machine["connected"], true);
        assert_eq!(machine["node_version"], "inventory-live");
        assert_eq!(machine["target_release"], "0.4.22");
        assert!(machine["refusal"].is_null());
        let standalone = channel_door(
            db,
            channel_timing(),
            Some(NativeRoutes::Standalone(Some(db.pool()?))),
        )
        .await?;
        let (_, body) = send(standalone.addr, get("/api/machines")).await;
        assert_eq!(body["machines"].as_array().unwrap().len(), 3);
        for row in body["machines"].as_array().unwrap() {
            assert_eq!(row["connected"], false);
            assert_eq!(row.get("target_release"), Some(&serde_json::Value::Null));
            assert_eq!(row.get("refusal"), Some(&serde_json::Value::Null));
        }
        drop(peer);
        timeout(TIMEOUT, async {
            let mut poll = tokio::time::interval(Duration::from_millis(5));
            while hub.nodes.registry.is_connected(db.machine) {
                poll.tick().await;
            }
        })
        .await?;
        assert_eq!(
            send(hub.addr, get(&machine_path)).await.1["connected"],
            false
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn machines_api_unknown_paths_use_error_contract() -> Result<()> {
    channel_database(async |db| {
        let hub = channel_hub(db, channel_timing()).await?;
        let standalone = channel_door(db, channel_timing(), Some(NativeRoutes::default())).await?;
        for addr in [hub.addr, standalone.addr] {
            for path in ["/api/machines/", "/api/machines/unknown/deeper"] {
                let (status, headers, body) = send_response(addr, get(path)).await;
                assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
                assert_eq!(headers["content-type"], "application/json", "{path}");
                let body: serde_json::Value = serde_json::from_slice(&body)?;
                assert_eq!(body["code"], "machine_not_found", "{path}");
                assert!(body["error"].is_string(), "{path}: {body}");
                assert_eq!(body.as_object().context("error object")?.len(), 2);
                let mut request = get(path);
                request.headers_mut().remove("authorization");
                let (status, body) = send(addr, request).await;
                assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
                assert_eq!(body["code"], "missing_auth", "{path}");
            }
        }
        Ok(())
    })
    .await
}

#[tokio::test]
async fn machines_api_unsupported_methods_use_error_contract() -> Result<()> {
    channel_database(async |db| {
        let hub = channel_hub(db, channel_timing()).await?;
        let standalone = channel_door(db, channel_timing(), Some(NativeRoutes::default())).await?;
        for addr in [hub.addr, standalone.addr] {
            for path in [
                "/api/machines".to_string(),
                format!("/api/machines/{}", db.machine),
            ] {
                for method in ["POST", "PUT", "PATCH", "DELETE", "OPTIONS"] {
                    let mut request = get(&path);
                    *request.method_mut() = method.parse()?;
                    let (status, headers, body) = send_response(addr, request).await;
                    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED, "{method} {path}");
                    assert_eq!(
                        headers["content-type"], "application/json",
                        "{method} {path}"
                    );
                    assert_eq!(headers["allow"], "GET,HEAD", "{method} {path}");
                    let body: serde_json::Value = serde_json::from_slice(&body)?;
                    assert_eq!(body["code"], "method_not_allowed", "{method} {path}");
                    assert!(body["error"].is_string(), "{method} {path}: {body}");
                    assert_eq!(body.as_object().context("error object")?.len(), 2);
                    let mut request = get(&path);
                    *request.method_mut() = method.parse()?;
                    request.headers_mut().remove("authorization");
                    let (status, body) = send(addr, request).await;
                    assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {path}");
                    assert_eq!(body["code"], "missing_auth", "{method} {path}");
                }
            }
        }
        Ok(())
    })
    .await
}

/// Python's recorded answer to `Bearer {key}` sent with `method` to a machines fallback,
/// from Python's own `AuthMiddleware` and `AuthService` with no front-door proof; the
/// fixture names the capture command.
fn recorded_malformed_key_refusal(key: &str, method: &str) -> serde_json::Value {
    let document: serde_json::Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/unparsable_bearer.json"
    )))
    .expect("the recorded fixture");
    let authorization = format!("Bearer {key}");
    let row = document["rows"]
        .as_array()
        .expect("recorded rows")
        .iter()
        .find(|row| {
            row["role"] == "machines"
                && row["authorization"] == authorization.as_str()
                && row["method"] == method
        })
        .unwrap_or_else(|| panic!("a recorded machines row for {method}"));
    assert_eq!(row["status"], 401, "{method}");
    assert_eq!(row["content_type"], "application/json", "{method}");
    serde_json::from_str(row["body"].as_str().expect("a recorded body"))
        .expect("a recorded JSON body")
}

#[tokio::test]
async fn machines_api_fallbacks_reject_invalid_keys() -> Result<()> {
    channel_database(async |db| {
        let hub = channel_hub(db, channel_timing()).await?;
        let standalone = channel_door(
            db,
            channel_timing(),
            Some(NativeRoutes::Standalone(Some(db.pool()?))),
        )
        .await?;
        for addr in [hub.addr, standalone.addr] {
            let (status, body) = send(addr, get("/api/machines")).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body, serde_json::json!({"machines": []}));
        }
        let forged = "gobby_00000000000000000000000000000000000000000002CZclj";
        let malformed = "gobby_003aUlTJC7tjlCTQj2uNU3MFagCXG9LRKRcwGkBIDlf1Yo7hQ";
        assert!(gobby_core::api_key_format::parse(forged).is_some());
        assert!(gobby_core::api_key_format::parse(malformed).is_none());
        assert_ne!(forged, KEY);
        for (key_case, key) in [
            ("forged", forged),
            ("malformed", malformed),
            ("revoked", KEY),
        ] {
            if key_case == "revoked" {
                db.revoke().await?;
            }
            for (mode, addr) in [("hub", hub.addr), ("standalone", standalone.addr)] {
                for path in [
                    "/api/machines/".to_string(),
                    "/api/machines/unknown/deeper".to_string(),
                    "/api/machines".to_string(),
                    format!("/api/machines/{}", db.machine),
                ] {
                    let methods: &[&str] = if path.ends_with('/') || path.ends_with("/deeper") {
                        &["GET", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"]
                    } else {
                        &["POST", "PUT", "PATCH", "DELETE", "OPTIONS"]
                    };
                    for method in methods {
                        let mut request = get(&path);
                        *request.method_mut() = method.parse()?;
                        request
                            .headers_mut()
                            .insert("authorization", format!("Bearer {key}").parse()?);
                        request
                            .headers_mut()
                            .insert("x-gobby-user-id", Uuid::new_v4().to_string().parse()?);
                        let (status, headers, body) = send_response(addr, request).await;
                        let context = format!("{mode} {key_case} {method} {path}");
                        assert_eq!(status, StatusCode::UNAUTHORIZED, "{context}");
                        assert_eq!(headers["content-type"], "application/json", "{context}");
                        let body: serde_json::Value = serde_json::from_slice(&body)?;
                        // A key that does not parse is no API key to the front door, so
                        // native admission answers it with Python's recorded refusal.
                        let expected = if key_case == "malformed" {
                            recorded_malformed_key_refusal(key, method)
                        } else {
                            serde_json::json!({
                                "code": "missing_auth",
                                "error": "Authentication required",
                            })
                        };
                        assert_eq!(body, expected, "{context}");
                    }
                }
            }
        }
        Ok(())
    })
    .await
}

#[tokio::test]
async fn machines_api_item_head_preserves_owner_scope() -> Result<()> {
    channel_database(async |db| {
        db.admin
            .execute(
                &format!(
                    "UPDATE {}.machines SET owner_user_id=(\
                     SELECT user_id FROM {}.api_keys WHERE id=$1) WHERE id=$2",
                    db.schema, db.schema
                ),
                &[&db.key_id, &db.machine],
            )
            .await?;
        let foreign = Uuid::new_v4();
        db.admin
            .execute(
                &format!(
                    "INSERT INTO {}.machines(id,owner_user_id) VALUES ($1,$2)",
                    db.schema
                ),
                &[&foreign, &Uuid::new_v4()],
            )
            .await?;
        let hub = channel_hub(db, channel_timing()).await?;
        let standalone = channel_door(
            db,
            channel_timing(),
            Some(NativeRoutes::Standalone(Some(db.pool()?))),
        )
        .await?;
        for (mode, addr) in [("hub", hub.addr), ("standalone", standalone.addr)] {
            for (owner, id, expected) in [
                ("owned", db.machine, StatusCode::OK),
                ("foreign", foreign, StatusCode::NOT_FOUND),
            ] {
                let path = format!("/api/machines/{id}");
                let mut request = get(&path);
                *request.method_mut() = hyper::Method::HEAD;
                let (status, headers, body) = send_response(addr, request).await;
                assert_eq!(status, expected, "{mode} {owner} HEAD {path}");
                assert_eq!(
                    headers["content-type"], "application/json",
                    "{mode} {owner} HEAD {path}"
                );
                assert!(body.is_empty(), "{mode} {owner} HEAD {path}: {body:?}");
            }
        }
        Ok(())
    })
    .await
}

#[tokio::test]
async fn machines_api_unavailable_advertises_retry() -> Result<()> {
    channel_database(async |db| {
        let hub = channel_hub(db, channel_timing()).await?;
        let standalone = channel_door(db, channel_timing(), Some(NativeRoutes::default())).await?;
        let paths = [
            "/api/machines".to_string(),
            format!("/api/machines/{}", db.machine),
        ];
        let check_retry = async |addr| -> Result<()> {
            for path in &paths {
                let (status, headers, body) = send_response(addr, get(path)).await;
                assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{path}");
                assert_eq!(
                    headers
                        .get("retry-after")
                        .and_then(|value| value.to_str().ok()),
                    Some("1"),
                    "{path}"
                );
                let body: serde_json::Value = serde_json::from_slice(&body)?;
                assert_eq!(body["code"], "machines_unavailable", "{path}");
                assert!(body["error"].is_string(), "{path}: {body}");
                assert_eq!(body.as_object().context("error object")?.len(), 2);
            }
            Ok(())
        };
        for (addr, expected_status) in [
            (hub.addr, StatusCode::OK),
            (standalone.addr, StatusCode::SERVICE_UNAVAILABLE),
        ] {
            let mut request = get("/api/machines");
            *request.method_mut() = hyper::Method::HEAD;
            let (status, headers, body) = send_response(addr, request).await;
            assert_eq!(status, expected_status);
            assert_eq!(headers["content-type"], "application/json");
            assert!(body.is_empty(), "HEAD must omit the response body");
        }
        check_retry(standalone.addr).await?;
        let mut held = Vec::new();
        for _ in 0..4 {
            held.push(hub.nodes.db.get().await?);
        }
        // Key resolution shares the pool, so exhaustion surfaces there first.
        for path in &paths {
            let (status, body) = send(hub.addr, get(path)).await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{path}");
            assert_eq!(body["code"], "key_resolver_unavailable", "{path}");
        }
        drop(held);
        db.admin
            .batch_execute(&format!(
                "ALTER TABLE {}.machines DROP COLUMN ref",
                db.schema
            ))
            .await?;
        check_retry(hub.addr).await?;
        Ok(())
    })
    .await
}

#[tokio::test]
async fn machines_api_requires_a_key() -> Result<()> {
    channel_database(async |db| {
        let hub = channel_hub(db, channel_timing()).await?;
        let standalone = channel_door(db, channel_timing(), Some(NativeRoutes::default())).await?;
        for addr in [hub.addr, standalone.addr] {
            for path in ["/api/machines", "/api/machines/malformed"] {
                let mut request = get(path);
                request.headers_mut().remove("authorization");
                request
                    .headers_mut()
                    .insert("x-gobby-user-id", Uuid::new_v4().to_string().parse()?);
                let (status, body) = send(addr, request).await;
                assert_eq!(status, StatusCode::UNAUTHORIZED);
                assert_eq!(body["code"], "missing_auth");
                assert!(body["error"].is_string());
            }
        }
        for path in ["/api/machines", "/api/machines/malformed"] {
            let (status, body) = send(standalone.addr, get(path)).await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(body["code"], "machines_unavailable");
        }
        let (status, body) = send(hub.addr, get("/api/machines")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, serde_json::json!({"machines": []}));
        let mut held = Vec::new();
        for _ in 0..4 {
            held.push(hub.nodes.db.get().await?);
        }
        // Key resolution shares the pool, so exhaustion surfaces there first.
        for path in [
            "/api/machines".to_string(),
            format!("/api/machines/{}", db.machine),
        ] {
            let (status, body) = send(hub.addr, get(&path)).await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(body["code"], "key_resolver_unavailable");
        }
        drop(held);
        db.admin
            .batch_execute(&format!(
                "ALTER TABLE {}.machines DROP COLUMN ref",
                db.schema
            ))
            .await?;
        for path in [
            "/api/machines".to_string(),
            format!("/api/machines/{}", db.machine),
        ] {
            let (status, body) = send(hub.addr, get(&path)).await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(body["code"], "machines_unavailable");
        }
        Ok(())
    })
    .await
}

#[tokio::test]
async fn channel_registers_and_replaces() -> Result<()> {
    channel_database(async |db| {
        // Count actual writes so consecutive pings cannot hide a second update
        // behind the first row read. This audit exists only in the test schema.
        db.admin
            .batch_execute(&format!(
                "ALTER TABLE {}.machines ADD COLUMN heartbeat_writes integer NOT NULL DEFAULT 0; \
             CREATE FUNCTION {}.count_heartbeat() RETURNS trigger LANGUAGE plpgsql AS \
             'BEGIN NEW.heartbeat_writes := OLD.heartbeat_writes + 1; RETURN NEW; END'; \
             CREATE TRIGGER count_heartbeat BEFORE UPDATE ON {}.machines \
             FOR EACH ROW EXECUTE FUNCTION {}.count_heartbeat()",
                db.schema, db.schema, db.schema, db.schema
            ))
            .await?;
        let timing = channel_timing();
        let hub = channel_hub(db, timing).await?;
        let mut first = open_channel(hub.addr).await?;
        hello(&mut first, "first-version").await?;
        ack(&mut first, db.machine).await?;
        // Send the suppression ping before database observations consume its interval.
        first.send(PeerMessage::Ping(vec![1].into())).await?;
        assert!(hub.nodes.registry.is_connected(db.machine));
        assert_eq!(hub.nodes.registry.connected_ids(), vec![db.machine]);
        let initial = db.row().await?;
        assert!(initial.0.is_some());
        assert_eq!(initial.1.as_deref(), Some("first-version"));
        assert!(matches!(
            timeout(TIMEOUT, first.next()).await?.unwrap()?,
            PeerMessage::Pong(_)
        ));
        assert_eq!(db.row().await?, initial);
        tokio::time::sleep_until(Instant::now() + timing.heartbeat_write).await;
        first.send(PeerMessage::Ping(vec![2].into())).await?;
        first.send(PeerMessage::Ping(vec![3].into())).await?;
        let updated = timeout(TIMEOUT, async {
            let mut poll = tokio::time::interval(Duration::from_millis(5));
            loop {
                let row = db.row().await?;
                if row.0 > initial.0 {
                    break Ok::<_, anyhow::Error>(row);
                }
                poll.tick().await;
            }
        })
        .await??;
        assert_eq!(updated.1, initial.1);
        loop {
            let frame = timeout(TIMEOUT, first.next()).await?.unwrap()?;
            if frame == PeerMessage::Pong(vec![2].into()) {
                break;
            }
            assert!(matches!(frame, PeerMessage::Pong(_)));
        }
        assert_eq!(
            timeout(TIMEOUT, first.next()).await?.unwrap()?,
            PeerMessage::Pong(vec![3].into())
        );
        assert_eq!(db.row().await?, updated);
        let writes: i32 = db
            .admin
            .query_one(
                &format!(
                    "SELECT heartbeat_writes FROM {}.machines WHERE id=$1",
                    db.schema
                ),
                &[&db.machine],
            )
            .await?
            .get(0);
        assert_eq!(writes, 2, "hello and the due ping each write exactly once");
        let first_connection = hub.nodes.registry.connection_id(db.machine).unwrap();
        let mut second = open_channel(hub.addr).await?;
        hello(&mut second, "successor").await?;
        ack(&mut second, db.machine).await?;
        close_code(&mut first, 4409).await?;
        // Force stale cleanup after replacement instead of depending on task scheduling.
        hub.nodes.registry.remove(db.machine, first_connection);
        assert!(hub.nodes.registry.is_connected(db.machine));
        assert_eq!(db.row().await?.1.as_deref(), Some("successor"));
        Ok(())
    })
    .await
}

#[tokio::test]
async fn revoked_key_closes_channel_on_heartbeat() -> Result<()> {
    channel_database(async |db| {
        // Keep real database acquisition and runtime scheduling inside D. A 200 ms
        // budget can expire before a cold connection is created on a busy runner.
        let mut timing = channel_timing();
        timing.key_recheck = Duration::from_secs(4);
        timing.recheck_deadline = Duration::from_secs(1);
        // The unproven-check peer stays silent through a tick, its D timeout,
        // and another R while proving recovery; idle must cover that sequence.
        timing.idle_timeout = Duration::from_secs(12);
        assert!(timing.recheck_deadline < timing.key_recheck * 3 / 4);
        assert!(timing.idle_timeout > timing.key_recheck * 2);
        // The first tick is the only tick within revocation + R + D.
        for pong_only in [false, true] {
            db.admin
                .batch_execute(&format!(
                    "UPDATE {}.api_keys SET revoked_at=NULL",
                    db.schema
                ))
                .await?;
            let hub = channel_hub(db, timing).await?;
            let mut peer = open_channel(hub.addr).await?;
            let upgraded = Instant::now();
            hello(&mut peer, "revocation").await?;
            ack(&mut peer, db.machine).await?;
            assert!(
                upgraded.elapsed() < timing.key_recheck / 4,
                "raw admission took {:?}, past the intended R/4 revocation",
                upgraded.elapsed()
            );
            tokio::time::sleep_until(upgraded + timing.key_recheck / 4).await;
            db.revoke().await?;
            let revoked = Instant::now();
            let mut pongs = tokio::time::interval(timing.key_recheck / 20);
            let mut sent = 0;
            let mut last_pong = revoked;
            timeout_at(
                revoked + timing.key_recheck + timing.recheck_deadline,
                async {
                    loop {
                        tokio::select! {
                            biased;
                            result = close_code(&mut peer, 4401) => break result,
                            _ = pongs.tick(), if pong_only => {
                                peer.send(PeerMessage::Pong(vec![1].into())).await?;
                                sent += 1;
                                last_pong = Instant::now();
                            },
                        }
                    }
                },
            )
            .await??;
            if pong_only {
                assert!(sent > 1, "Pongs must continue across the recheck window");
                assert!(last_pong >= upgraded + timing.key_recheck * 3 / 4);
            }
            assert!(!hub.nodes.registry.is_connected(db.machine));
        }
        db.admin
            .batch_execute(&format!(
                "UPDATE {}.api_keys SET revoked_at=NULL",
                db.schema
            ))
            .await?;
        let mut client_timing = timing;
        client_timing.heartbeat_write = timing.ping_interval * 2;
        let hub = channel_hub(db, client_timing).await?;
        // Observe the actual client's close frame while forwarding its scheduled pings.
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let observed_addr = listener.local_addr()?;
        let hub_addr = hub.addr;
        let (upgraded_tx, upgraded_rx) = tokio::sync::oneshot::channel();
        let (closed_tx, closed_rx) = tokio::sync::oneshot::channel();
        let mut observer = tokio::spawn(async move {
            let (stream, _) = listener.accept().await?;
            let mut upstream = open_channel(hub_addr).await?;
            let _ = upgraded_tx.send(Instant::now());
            let mut downstream = tokio_tungstenite::accept_async(stream).await?;
            loop {
                tokio::select! {
                    frame = downstream.next() => {
                        let frame = frame.ok_or_else(|| anyhow::anyhow!("node disconnected"))??;
                        upstream.send(frame).await?;
                    },
                    frame = upstream.next() => {
                        let frame = frame.ok_or_else(|| anyhow::anyhow!("hub disconnected"))??;
                        if let PeerMessage::Close(Some(close)) = &frame {
                            let _ = closed_tx.send((u16::from(close.code), Instant::now()));
                            downstream.send(frame).await?;
                            return Ok::<(), anyhow::Error>(());
                        }
                        downstream.send(frame).await?;
                    },
                }
            }
        });
        let home = tempfile::tempdir()?;
        let path = write_bootstrap(home.path(), &format!("http://{observed_addr}"), None, None);
        let bootstrap = parse_hub_database_bootstrap(&std::fs::read_to_string(&path)?)?.unwrap();
        let (node, _claim) = NodeServices::prepare(&bootstrap, &path, home.path())?.unwrap();
        // This observer authenticates an extra upstream connection before accepting
        // the client. Keep setup out of the short attempt budget used by the backoff
        // test; the admitted channel still uses the same R + D revocation bound.
        let mut observed_timing = timing;
        observed_timing.attempt_timeout = timing.hello_timeout;
        let mut client = tokio::spawn(channel::run_client(node, observed_timing));
        let upgraded = timeout(TIMEOUT, upgraded_rx)
            .await
            .context("node observer upgrade")??;
        tokio::select! {
            result = &mut observer => {
                result.context("observer task")?.context("observer before admission")?;
                anyhow::bail!("observer ended before admission");
            },
            result = &mut client => anyhow::bail!("node client ended before admission: {result:?}"),
            result = timeout(TIMEOUT, async {
                let mut poll = tokio::time::interval(Duration::from_millis(5));
                while !hub.nodes.registry.is_connected(db.machine) {
                    poll.tick().await;
                }
            }) => {
                result.context("node observer admission")?;
            }
        }
        db.lock_machine().await?;
        db.wait_blocked("machines").await?;
        eprintln!(
            "observed client admitted and heartbeat blocked after {:?} since upgrade; pool {:?}",
            upgraded.elapsed(),
            hub.nodes.db.status()
        );
        assert!(
            upgraded.elapsed() < timing.key_recheck / 4,
            "client setup passed the intended R/4 revocation"
        );
        tokio::time::sleep_until(upgraded + timing.key_recheck / 4).await;
        // Revocation uses a separate admin connection while the row lock persists.
        db.revoke().await?;
        let revoked = Instant::now();
        let observed_close = timeout_at(
            revoked + timing.key_recheck + timing.recheck_deadline,
            closed_rx,
        )
        .await;
        let (code, closed) = match observed_close {
            Ok(close) => close?,
            Err(error) => {
                db.admin
                    .simple_query("SELECT pg_stat_clear_snapshot()")
                    .await?;
                let activity = db
                    .admin
                    .query(
                        "SELECT state,wait_event_type,query FROM pg_stat_activity \
                     WHERE application_name='gobby-gdaemon-nodes-test'",
                        &[],
                    )
                    .await?
                    .into_iter()
                    .map(|row| {
                        (
                            row.get::<_, Option<String>>(0),
                            row.get::<_, Option<String>>(1),
                            row.get::<_, Option<String>>(2),
                        )
                    })
                    .collect::<Vec<_>>();
                anyhow::bail!(
                    "observing node client revoked close: {error}; \
                    connection={:?}; pool={:?}; observer_finished={}; activity={activity:?}",
                    hub.nodes.registry.connection_id(db.machine),
                    hub.nodes.db.status(),
                    observer.is_finished()
                );
            }
        };
        assert_eq!(code, 4401);
        assert!(closed <= revoked + timing.key_recheck + timing.recheck_deadline);
        timeout_at(
            revoked + timing.key_recheck + timing.recheck_deadline,
            async {
                let mut poll = tokio::time::interval(Duration::from_millis(5));
                while hub.nodes.registry.connection_id(db.machine).is_some() {
                    poll.tick().await;
                }
            },
        )
        .await
        .context("removing revoked node client from registry")?;
        client.abort();
        let _ = client.await;
        observer.await??;
        db.unlock().await?;
        assert!(!hub.nodes.registry.is_connected(db.machine));
        // A timed-out key lookup is unproven and must keep an admitted channel.
        db.admin
            .batch_execute(&format!(
                "UPDATE {}.api_keys SET revoked_at=NULL",
                db.schema
            ))
            .await?;
        let mut peer = open_channel(hub.addr).await?;
        hello(&mut peer, "unproven").await?;
        ack(&mut peer, db.machine).await?;
        db.lock_keys().await?;
        db.wait_blocked("api_keys").await?;
        tokio::time::sleep_until(
            Instant::now() + timing.recheck_deadline + Duration::from_millis(30),
        )
        .await;
        assert!(hub.nodes.registry.is_connected(db.machine));
        db.unlock().await?;
        tokio::time::sleep_until(Instant::now() + timing.key_recheck).await;
        assert!(hub.nodes.registry.is_connected(db.machine));
        // A late proof of revocation shares the remaining tick budget with close.
        db.revoke().await?;
        db.lock_keys().await?;
        let registry = Arc::new(Registry::default());
        let (id, _close, _commands) = registry.register(db.machine);
        assert!(registry.mark_live(db.machine, id));
        let pool = db.pool()?;
        warm_channel_pool(&pool).await?;
        let tick_start = Instant::now();
        let deadline = tick_start + timing.recheck_deadline;
        let reg = registry.clone();
        let machine = db.machine;
        let key = db.key_id;
        let tick = tokio::spawn(async move {
            let mut sink = Box::pin(futures_util::sink::unfold(
                (),
                |(), _: axum::extract::ws::Message| {
                    std::future::pending::<Result<(), Infallible>>()
                },
            ));
            channel::key_tick(&mut sink, &pool, &reg, machine, id, key, deadline).await
        });
        tokio::time::sleep_until(tick_start + timing.recheck_deadline / 2).await;
        db.unlock().await?;
        timeout_at(deadline, async {
            let mut poll = tokio::time::interval(Duration::from_millis(2));
            while registry.connection_id(machine).is_some() {
                poll.tick().await;
            }
        })
        .await
        .context("late revocation proof must remove registry before shared deadline")?;
        assert!(!registry.is_connected(machine));
        assert!(tick.await?);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn silent_or_malformed_channel_is_closed() -> Result<()> {
    channel_database(async |db| {
        let mut timing = channel_timing();
        timing.idle_timeout = Duration::from_millis(200);
        let hub = channel_hub(db, timing).await?;
        for invalid in [
            serde_json::json!({"type":"nope"}),
            serde_json::json!({"type":"hello","node_version":"v","platform":"x".repeat(65)}),
        ] {
            let mut peer = open_channel(hub.addr).await?;
            peer.send(PeerMessage::Text(invalid.to_string().into()))
                .await?;
            close_code(&mut peer, 1008).await?;
            assert!(!hub.nodes.registry.is_connected(db.machine));
        }
        let mut peer = open_channel(hub.addr).await?;
        hello(&mut peer, "idle").await?;
        ack(&mut peer, db.machine).await?;
        close_code(&mut peer, 4408).await?;
        assert!(hub.nodes.registry.connection_id(db.machine).is_none());
        Ok(())
    })
    .await
}

#[tokio::test]
async fn malformed_node_reply_warning_omits_the_rejected_value() -> Result<()> {
    const MARKER: &str = "synthetic-node-secret-marker";
    channel_database(async |db| {
        let file = tempfile::NamedTempFile::new()?;
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(std::sync::Mutex::new(file.reopen()?))
            .finish();
        let _logs = tracing::subscriber::set_default(subscriber);
        let hub = channel_hub(db, channel_timing()).await?;
        let mut peer = open_channel(hub.addr).await?;
        hello(&mut peer, "reply fixture").await?;
        ack(&mut peer, db.machine).await?;

        let malformed = serde_json::json!({
            "type": "reply",
            "v": 7,
            "request_id": "fixture-request",
            "ok": false,
            "error": {"code": "fixture", "message": "fixture", "stage": MARKER},
        });
        peer.send(PeerMessage::Text(malformed.to_string().into()))
            .await?;
        peer.send(PeerMessage::Ping(Bytes::from_static(b"after-reply")))
            .await?;
        let pong = tokio::time::timeout(TIMEOUT, peer.next())
            .await?
            .context("node channel closed before pong")??;
        assert!(matches!(pong, PeerMessage::Pong(payload) if payload == b"after-reply"[..]));

        let log = std::fs::read_to_string(file.path())?;
        assert!(log.contains("dropping malformed node reply"));
        assert!(
            !log.contains(MARKER),
            "node warning included the rejected value"
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn node_key_recheck_warning_omits_the_hub_endpoint() -> Result<()> {
    use gobby_core::postgres_pool::{Pool, PoolSettings};
    use tracing::instrument::WithSubscriber;

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let pool = Pool::build(
        &format!("postgresql://fixture@{address}/fixture?sslmode=disable"),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-node-warning-fixture".into(),
            acquire_timeout: Duration::from_secs(2),
        },
    )?;
    let file = tempfile::NamedTempFile::new()?;
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(std::sync::Mutex::new(file.reopen()?))
        .finish();
    let close_connection = async move {
        let (stream, _) = timeout(TIMEOUT, listener.accept()).await??;
        drop(stream);
        Ok::<_, anyhow::Error>(())
    };
    let mut sink = futures_util::sink::drain();
    let registry = Registry::default();
    let check = channel::key_tick(
        &mut sink,
        &pool,
        &registry,
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Instant::now() + TIMEOUT,
    );
    let (closed, peer) = tokio::join!(check.with_subscriber(subscriber), close_connection);
    peer?;
    assert!(!closed, "an unproven recheck must leave the channel open");
    let log = std::fs::read_to_string(file.path())?;
    assert!(log.contains("node channel key recheck unproven"));
    assert!(
        !log.contains(&address.to_string()),
        "node key recheck warning included the hub endpoint"
    );
    assert!(log.contains("error_class=pool"));
    Ok(())
}

#[tokio::test]
async fn node_tls_name_warning_omits_the_certificate_name() -> Result<()> {
    use tracing::instrument::WithSubscriber;

    const CERTIFICATE_NAME: &str = "synthetic-channel-name.invalid";
    let cert = rcgen::generate_simple_self_signed(vec![CERTIFICATE_NAME.to_owned()])?;
    let cert_pem = cert.cert.pem();
    let key_pem = cert.key_pair.serialize_pem();
    let server =
        gobby_daemon::front_door::tls::server_config(cert_pem.as_bytes(), key_pem.as_bytes())?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let origin = format!("https://{}", listener.local_addr()?);
    let home = tempfile::tempdir()?;
    let anchor = home.path().join("fixture.crt");
    std::fs::write(&anchor, cert_pem)?;
    let path = write_bootstrap(home.path(), &origin, Some(&anchor), None);
    let bootstrap = parse_hub_database_bootstrap(&std::fs::read_to_string(&path)?)?
        .context("test node bootstrap")?;
    let (node, _claim) =
        NodeServices::prepare(&bootstrap, &path, home.path())?.context("test node services")?;
    let file = tempfile::NamedTempFile::new()?;
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(std::sync::Mutex::new(file.reopen()?))
        .finish();
    let observe_retry = async {
        let (stream, _) = listener.accept().await?;
        let acceptor = TlsAcceptor::from(Arc::new(server));
        let refusal = acceptor.accept(stream).await;
        assert!(
            refusal.is_err(),
            "node accepted a certificate for a different name"
        );
        let (_retry, _) = listener.accept().await?;
        Ok::<_, anyhow::Error>(())
    };
    tokio::select! {
        () = channel::run_client(node, channel_timing()).with_subscriber(subscriber) => {
            anyhow::bail!("node client stopped before retrying");
        }
        observed = timeout(TIMEOUT, observe_retry) => observed??,
    }
    let log = std::fs::read_to_string(file.path())?;
    assert!(log.contains("node channel connection failed; retrying with backoff"));
    assert!(
        !log.contains(CERTIFICATE_NAME),
        "node connection warning included the peer certificate name"
    );
    assert!(log.contains("error_class=tls_name"));
    Ok(())
}

#[tokio::test]
async fn node_channel_reconnects_with_backoff() -> Result<()> {
    let mut timing = channel_timing();
    timing.backoff_start = Duration::from_millis(100);
    timing.backoff_max = Duration::from_millis(400);
    timing.idle_timeout = Duration::from_millis(240);
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let origin = format!("http://{}", listener.local_addr()?);
    let home = tempfile::tempdir()?;
    let path = write_bootstrap(home.path(), &origin, None, None);
    let bootstrap = parse_hub_database_bootstrap(&std::fs::read_to_string(&path)?)?.unwrap();
    let (node, _claim) = NodeServices::prepare(&bootstrap, &path, home.path())?.unwrap();
    let (sent, mut events) = mpsc::unbounded_channel();
    let server = tokio::spawn(async move {
        let (hold, _) = tokio::sync::watch::channel(());
        for attempt in 0..8 {
            let (mut stream, _) = listener.accept().await.expect("scripted peer accept");
            let at = Instant::now();
            let (head, rest) = read_head(&mut stream).await;
            assert!(rest.is_empty());
            sent.send((attempt, at, head.clone()))
                .expect("attempt event");
            if attempt < 4 {
                stream
                    .write_all(
                        b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await
                    .expect("refuse");
            } else if attempt == 5 {
                // The upgraded request was read but this peer never answers it.
                let mut release = hold.subscribe();
                tokio::spawn(async move {
                    let _ = release.changed().await;
                    drop(stream);
                });
            } else {
                let request_key = head
                    .lines()
                    .find_map(|line| {
                        line.split_once(':')
                            .filter(|(k, _)| k.eq_ignore_ascii_case("sec-websocket-key"))
                            .map(|(_, v)| v.trim())
                    })
                    .expect("WebSocket key");
                let accept = tokio_tungstenite::tungstenite::handshake::derive_accept_key(
                    request_key.as_bytes(),
                );
                stream
                    .write_all(
                        format!(
                            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\
                     Connection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
                        )
                        .as_bytes(),
                    )
                    .await
                    .expect("upgrade");
                let mut socket = WebSocketStream::from_raw_socket(
                    stream,
                    tokio_tungstenite::tungstenite::protocol::Role::Server,
                    None,
                )
                .await;
                let hello = socket
                    .next()
                    .await
                    .expect("hello")
                    .expect("hello transport");
                let hello: serde_json::Value =
                    serde_json::from_str(hello.to_text().expect("hello text")).expect("hello JSON");
                assert_eq!(hello["type"], "hello");
                assert_eq!(hello["node_version"], env!("CARGO_PKG_VERSION"));
                assert_eq!(
                    hello["platform"],
                    format!("{}/{}", std::env::consts::OS, std::env::consts::ARCH)
                );
                socket
                    .send(PeerMessage::Text(
                        serde_json::json!({"type":"ack","machine_id":Uuid::new_v4().to_string()})
                            .to_string()
                            .into(),
                    ))
                    .await
                    .expect("ack");
                if attempt == 4 {
                    assert!(matches!(
                        socket.next().await.unwrap().unwrap(),
                        PeerMessage::Ping(_)
                    ));
                    socket
                        .send(PeerMessage::Close(None))
                        .await
                        .expect("close after ping");
                } else {
                    let mut release = hold.subscribe();
                    tokio::spawn(async move {
                        let _ = release.changed().await;
                        drop(socket);
                    });
                }
            }
        }
    });
    let mut client = tokio::spawn(channel::run_client(node, timing));
    let mut attempts = Vec::new();
    for index in 0..8 {
        let event = tokio::select! {
            result = &mut client => { panic!("node client returned before connecting: {result:?}"); },
            event = timeout(TIMEOUT, events.recv()) => event?.expect("connection event"),
        };
        assert_eq!(event.0, index);
        if index == 4 {
            // The following attempt must reload the rotated key.
            std::fs::write(
                &path,
                std::fs::read_to_string(&path)?.replace(KEY, "gobby_rotated_key"),
            )?;
        }
        if index >= 5 {
            assert!(event.2.contains("Bearer gobby_rotated_key"));
        }
        attempts.push(event.1);
    }
    for (index, delay) in [
        timing.backoff_start,
        timing.backoff_start * 2,
        timing.backoff_max,
        timing.backoff_max,
    ]
    .iter()
    .enumerate()
    {
        let elapsed = attempts[index + 1] - attempts[index];
        // Accept-to-accept gaps include handshake and scheduler work under load.
        // The first upper bound stays below the ceiling to reject jumping to it.
        assert!(
            elapsed >= *delay && elapsed < *delay + Duration::from_millis(200),
            "backoff {index}: {elapsed:?}"
        );
    }
    assert!(
        attempts[5] - attempts[4] < timing.backoff_max,
        "ack must reset backoff"
    );
    assert!(attempts[6] - attempts[5] >= timing.attempt_timeout);
    assert!(attempts[6] - attempts[5] < timing.attempt_timeout + timing.backoff_max);
    assert!(attempts[7] - attempts[6] >= timing.idle_timeout);
    assert!(attempts[7] - attempts[6] < timing.idle_timeout + timing.backoff_max);
    // Complete the final hello/ack before stopping the client.
    server.await?;
    client.abort();
    let _ = client.await;
    Ok(())
}

#[tokio::test]
async fn channel_requires_a_key_on_a_hub() -> Result<()> {
    channel_database(async |db| {
        let timing = channel_timing();
        let hub = channel_hub(db, timing).await?;
        let mut forged = get("/api/nodes/channel");
        forged.headers_mut().remove("authorization");
        forged
            .headers_mut()
            .insert("connection", "Upgrade".parse()?);
        forged.headers_mut().insert("upgrade", "websocket".parse()?);
        forged
            .headers_mut()
            .insert("sec-websocket-version", "13".parse()?);
        let nonce = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, [0_u8; 16]);
        forged
            .headers_mut()
            .insert("sec-websocket-key", nonce.parse()?);
        forged
            .headers_mut()
            .insert("x-gobby-machine-id", db.machine.to_string().parse()?);
        forged
            .headers_mut()
            .insert("x-gobby-key-id", db.key_id.to_string().parse()?);
        assert_eq!(send(hub.addr, forged).await.0, StatusCode::UNAUTHORIZED);
        // Standalone forwards the same path rather than mounting node routes.
        let backend = TcpListener::bind("127.0.0.1:0").await?;
        let target = backend.local_addr()?;
        let backend_task = tokio::spawn(async move {
            let (mut stream, _) = backend.accept().await.expect("standalone backend");
            let (head, _) = read_head(&mut stream).await;
            assert!(head.starts_with("GET /api/nodes/channel"));
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 14\r\n\
                  Connection: close\r\n\r\n{\"proxy\":true}",
                )
                .await
                .expect("backend response");
        });
        let auth = Arc::new(AuthState::new(
            "test-secret".into(),
            Some(Arc::new(PostgresKeyResolver::new(db.pool()?))),
            hub._home.path().join("bootstrap.yaml"),
        )?);
        let state = FrontDoorState::new(target, BackendState::Down, auth);
        let table = RouteTable::new(FAMILIES, &Default::default(), &state);
        let listen = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listen.local_addr()?;
        let standalone = tokio::spawn(serve_doors(
            vec![(listen, FrontDoor::new(state, table))],
            None,
            gobby_daemon::heartbeat::HeartbeatHost::new(),
            std::future::pending(),
        ));
        let (status, body) = send(addr, get("/api/nodes/channel")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["proxy"], true);
        standalone.abort();
        let _ = standalone.await;
        backend_task.await?;
        // Revoked during hello admission: no ack, no live publication.
        let mut peer = open_channel(hub.addr).await?;
        db.revoke().await?;
        hello(&mut peer, "revoked-before-hello").await?;
        close_code(&mut peer, 4401).await?;
        assert!(hub.nodes.registry.connection_id(db.machine).is_none());
        db.admin
            .batch_execute(&format!(
                "UPDATE {}.api_keys SET revoked_at=NULL",
                db.schema
            ))
            .await?;
        let mut peer = open_channel(hub.addr).await?;
        db.lock_machine().await?;
        hello(&mut peer, "revoked-during-write").await?;
        db.wait_blocked("machines").await?;
        db.revoke().await?;
        db.unlock().await?;
        close_code(&mut peer, 4401).await?;
        assert!(!hub.nodes.registry.is_connected(db.machine));
        // Reset the transport while the pre-ack check is blocked.
        db.admin
            .batch_execute(&format!(
                "UPDATE {}.api_keys SET revoked_at=NULL",
                db.schema
            ))
            .await?;
        let mut peer = open_channel(hub.addr).await?;
        db.lock_keys().await?;
        hello(&mut peer, "reset-before-ack").await?;
        db.wait_blocked("api_keys").await?;
        assert!(!hub.nodes.registry.is_connected(db.machine));
        use std::os::fd::AsRawFd;
        let linger = libc::linger {
            l_onoff: 1,
            l_linger: 0,
        };
        // SAFETY: the live socket fd and correctly sized linger value stay valid for this call.
        assert_eq!(
            unsafe {
                libc::setsockopt(
                    peer.get_mut().as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_LINGER,
                    (&linger as *const libc::linger).cast(),
                    std::mem::size_of_val(&linger) as libc::socklen_t,
                )
            },
            0
        );
        drop(peer);
        db.unlock().await?;
        timeout(TIMEOUT, async {
            let mut poll = tokio::time::interval(Duration::from_millis(5));
            while hub.nodes.registry.connection_id(db.machine).is_some() {
                poll.tick().await;
            }
        })
        .await?;
        assert!(!hub.nodes.registry.is_connected(db.machine));
        // Synthetic sinks prove publication and deadline ordering independent of TCP buffers.
        let registry = Registry::default();
        let (old, mut close, _old_commands) = registry.register(db.machine);
        let (next, _next_close, _commands) = registry.register(db.machine);
        assert!(!registry.mark_live(db.machine, old));
        assert!(!registry.is_connected(db.machine));
        let sends = Arc::new(AtomicUsize::new(0));
        let count = sends.clone();
        let mut sink = Box::pin(futures_util::sink::unfold(
            (),
            move |(), _: axum::extract::ws::Message| {
                count.fetch_add(1, Ordering::SeqCst);
                async { Ok::<_, Infallible>(()) }
            },
        ));
        assert_eq!(
            channel::send_ack(
                &mut sink,
                &registry,
                db.machine,
                old,
                &mut close,
                Instant::now() + timing.recheck_deadline
            )
            .await,
            AckOutcome::Close(4409)
        );
        assert_eq!(sends.load(Ordering::SeqCst), 0);
        assert_eq!(registry.connection_id(db.machine), Some(next));
        assert!(!registry.is_connected(db.machine));
        let (id, mut close, _commands) = registry.register(db.machine);
        let mut pending = Box::pin(futures_util::sink::unfold(
            (),
            |(), _: axum::extract::ws::Message| std::future::pending::<Result<(), Infallible>>(),
        ));
        let deadline = Instant::now() + Duration::from_millis(60);
        assert_eq!(
            channel::send_ack(
                &mut pending,
                &registry,
                db.machine,
                id,
                &mut close,
                deadline
            )
            .await,
            AckOutcome::Drop
        );
        assert!(registry.connection_id(db.machine).is_none());
        assert!(!registry.is_connected(db.machine));
        let (id, mut close, _commands) = registry.register(db.machine);
        let mut sink = Box::pin(futures_util::sink::unfold(
            (),
            |(), message: axum::extract::ws::Message| {
                assert!(!registry.is_connected(db.machine));
                assert!(matches!(message, axum::extract::ws::Message::Text(_)));
                async { Ok::<_, Infallible>(()) }
            },
        ));
        assert_eq!(
            channel::send_ack(
                &mut sink,
                &registry,
                db.machine,
                id,
                &mut close,
                Instant::now() + timing.recheck_deadline
            )
            .await,
            AckOutcome::Live
        );
        assert!(registry.is_connected(db.machine));
        Ok(())
    })
    .await
}

#[tokio::test]
async fn replaced_channel_cannot_overwrite_successor_bookkeeping() -> Result<()> {
    channel_database(async |db| {
        let mut timing = channel_timing();
        timing.recheck_deadline = Duration::from_secs(2);
        let hub = channel_hub(db, timing).await?;
        let mut first = open_channel(hub.addr).await?;
        let mut second = open_channel(hub.addr).await?;
        db.lock_machine().await?;
        hello(&mut first, "old").await?;
        let old = wait_registered(&hub.nodes, db.machine).await?;
        db.wait_blocked("machines").await?;
        hello(&mut second, "new").await?;
        close_code(&mut first, 4409).await?;
        assert!(!hub.nodes.registry.is_connected(db.machine));
        assert!(
            timeout(Duration::from_millis(60), second.next())
                .await
                .is_err(),
            "successor ack must wait for the lifetime gate"
        );
        db.unlock().await?;
        ack(&mut second, db.machine).await?;
        assert!(hub.nodes.registry.is_connected(db.machine));
        let current = hub
            .nodes
            .registry
            .connection_id(db.machine)
            .expect("successor ID");
        assert_ne!(old, current);
        assert_eq!(db.row().await?.1.as_deref(), Some("new"));
        let pool = db.pool()?;
        let machine = db.machine.to_string();
        let outcome = hub
            .nodes
            .registry
            .persist(db.machine, old, async {
                let client = pool.get().await?;
                client
                    .execute(
                        "UPDATE machines SET node_version='stale' WHERE id=$1::text::uuid",
                        &[&machine],
                    )
                    .await?;
                Ok::<_, anyhow::Error>(())
            })
            .await;
        assert!(matches!(outcome, PersistOutcome::Skipped));
        assert_eq!(db.row().await?.1.as_deref(), Some("new"));
        // Pre-ack key lookup is cancellable when a newer hello registers.
        let mut first = open_channel(hub.addr).await?;
        let mut second = open_channel(hub.addr).await?;
        db.lock_keys().await?;
        hello(&mut first, "pre-ack-old").await?;
        db.wait_blocked("api_keys").await?;
        hello(&mut second, "pre-ack-new").await?;
        close_code(&mut first, 4409).await?;
        assert!(!hub.nodes.registry.is_connected(db.machine));
        assert!(
            timeout(Duration::from_millis(60), second.next())
                .await
                .is_err()
        );
        db.unlock().await?;
        ack(&mut second, db.machine).await?;
        assert!(hub.nodes.registry.is_connected(db.machine));
        assert_eq!(db.row().await?.1.as_deref(), Some("pre-ack-new"));
        Ok(())
    })
    .await
}

const FENCED_DEPLOYMENT: &str = "0123456789abcdef";

/// A channel hub whose serve pool is bound to epoch 1. Every ping is due a heartbeat.
async fn fenced_hub(db: &ChannelDb) -> Result<ChannelHub> {
    db.admin
        .batch_execute(&format!(
            "CREATE TABLE {0}.deployment_runtime (deployment_token text PRIMARY KEY, \
             fencing_epoch bigint NOT NULL); \
             GRANT SELECT ON {0}.deployment_runtime TO gobby_daemon_runtime; \
             INSERT INTO {0}.deployment_runtime VALUES ('{FENCED_DEPLOYMENT}', 1)",
            db.schema
        ))
        .await?;
    let mut timing = channel_timing();
    timing.heartbeat_write = Duration::ZERO;
    let hub = channel_hub(db, timing).await?;
    hub.nodes
        .db
        .rebind_fence(WriteFence::new(FENCED_DEPLOYMENT, 1));
    Ok(hub)
}

/// Replaces epoch 1 with a second lifetime's and binds the serve pool to it.
async fn admit_second_lifetime(db: &ChannelDb, nodes: &HubNodes) -> Result<()> {
    db.admin
        .batch_execute(&format!(
            "UPDATE {}.deployment_runtime SET fencing_epoch = 2",
            db.schema
        ))
        .await?;
    nodes.db.rebind_fence(WriteFence::new(FENCED_DEPLOYMENT, 2));
    Ok(())
}

#[tokio::test]
async fn a_ping_queued_across_a_rebind_writes_nothing_and_the_next_ping_writes() -> Result<()> {
    channel_database(async |db| {
        let hub = fenced_hub(db).await?;
        let registry = &hub.nodes.registry;
        let mut peer = open_channel(hub.addr).await?;
        hello(&mut peer, "survivor").await?;
        ack(&mut peer, db.machine).await?;
        let admitted = db.row().await?;
        let connection = registry.connection_id(db.machine).context("connection")?;

        // The machine's gate is held here, so the ping's heartbeat waits on it.
        let held = registry
            .persist(db.machine, connection, async {
                peer.send(PeerMessage::Ping(vec![1].into())).await?;
                let pong = timeout(TIMEOUT, peer.next()).await?.context("pong")??;
                assert_eq!(pong, PeerMessage::Pong(vec![1].into()));
                admit_second_lifetime(db, &hub.nodes).await
            })
            .await;
        assert!(matches!(held, PersistOutcome::Written(Ok(()))), "{held:?}");
        // The gate is fair, so this read runs after the waiting heartbeat.
        let PersistOutcome::Written(after) = registry
            .persist(db.machine, connection, async { db.row().await })
            .await
        else {
            anyhow::bail!("the channel did not survive the rebind");
        };
        assert_eq!(after?, admitted, "a queued ping wrote under the next epoch");

        peer.send(PeerMessage::Ping(vec![2].into())).await?;
        timeout(TIMEOUT, async {
            let mut poll = tokio::time::interval(Duration::from_millis(5));
            while db.row().await?.0 <= admitted.0 {
                poll.tick().await;
            }
            anyhow::Ok(())
        })
        .await
        .context("a fresh ping on the surviving channel never wrote")??;
        Ok(())
    })
    .await
}

#[tokio::test]
async fn a_hello_queued_across_a_rebind_is_refused() -> Result<()> {
    channel_database(async |db| {
        let hub = fenced_hub(db).await?;
        let registry = &hub.nodes.registry;
        let mut first = open_channel(hub.addr).await?;
        hello(&mut first, "first").await?;
        ack(&mut first, db.machine).await?;
        let admitted = db.row().await?;
        let connection = registry.connection_id(db.machine).context("connection")?;

        let mut second = open_channel(hub.addr).await?;
        let held = registry
            .persist(db.machine, connection, async {
                hello(&mut second, "second").await?;
                // The second channel registers as it queues its first heartbeat.
                timeout(TIMEOUT, async {
                    let mut poll = tokio::time::interval(Duration::from_millis(5));
                    while registry.connection_id(db.machine) == Some(connection) {
                        poll.tick().await;
                    }
                })
                .await?;
                admit_second_lifetime(db, &hub.nodes).await
            })
            .await;
        assert!(matches!(held, PersistOutcome::Written(Ok(()))), "{held:?}");
        close_code(&mut second, 1011).await?;
        assert_eq!(db.row().await?, admitted);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn hub_connect_deadline_is_bounded() {
    let result = timeout(
        Duration::from_millis(100),
        gobby_daemon::front_door::relay::connect_with_timeout(
            Duration::from_millis(20),
            std::future::pending::<std::io::Result<TcpStream>>(),
        ),
    )
    .await;
    assert!(
        result.is_ok(),
        "hub dial must finish within its connect deadline"
    );
    assert_eq!(
        result.unwrap().unwrap_err().kind(),
        std::io::ErrorKind::TimedOut
    );
}
