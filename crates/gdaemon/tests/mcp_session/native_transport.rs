//! Workerless Streamable HTTP through the existing authenticated MCP route.
use super::*;
use gobby_daemon::mcp::session::IDLE_EXPIRY;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

const REQUEST_DEADLINE: Duration = Duration::from_secs(5);

#[derive(Default)]
struct StandingKey {
    revoked: AtomicBool,
    unreadable_after: AtomicUsize,
    checks: AtomicUsize,
}

impl StandingKey {
    fn allow_admission_then_pause_proofs(&self) {
        let next_admission = self.checks.load(Ordering::SeqCst) + 1;
        self.unreadable_after
            .store(next_admission, Ordering::SeqCst);
    }
}

impl KeyResolver for StandingKey {
    fn resolve<'a>(&'a self, _hash: &'a str) -> ResolveFuture<'a> {
        Box::pin(async {
            let check = self.checks.fetch_add(1, Ordering::SeqCst) + 1;
            let unreadable_after = self.unreadable_after.load(Ordering::SeqCst);
            if unreadable_after > 0 && check > unreadable_after {
                anyhow::bail!("the fixture credential store is temporarily unreadable");
            }
            let authorized = !self.revoked.load(Ordering::SeqCst);
            Ok(authorized.then(|| key_identity("key-1")))
        })
    }
}

async fn answer(door: &FrontDoor, request: Request<Body>) -> Response<Body> {
    let peer = PEER.parse().expect("a fixture peer");
    tokio::time::timeout(REQUEST_DEADLINE, door.handle(request, peer, false))
        .await
        .expect("the front door responds")
}

async fn body(response: Response<Body>) -> String {
    let collected = tokio::time::timeout(REQUEST_DEADLINE, response.into_body().collect())
        .await
        .expect("the finite response ends")
        .expect("the response body is readable");
    String::from_utf8(collected.to_bytes().to_vec()).expect("the response is UTF-8")
}

fn result_event(body: &str) -> Value {
    let event = body.lines().find_map(|line| line.strip_prefix("event: "));
    assert_eq!(event, Some("message"));
    let data = body
        .lines()
        .find_map(|line| line.strip_prefix("data: "))
        .expect("the response frame has data");
    serde_json::from_str(data).expect("the response frame is JSON")
}

fn recorded_response(name: &str) -> Value {
    let document = match name {
        "initialize" => include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/contracts/v3/gateway_mcp_initialize.json"
        )),
        "tools/list" => include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/contracts/v3/gateway_mcp_tools_list.json"
        )),
        "get without id" => include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/contracts/v3/gateway_mcp_get_no_session.json"
        )),
        "delete without id" => include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/contracts/v3/gateway_mcp_delete_no_session.json"
        )),
        _ => panic!("fixture must name a recorded response"),
    };
    let corpus: Value = serde_json::from_str(document).expect("valid parity corpus document");
    corpus["response"].clone()
}

async fn open_transport(door: &FrontDoor, credential: &[(&str, &str)]) -> (String, Value) {
    initialize_transport(door, credential, PROTOCOL, PROTOCOL).await
}

async fn initialize_transport(
    door: &FrontDoor,
    credential: &[(&str, &str)],
    offered_version: &str,
    expected_version: &str,
) -> (String, Value) {
    let offered = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": offered_version,
            "capabilities": {},
            "clientInfo": {"name": "native-transport-test", "version": "1"},
        },
    });
    let response = answer(door, request(Method::POST, credential, Some(&offered))).await;
    let recorded = recorded_response("initialize");
    assert_eq!(
        u64::from(response.status().as_u16()),
        recorded["status"].as_u64().expect("status"),
        "workerless initialize"
    );
    let content_type = header_text(response.headers(), "content-type").expect("content type");
    assert_eq!(
        Some(content_type.as_str()),
        recorded["headers"]["content-type"].as_str()
    );
    assert_eq!(
        header_text(response.headers(), "cache-control").as_deref(),
        recorded["headers"]["cache-control"].as_str()
    );
    let id = header_text(response.headers(), "mcp-session-id").expect("an issued transport id");
    let message = result_event(&body(response).await);
    assert_eq!(message["id"], 1);
    assert_eq!(message["result"]["protocolVersion"], expected_version);
    let expected = result_event(recorded["body"].as_str().expect("recorded frame"));
    assert_eq!(
        message["result"]["capabilities"],
        expected["result"]["capabilities"]
    );
    assert_eq!(
        message["result"]["serverInfo"]["name"],
        expected["result"]["serverInfo"]["name"]
    );
    (id, message)
}

#[tokio::test]
async fn native_transport_negotiates_the_latest_handshake_version_for_an_unknown_offer() {
    let doors = Doors::native_transport().await;
    let door = doors.door(GatewayMount::Native, Arc::new(FixedKey("key-1")));
    let key = bearer_key();
    initialize_transport(
        &door,
        &[("authorization", &key)],
        "1999-01-01",
        "2025-11-25",
    )
    .await;
    assert_eq!(doors.take_received(), 0);
}

#[tokio::test]
async fn native_transport_reuses_the_corpus_missing_id_contract() {
    let doors = Doors::native_transport().await;
    let door = doors.door(GatewayMount::Native, Arc::new(FixedKey("key-1")));
    let key = bearer_key();
    for (method, corpus_name) in [
        (Method::GET, "get without id"),
        (Method::DELETE, "delete without id"),
    ] {
        let mut request = request(method.clone(), &[("authorization", &key)], None);
        if method == Method::GET {
            request
                .headers_mut()
                .insert("accept", HeaderValue::from_static("text/event-stream"));
        }
        let response = answer(&door, request).await;
        let recorded = recorded_response(corpus_name);
        assert_eq!(
            u64::from(response.status().as_u16()),
            recorded["status"].as_u64().expect("status")
        );
        assert_eq!(
            serde_json::from_str::<Value>(&body(response).await).expect("JSON-RPC error"),
            recorded["body"]
        );
    }
    assert_eq!(doors.take_received(), 0);
}

fn transport_request(
    method: Method,
    authorization: &str,
    id: &str,
    payload: Option<&Value>,
) -> Request<Body> {
    let mut request = request(
        method.clone(),
        &[
            ("authorization", authorization),
            ("mcp-session-id", id),
            ("mcp-protocol-version", PROTOCOL),
        ],
        payload,
    );
    if method == Method::GET {
        request
            .headers_mut()
            .insert("accept", HeaderValue::from_static("text/event-stream"));
    }
    request
}

fn ping_request() -> Value {
    json!({"jsonrpc": "2.0", "id": 2, "method": "ping"})
}

#[tokio::test]
async fn native_transport_refuses_invalid_open_headers_without_issuing_a_session() {
    let doors = Doors::native_transport().await;
    let door = doors.door(GatewayMount::Native, Arc::new(FixedKey("key-1")));
    let key = bearer_key();
    let initialize = initialize();
    for (header, replacement, status) in [
        ("accept", None, StatusCode::NOT_ACCEPTABLE),
        (
            "accept",
            Some("application/json"),
            StatusCode::NOT_ACCEPTABLE,
        ),
        ("content-type", None, StatusCode::BAD_REQUEST),
        ("content-type", Some("text/plain"), StatusCode::BAD_REQUEST),
    ] {
        let mut malformed = request(Method::POST, &[("authorization", &key)], Some(&initialize));
        malformed.headers_mut().remove(header);
        if let Some(replacement) = replacement {
            malformed
                .headers_mut()
                .insert(header, HeaderValue::from_static(replacement));
        }
        let response = answer(&door, malformed).await;
        assert_eq!(response.status(), status, "{header}={replacement:?}");
        assert!(response.headers().get("mcp-session-id").is_none());
        if header == "content-type" {
            assert!(response.headers().get("content-type").is_none());
            assert_eq!(body(response).await, "Invalid Content-Type header");
        } else {
            assert_eq!(response.headers()["content-type"], "application/json");
            let error: Value = serde_json::from_str(&body(response).await).expect("JSON-RPC error");
            assert_eq!(
                error,
                json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": {
                        "code": -32600,
                        "message": "Not Acceptable: Client must accept both application/json and text/event-stream"
                    }
                })
            );
        }
    }
    assert!(doors.sessions().is_empty());
    assert_eq!(doors.take_received(), 0);
}

#[tokio::test]
async fn native_transport_failed_posts_issue_no_id() {
    let doors = Doors::native_transport().await;
    let door = doors.door(GatewayMount::Native, Arc::new(FixedKey("key-1")));
    let key = bearer_key();
    let mut malformed = request(
        Method::POST,
        &[("authorization", &key)],
        Some(&initialize()),
    );
    *malformed.body_mut() = Body::from("{");
    malformed
        .headers_mut()
        .insert("content-length", HeaderValue::from_static("1"));
    let missing = request(
        Method::POST,
        &[("authorization", &key)],
        Some(&ping_request()),
    );
    for (request, code) in [(malformed, -32700), (missing, -32600)] {
        let response = answer(&door, request).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(response.headers().get("mcp-session-id").is_none());
        assert_eq!(response.headers()["content-type"], "application/json");
        let message: Value = serde_json::from_str(&body(response).await).expect("JSON-RPC error");
        assert_eq!(message["jsonrpc"], "2.0");
        assert_eq!(message.get("id"), Some(&Value::Null));
        assert_eq!(message["error"]["code"], code);
        if code == -32600 {
            assert_eq!(
                message["error"]["message"],
                "Bad Request: Missing session ID"
            );
        }
    }
    assert!(doors.sessions().is_empty());
    assert_eq!(doors.take_received(), 0);
}

#[tokio::test]
async fn native_transport_accepts_a_wildcard_on_open() {
    let doors = Doors::native_transport().await;
    let door = doors.door(GatewayMount::Native, Arc::new(FixedKey("key-1")));
    let key = bearer_key();
    let mut open = request(
        Method::POST,
        &[("authorization", &key)],
        Some(&initialize()),
    );
    open.headers_mut()
        .insert("accept", HeaderValue::from_static("*/*"));
    let response = answer(&door, open).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.headers().contains_key("mcp-session-id"));
    assert_eq!(response.headers()["content-type"], "text/event-stream");
    assert_eq!(
        result_event(&body(response).await)["result"]["protocolVersion"],
        "2025-06-18"
    );
    assert_eq!(doors.take_received(), 0);
}

#[tokio::test]
async fn native_transport_finishes_posts_and_retires_the_id_on_delete() {
    let doors = Doors::native_transport().await;
    let door = doors.door(GatewayMount::Native, Arc::new(FixedKey("key-1")));
    let key = bearer_key();
    let (id, initialize) = open_transport(&door, &[("authorization", &key)]).await;
    assert_eq!(initialize["result"]["serverInfo"]["name"], "gobby");
    let notification = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
    let response = answer(
        &door,
        transport_request(Method::POST, &key, &id, Some(&notification)),
    )
    .await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    assert_eq!(response.headers()["content-type"], "application/json");
    assert_eq!(response.headers()["mcp-session-id"], id.as_str());
    assert!(body(response).await.is_empty());
    let tools_list = json!({"jsonrpc": "2.0", "id": 3, "method": "tools/list", "params": {}});
    let response = answer(
        &door,
        transport_request(Method::POST, &key, &id, Some(&tools_list)),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let tools = result_event(&body(response).await);
    let recorded = recorded_response("tools/list");
    let expected = result_event(recorded["body"].as_str().expect("recorded frame"));
    let names = |result: &Value| {
        result["result"]["tools"]
            .as_array()
            .expect("tools array")
            .iter()
            .map(|tool| tool["name"].as_str().expect("tool name").to_owned())
            .collect::<std::collections::BTreeSet<_>>()
    };
    assert_eq!(names(&tools), names(&expected));
    let ping = ping_request();
    let response = answer(
        &door,
        transport_request(Method::POST, &key, &id, Some(&ping)),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["mcp-session-id"], id.as_str());
    assert_eq!(
        result_event(&body(response).await),
        json!({"jsonrpc": "2.0", "id": 2, "result": {}})
    );
    let mut no_version = transport_request(Method::POST, &key, &id, Some(&ping));
    no_version.headers_mut().remove("mcp-protocol-version");
    let response = answer(&door, no_version).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["mcp-session-id"], id.as_str());
    assert_eq!(
        result_event(&body(response).await),
        json!({"jsonrpc": "2.0", "id": 2, "result": {}})
    );
    let mut unsupported = transport_request(Method::POST, &key, &id, Some(&ping));
    unsupported.headers_mut().insert(
        "mcp-protocol-version",
        HeaderValue::from_static("1999-01-01"),
    );
    let response = answer(&door, unsupported).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(!response.headers().contains_key("mcp-session-id"));
    assert_eq!(response.headers()["content-type"], "application/json");
    let error: Value = serde_json::from_str(&body(response).await).expect("JSON-RPC error");
    assert_eq!(
        error,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "error": {
                "code": -32602,
                "message": "params._meta must be an object carrying the required 'io.modelcontextprotocol/protocolVersion' and 'io.modelcontextprotocol/clientCapabilities' envelope keys"
            }
        })
    );
    let response = answer(&door, transport_request(Method::DELETE, &key, &id, None)).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], "application/json");
    assert_eq!(response.headers()["mcp-session-id"], id.as_str());
    assert!(body(response).await.is_empty());
    for (method, payload) in [
        (Method::POST, Some(&ping)),
        (Method::GET, None),
        (Method::DELETE, None),
    ] {
        let response = answer(&door, transport_request(method.clone(), &key, &id, payload)).await;
        assert_eq!(
            response.status(),
            StatusCode::NOT_FOUND,
            "{method} after delete"
        );
        assert_eq!(
            serde_json::from_str::<Value>(&body(response).await).expect("JSON error"),
            not_found_body()
        );
    }
    assert_eq!(
        doors.take_received(),
        0,
        "native transport makes no worker requests"
    );
}

#[tokio::test]
async fn native_transport_keeps_foreign_requests_from_observing_or_ending_the_entry() {
    let doors = Doors::native_transport().await;
    let owner = doors.door(GatewayMount::Native, Arc::new(FixedKey("key-1")));
    let foreign = doors.door(GatewayMount::Native, Arc::new(SecondUser));
    let key = bearer_key();
    let (id, _) = open_transport(&owner, &[("authorization", &key)]).await;
    let table = doors.sessions();
    let before = table.entry(&id).expect("the owner has an open entry");
    let ping = ping_request();
    let unknown = "4ae844c6109b42eea70115786a201c73";
    for (method, payload) in [
        (Method::POST, Some(&ping)),
        (Method::GET, None),
        (Method::DELETE, None),
    ] {
        let hidden = answer(
            &foreign,
            transport_request(method.clone(), &key, &id, payload),
        )
        .await;
        let absent = answer(
            &foreign,
            transport_request(method.clone(), &key, unknown, payload),
        )
        .await;
        assert_eq!(hidden.status(), StatusCode::NOT_FOUND, "foreign {method}");
        assert_eq!(absent.status(), StatusCode::NOT_FOUND, "unknown {method}");
        let absent = body(absent).await;
        assert_eq!(body(hidden).await, absent);
        let mut userless = transport_request(method.clone(), &key, &id, payload);
        userless.headers_mut().remove("authorization");
        userless
            .headers_mut()
            .insert("x-gobby-break-glass", HeaderValue::from_static(BREAK_GLASS));
        let hidden = answer(&owner, userless).await;
        assert_eq!(
            hidden.status(),
            StatusCode::NOT_FOUND,
            "admitted userless {method}"
        );
        assert_eq!(body(hidden).await, absent);
    }
    assert_eq!(table.entry(&id), Some(before));
    let response = answer(
        &owner,
        transport_request(Method::POST, &key, &id, Some(&ping)),
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "the entry is still open for its credential"
    );
    assert_eq!(result_event(&body(response).await)["id"], 2);
    assert_eq!(doors.take_received(), 0);
}

#[tokio::test]
async fn native_transport_requires_the_opening_credential_even_for_the_same_user() {
    let doors = Doors::native_transport().await;
    let opener = doors.door(GatewayMount::Native, Arc::new(FixedKey("key-1")));
    let same_user = doors.door(GatewayMount::Native, Arc::new(FixedKey("key-2")));
    let first = bearer_key();
    let second = bearer_key();
    let (id, _) = open_transport(&opener, &[("authorization", &first)]).await;
    let (other_id, _) = open_transport(&same_user, &[("authorization", &second)]).await;
    assert_ne!(id, other_id);
    let table = doors.sessions();
    let before = table.entry(&id).expect("the opener's entry");
    let ping = ping_request();
    for (method, payload) in [
        (Method::POST, Some(&ping)),
        (Method::GET, None),
        (Method::DELETE, None),
    ] {
        let rejected = answer(
            &same_user,
            transport_request(method.clone(), &second, &id, payload),
        )
        .await;
        assert_eq!(
            rejected.status(),
            StatusCode::NOT_FOUND,
            "same-user {method}"
        );
        let error: Value = serde_json::from_str(&body(rejected).await).expect("JSON-RPC error");
        assert_eq!(
            error,
            json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32600, "message": "Session not found"}})
        );
    }
    assert_eq!(table.entry(&id), Some(before));
    let reply = answer(
        &opener,
        transport_request(Method::POST, &first, &id, Some(&ping)),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert_eq!(result_event(&body(reply).await)["id"], 2);
    assert_eq!(doors.take_received(), 0);
}

#[tokio::test]
async fn native_transport_does_not_serve_an_id_owned_by_the_worker() {
    let doors = Doors::native_transport().await;
    let door = doors.door(GatewayMount::Native, Arc::new(FixedKey("key-1")));
    let key = bearer_key();
    let table = doors.sessions();
    let incarnation =
        open(&table, SESSION, api_key_owner("key-1")).expect("a worker-tracked fixture entry");
    let ping = ping_request();
    for (method, payload) in [
        (Method::POST, Some(&ping)),
        (Method::GET, None),
        (Method::DELETE, None),
    ] {
        let response = answer(
            &door,
            transport_request(method.clone(), &key, SESSION, payload),
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::NOT_FOUND,
            "worker-only {method}"
        );
    }
    assert_eq!(
        table
            .entry(SESSION)
            .expect("the worker record still exists")
            .incarnation,
        incarnation
    );
    assert_eq!(
        doors.take_received(),
        0,
        "native transport never relays a worker id"
    );
}

#[tokio::test]
async fn native_transport_delete_ends_an_already_open_get_stream() {
    let doors = Doors::native_transport().await;
    let door = doors.door(GatewayMount::Native, Arc::new(FixedKey("key-1")));
    let key = bearer_key();
    let (id, _) = open_transport(&door, &[("authorization", &key)]).await;
    let response = answer(&door, transport_request(Method::GET, &key, &id, None)).await;
    assert_eq!(response.status(), StatusCode::OK, "open the GET stream");
    assert_eq!(response.headers()["content-type"], "text/event-stream");
    assert_eq!(response.headers()["x-accel-buffering"], "no");
    assert_eq!(response.headers()["mcp-session-id"], id.as_str());
    assert_eq!(
        header_text(response.headers(), "cache-control").as_deref(),
        Some("no-cache, no-transform")
    );
    let mut stream = response.into_body();
    tokio::time::pause();
    let frame = tokio::time::timeout(Duration::from_secs(20), stream.frame())
        .await
        .expect("the GET sends a keepalive")
        .expect("the GET remains open")
        .expect("the keepalive frame is readable");
    assert!(frame.data_ref().expect("SSE bytes").starts_with(b":"));
    tokio::time::resume();
    let response = answer(&door, transport_request(Method::DELETE, &key, &id, None)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let next = tokio::time::timeout(REQUEST_DEADLINE, stream.frame())
        .await
        .expect("DELETE ends the already open stream");
    assert!(next.is_none());
    assert_eq!(doors.take_received(), 0);
}

#[tokio::test]
async fn native_transport_get_rechecks_a_healthy_key_and_ends_after_revocation() {
    let doors = Doors::native_transport().await;
    let resolver = Arc::new(StandingKey::default());
    let door = doors.door(GatewayMount::Native, resolver.clone());
    let key = bearer_key();
    let (id, _) = open_transport(&door, &[("authorization", &key)]).await;
    let before_get = resolver.checks.load(Ordering::SeqCst);
    let response = answer(&door, transport_request(Method::GET, &key, &id, None)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut stream = response.into_body();
    tokio::time::pause();
    let first = tokio::time::timeout(Duration::from_secs(20), stream.frame())
        .await
        .expect("healthy stream advertises a keepalive")
        .expect("the stream is open")
        .expect("the event is readable");
    assert!(first.data_ref().expect("SSE data").starts_with(b":"));
    assert!(
        resolver.checks.load(Ordering::SeqCst) >= before_get + 2,
        "fresh admission and standing proof"
    );
    resolver.revoked.store(true, Ordering::SeqCst);
    // Set the fixture's key_recheck below the SSE heartbeat and use a paused
    // clock, so a future heartbeat cannot race the scheduled proof.
    let next = tokio::time::timeout(Duration::from_secs(10), stream.frame())
        .await
        .expect("revocation ends the stream at a standing recheck");
    assert!(next.is_none());
    assert_eq!(doors.take_received(), 0);
}

#[tokio::test]
async fn native_transport_streamed_post_waits_for_the_first_good_proof() {
    let doors = Doors::native_transport().await;
    let resolver = Arc::new(StandingKey::default());
    let door = doors.door(GatewayMount::Native, resolver.clone());
    let key = bearer_key();
    let (id, _) = open_transport(&door, &[("authorization", &key)]).await;
    let before = resolver.checks.load(Ordering::SeqCst);
    resolver.allow_admission_then_pause_proofs();
    let ping = ping_request();
    let request = transport_request(Method::POST, &key, &id, Some(&ping));
    let response = answer(&door, request).await;
    assert_eq!(response.status(), StatusCode::OK);
    tokio::time::pause();
    let read = body(response);
    tokio::pin!(read);
    let early = tokio::time::timeout(Duration::from_millis(250), &mut read).await;
    assert!(
        early.is_err(),
        "an admitted request with unreadable standing has no result"
    );
    assert!(
        resolver.checks.load(Ordering::SeqCst) >= before + 2,
        "the standing check ran"
    );
    resolver.unreadable_after.store(0, Ordering::SeqCst);
    let received = tokio::time::timeout(REQUEST_DEADLINE, read)
        .await
        .expect("the first successful proof releases the reply");
    assert_eq!(result_event(&received)["id"], 2);
    assert_eq!(doors.take_received(), 0);
}

#[tokio::test]
async fn native_transport_unproved_stream_expires_without_sending_anything() {
    let doors = Doors::native_transport().await;
    let resolver = Arc::new(StandingKey::default());
    let door = doors.door(GatewayMount::Native, resolver.clone());
    let key = bearer_key();
    let (id, _) = open_transport(&door, &[("authorization", &key)]).await;
    let before = resolver.checks.load(Ordering::SeqCst);
    resolver.allow_admission_then_pause_proofs();
    let peer = PEER.parse().expect("a fixture peer");
    let attempt = async {
        let request = transport_request(Method::GET, &key, &id, None);
        let response = door.handle(request, peer, false).await;
        if response.status() == StatusCode::OK {
            tokio::time::pause();
            let mut body = response.into_body();
            assert!(
                body.frame().await.is_none(),
                "no event before the first successful proof"
            );
        }
    };
    tokio::time::timeout(Duration::from_secs(12), attempt)
        .await
        .expect("an unproved stream ends at the fixture's standing idle timeout");
    assert!(
        resolver.checks.load(Ordering::SeqCst) >= before + 2,
        "the standing check ran"
    );
    assert_eq!(doors.take_received(), 0);
}

#[tokio::test]
async fn native_transport_idle_expiry_ends_get_even_if_it_emits_heartbeats() {
    let doors = Doors::native_transport().await;
    let door = doors.door(GatewayMount::Native, Arc::new(FixedKey("key-1")));
    let key = bearer_key();
    let (id, _) = open_transport(&door, &[("authorization", &key)]).await;
    let response = answer(&door, transport_request(Method::GET, &key, &id, None)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let stream = response.into_body();
    tokio::time::pause();
    tokio::time::advance(IDLE_EXPIRY + Duration::from_secs(61)).await;
    // A heartbeat already queued before idle expiry is allowed to arrive. Once
    // consumed, another frame may not keep a session with no new requests alive.
    tokio::time::timeout(REQUEST_DEADLINE, stream.collect())
        .await
        .expect("idle expiry ends the stream")
        .expect("the stream closes without a transport error");
    tokio::time::resume();
    let ping = ping_request();
    let ended = answer(
        &door,
        transport_request(Method::POST, &key, &id, Some(&ping)),
    )
    .await;
    assert_eq!(ended.status(), StatusCode::NOT_FOUND);
    assert_eq!(doors.take_received(), 0);
}

#[test]
fn native_transport_rechecks_class_a_logout_and_expiry() -> anyhow::Result<()> {
    let token = "native-transport-class-a-fixture-".repeat(2);
    let run = class_a_database(&token);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let pool = Arc::new(Pool::build(
            run.url(),
            PoolSettings {
                max_size: 3,
                application_name: "gobby-gdaemon-mcp-stream-test".into(),
                acquire_timeout: REQUEST_DEADLINE,
            },
        )?);
        let verifier = Arc::new(SessionCookieVerifier::new(Arc::clone(&pool)));
        let cookie = format!("gobby_session={token}");
        let credentials = [("cookie", cookie.as_str())];
        for expired in [false, true] {
            let doors = Doors::native_transport().await;
            let door = doors.door_with(
                GatewayMount::Native,
                Arc::new(FixedKey("key-1")),
                Some(Arc::clone(&verifier)),
            );
            let (id, _) = open_transport(&door, &credentials).await;
            let get = request(Method::GET, &[credentials[0], ("mcp-session-id", &id)], None);
            let response = answer(&door, get).await;
            assert_eq!(response.status(), StatusCode::OK, "open the Class A GET stream");
            let mut stream = response.into_body();
            let client = pool.get().await?;
            let change = if expired {
                "UPDATE auth_sessions SET expires_at = now() - interval '1 second' WHERE token_hash = $1"
            } else {
                "DELETE FROM auth_sessions WHERE token_hash = $1"
            };
            let hash = token_hash(&token);
            assert_eq!(client.execute(change, &[&hash]).await?, 1);
            tokio::time::timeout(REQUEST_DEADLINE, async {
                while let Some(frame) = stream.frame().await {
                    let frame = frame?;
                    assert!(frame.data_ref().expect("SSE bytes").starts_with(b":"));
                }
                Ok::<_, axum::Error>(())
            }).await.expect("the Class A GET ends after loss of standing")?;
            let denied = request(Method::GET, &[credentials[0], ("mcp-session-id", &id)], None);
            assert_eq!(answer(&door, denied).await.status(), StatusCode::UNAUTHORIZED);
            assert_eq!(doors.take_received(), 0);
            if !expired {
                client.execute(
                    "INSERT INTO auth_sessions (id, user_id, token_hash, expires_at)
                     VALUES (gen_random_uuid(), $1::text::uuid, $2, now() + interval '1 hour')",
                    &[&CLASS_A_USER, &hash],
                ).await?;
            }
        }
        Ok(())
    })
}

#[tokio::test]
async fn native_transport_teardown_retires_entries_and_ends_open_streams() {
    let doors = Doors::native_transport().await;
    let door = doors.door(GatewayMount::Native, Arc::new(FixedKey("key-1")));
    let key = bearer_key();
    let (id, _) = open_transport(&door, &[("authorization", &key)]).await;
    let response = answer(&door, transport_request(Method::GET, &key, &id, None)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut stream = response.into_body();
    let sessions = doors.sessions();
    drop(door);
    drop(doors);
    assert!(
        tokio::time::timeout(REQUEST_DEADLINE, stream.frame())
            .await
            .expect("teardown ends the open stream")
            .is_none()
    );
    assert!(sessions.entry(&id).is_none());
}
