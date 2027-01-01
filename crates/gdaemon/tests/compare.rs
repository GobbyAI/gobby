//! Compare mode: the per-method policy, the compare log and `gdaemon compare-report`.

use super::common;

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::future::Future;
use std::io::Write;
use std::net::SocketAddr;
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use assert_cmd::Command;
use axum::Router;
use axum::body::Body;
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE};
use axum::http::request::Parts;
use axum::http::{Method, Request, Response, StatusCode};
use axum::routing::{get, post};
use bytes::Bytes;
use common::{TIMEOUT, refused_addr};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::route_family::{ProxiedCheck, RouteFamily};
use gobby_daemon::front_door::FrontDoorState;
use gobby_daemon::front_door::auth::AuthState;
use gobby_daemon::front_door::compare::{CompareLog, Outcome, Record, WaiverRef, log_path, report};
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::routes::RouteTable;
use gobby_daemon::front_door::waivers::WaiverManifest;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio::net::TcpListener;

#[path = "compare_attention.rs"]
mod attention;
#[cfg(unix)]
#[path = "compare_config_schema.rs"]
mod config_schema;
#[path = "compare_read_point.rs"]
mod read_point;

const JSON: &str = "application/json";
const TEXT: &str = "text/plain; charset=utf-8";
const SAME: &str = r#"{"a":1,"b":[1,2]}"#;
const WRITE_OK: &str = r#"{"id":"ok"}"#;
const WRITE_BODY: &[u8] = br#"{"name":"original-request"}"#;

/// POSTs that reached the native router; compare must never send one there.
static NATIVE_POSTS: AtomicUsize = AtomicUsize::new(0);
static NATIVE_BODY_LIMIT: AtomicUsize = AtomicUsize::new(0);
static NATIVE_BODY_BOUNDARY: AtomicUsize = AtomicUsize::new(0);
/// Every `check_proxied` call: path, request bytes and proxied status.
static CHECKED: Mutex<Vec<(String, Vec<u8>, u16)>> = Mutex::new(Vec::new());

/// A family under `/cmp` whose native legs agree, reorder, differ or fail. Its prefix is
/// outside the protected prefixes, so a request with no credential is admitted as
/// unauthenticated and both legs run.
struct CompareFamily;

impl RouteFamily<FrontDoorState> for CompareFamily {
    fn name(&self) -> &'static str {
        "cmp"
    }
    fn prefixes(&self) -> &'static [&'static str] {
        &["/cmp"]
    }
    fn router(&self) -> Router<FrontDoorState> {
        Router::new()
            .route(
                "/cmp/same",
                get(|| async { reply(StatusCode::OK, JSON, SAME) }),
            )
            .route(
                "/cmp/reordered",
                get(|| async { reply(StatusCode::OK, JSON, r#"{"b":[1,2],"a":1}"#) }),
            )
            .route(
                "/cmp/differs",
                get(|| async { reply(StatusCode::OK, JSON, r#"{"a":1,"b":[1,"native-value"]}"#) }),
            )
            .route(
                "/cmp/status",
                get(|| async { reply(StatusCode::NOT_FOUND, JSON, SAME) }),
            )
            .route(
                "/cmp/cached",
                get(|| async {
                    let mut response = reply(StatusCode::OK, JSON, SAME);
                    response
                        .headers_mut()
                        .insert(CACHE_CONTROL, "no-store".parse().expect("header"));
                    response
                }),
            )
            .route(
                "/cmp/text",
                get(|| async { reply(StatusCode::OK, TEXT, r#"{"b":2,"a":1}"#) }),
            )
            .route("/cmp/broken", get(broken_body))
            .route("/cmp/panics", get(panics))
            .route("/cmp/write", post(native_post))
            .route(
                "/cmp/body-limit",
                get(|| async {
                    NATIVE_BODY_LIMIT.fetch_add(1, Ordering::SeqCst);
                    reply(StatusCode::OK, JSON, SAME)
                }),
            )
            .route(
                "/cmp/body-boundary",
                get(|| async {
                    NATIVE_BODY_BOUNDARY.fetch_add(1, Ordering::SeqCst);
                    reply(StatusCode::OK, JSON, SAME)
                }),
            )
            .route("/cmp/write-bad", post(native_post))
            .route("/cmp/unchecked", post(native_post))
    }
    fn check_proxied<'a>(
        &'a self,
        parts: &'a Parts,
        request: &'a [u8],
        status: StatusCode,
        response: &'a [u8],
    ) -> Pin<Box<dyn Future<Output = ProxiedCheck> + Send + 'a>> {
        let path = parts.uri.path();
        CHECKED
            .lock()
            .expect("checked")
            .push((path.to_owned(), request.to_vec(), status.as_u16()));
        let check = match path {
            "/cmp/unchecked" => ProxiedCheck::Skipped,
            _ if response == WRITE_OK.as_bytes() => ProxiedCheck::Verified,
            _ => ProxiedCheck::Mismatch("/id".into()),
        };
        Box::pin(async move { check })
    }
}

static FAMILIES: &[&dyn RouteFamily<FrontDoorState>] = &[&CompareFamily];

fn reply(status: StatusCode, content_type: &'static str, body: &'static str) -> Response<Body> {
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, content_type.parse().expect("content type"));
    response
}

async fn broken_body() -> Response<Body> {
    let chunks = [Err::<Bytes, _>(std::io::Error::other("native leg failed"))];
    Response::new(Body::from_stream(futures_util::stream::iter(chunks)))
}

async fn panics() -> StatusCode {
    panic!("native leg panicked")
}

async fn native_post() -> StatusCode {
    NATIVE_POSTS.fetch_add(1, Ordering::SeqCst);
    StatusCode::CREATED
}

/// What the stub Python backend answers for each request.
fn python_answer(method: &Method, path: &str) -> (StatusCode, &'static str, &'static str) {
    match (method.as_str(), path) {
        #[cfg(unix)]
        ("GET", "/api/attention/roster") => (StatusCode::OK, JSON, attention::PROXIED_ROSTER),
        #[cfg(unix)]
        ("GET", "/api/config/schema" | "/api/config/values") => {
            (StatusCode::OK, JSON, config_schema::PROXIED_SCHEMA)
        }
        ("GET", "/cmp/differs") => (StatusCode::OK, JSON, r#"{"a":1,"b":[1,"proxied-value"]}"#),
        ("GET", "/cmp/text") => (StatusCode::OK, TEXT, r#"{"a":1,"b":2}"#),
        ("GET", _) => (StatusCode::OK, JSON, SAME),
        ("POST", "/cmp/write-bad") => (StatusCode::CREATED, JSON, r#"{"id":"other"}"#),
        ("POST", _) => (StatusCode::CREATED, JSON, WRITE_OK),
        _ => (StatusCode::NOT_FOUND, TEXT, ""),
    }
}

type Seen = Arc<Mutex<Vec<(String, String, Vec<u8>)>>>;

/// A stub Python backend that records each request's method, path and body bytes.
async fn python() -> (SocketAddr, Seen) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind stub");
    let addr = listener.local_addr().expect("stub addr");
    let seen: Seen = Arc::default();
    let log = seen.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let log = log.clone();
            tokio::spawn(async move {
                let service = service_fn(move |request: Request<Incoming>| {
                    let log = log.clone();
                    async move {
                        let (parts, body) = request.into_parts();
                        let body = body.collect().await.expect("stub body").to_bytes();
                        log.lock().expect("seen").push((
                            parts.method.to_string(),
                            parts.uri.path().to_owned(),
                            body.to_vec(),
                        ));
                        let (status, content_type, text) =
                            python_answer(&parts.method, parts.uri.path());
                        let mut response =
                            Response::new(Full::new(Bytes::from_static(text.as_bytes())));
                        *response.status_mut() = status;
                        response
                            .headers_mut()
                            .insert(CONTENT_TYPE, content_type.parse().expect("content type"));
                        Ok::<_, Infallible>(response)
                    }
                });
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    (addr, seen)
}

/// A listener state for `target` that logs compare outcomes under `home`.
fn compare_state(target: SocketAddr, home: &Path) -> (FrontDoorState, RouteTable) {
    let auth =
        Arc::new(AuthState::new("boot-secret".into(), None, Default::default()).expect("auth"));
    let mut state = FrontDoorState::new(target, BackendState::Down, auth);
    state.compare_log = Some(Arc::new(CompareLog::open(home).expect("compare log")));
    let routes = BTreeMap::from([("cmp".to_owned(), RouteBackend::Compare)]);
    let table = RouteTable::new(FAMILIES, &routes, &state);
    (state, table)
}

async fn send(
    table: &RouteTable,
    state: &FrontDoorState,
    method: Method,
    uri: &str,
    body: &'static [u8],
) -> (StatusCode, Bytes) {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "localhost")
        .body(Body::from(body))
        .expect("request");
    let response = tokio::time::timeout(TIMEOUT, table.dispatch(state, request))
        .await
        .expect("dispatch timed out");
    let status = response.status();
    let body = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    (status, body)
}

fn records(home: &Path) -> Vec<Value> {
    std::fs::read_to_string(log_path(home))
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).expect("record line"))
        .collect()
}

// The public behavior uses the shared MAX_MANAGED_BODY (1 MiB) policy.
const COMPARE_BODY_LIMIT: usize = 1024 * 1024;

async fn compare_body_case(path: &str, length: usize) -> Value {
    let (backend, seen) = python().await;
    let home = tempfile::tempdir().expect("home");
    let (state, table) = compare_state(backend, home.path());
    let mut data = vec![b'a'; length];
    data[length - 1] = b'z';
    let data = Bytes::from(data);
    let split = length / 2;
    let chunks = [
        Ok::<_, Infallible>(data.slice(..split)),
        Ok(data.slice(split..)),
    ];
    let request = Request::builder()
        .method(Method::GET)
        .uri(path)
        .header("host", "localhost")
        .header("content-length", length.to_string())
        .body(Body::from_stream(futures_util::stream::iter(chunks)))
        .expect("request");
    let response = tokio::time::timeout(TIMEOUT, table.dispatch(&state, request))
        .await
        .expect("dispatch timed out");
    assert_eq!(response.status(), StatusCode::OK);
    let body = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    assert_eq!(body, Bytes::from_static(SAME.as_bytes()));
    let seen = seen.lock().expect("seen");
    assert_eq!(seen.len(), 1, "one Python request");
    assert_eq!(seen[0].0, "GET");
    assert_eq!(seen[0].1, path);
    assert_eq!(seen[0].2.len(), length, "entire body reached Python");
    assert!(
        seen[0].2.as_slice() == data.as_ref(),
        "forwarded body bytes"
    );
    let mut rows = records(home.path());
    assert_eq!(rows.len(), 1, "one compare record");
    rows.pop().expect("compare record")
}

#[tokio::test]
async fn compare_body_limit_forwards_only_to_python() {
    let row = compare_body_case("/cmp/body-limit", COMPARE_BODY_LIMIT + 1).await;
    assert_eq!(NATIVE_BODY_LIMIT.load(Ordering::SeqCst), 0, "native leg");
    assert_eq!(row["outcome"], "skipped");
    assert_eq!(row["detail"], "body_limit");
    assert_eq!(row["native_status"], Value::Null);
    assert_eq!(row["proxied_status"], 200);
}

#[tokio::test]
async fn compare_body_boundary_still_pairs() {
    let row = compare_body_case("/cmp/body-boundary", COMPARE_BODY_LIMIT).await;
    assert_eq!(NATIVE_BODY_BOUNDARY.load(Ordering::SeqCst), 1, "native leg");
    assert_eq!(row["outcome"], "match");
    assert_eq!(row["detail"], Value::Null);
    assert_eq!(row["native_status"], 200);
    assert_eq!(row["proxied_status"], 200);
}

fn now() -> i64 {
    let elapsed = SystemTime::now().duration_since(UNIX_EPOCH).expect("clock");
    i64::try_from(elapsed.as_secs()).expect("seconds")
}

fn record(ts: i64, family: &str, outcome: Outcome) -> Record {
    Record {
        ts,
        family: family.to_owned(),
        method: "GET".to_owned(),
        path: "/api/x".to_owned(),
        outcome,
        native_status: Some(200),
        proxied_status: Some(200),
        detail: None,
        waiver: None,
        ledger_key: None,
    }
}

fn waived(ts: i64, family: &str, id: &str, decision: &str) -> Record {
    Record {
        waiver: Some(WaiverRef {
            id: id.to_owned(),
            decision: decision.to_owned(),
        }),
        ..record(ts, family, Outcome::Waived)
    }
}

#[tokio::test]
async fn get_compare_records_match_and_diff_without_values() {
    let (backend, _seen) = python().await;
    let home = tempfile::tempdir().expect("home");
    let (state, table) = compare_state(backend, home.path());
    let before = now();

    let same = send(
        &table,
        &state,
        Method::GET,
        "/cmp/same?token=query-value",
        b"",
    )
    .await;
    assert_eq!(same, (StatusCode::OK, Bytes::from_static(SAME.as_bytes())));
    let differs = send(&table, &state, Method::GET, "/cmp/differs", b"").await;
    assert_eq!(
        differs,
        (
            StatusCode::OK,
            Bytes::from_static(br#"{"a":1,"b":[1,"proxied-value"]}"#)
        ),
        "the caller receives the proxied response"
    );
    let status = send(&table, &state, Method::GET, "/cmp/status", b"").await;
    assert_eq!(status.0, StatusCode::OK);
    let cached = send(&table, &state, Method::GET, "/cmp/cached", b"").await;
    assert_eq!(cached.0, StatusCode::OK);

    let records = records(home.path());
    let summary: Vec<_> = records
        .iter()
        .map(|record| {
            json!([
                record["path"],
                record["outcome"],
                record["native_status"],
                record["detail"]
            ])
        })
        .collect();
    assert_eq!(
        summary,
        vec![
            json!(["/cmp/same", "match", 200, null]),
            json!(["/cmp/differs", "diff", 200, "/b/1"]),
            json!(["/cmp/status", "diff", 404, "status"]),
            json!(["/cmp/cached", "diff", 200, "header:cache-control"]),
        ]
    );
    for record in &records {
        assert_eq!(record["family"], "cmp");
        assert_eq!(record["method"], "GET");
        assert_eq!(record["proxied_status"], 200);
        let ts = record["ts"].as_i64().expect("ts");
        assert!(
            (before..=now()).contains(&ts),
            "ts {ts} is the request time"
        );
    }
    let log = std::fs::read_to_string(log_path(home.path())).expect("log");
    for value in ["native-value", "proxied-value", "query-value"] {
        assert!(!log.contains(value), "the log carries no values: {log}");
    }
}

#[tokio::test]
async fn json_bodies_compare_by_value() {
    let (backend, _seen) = python().await;
    let home = tempfile::tempdir().expect("home");
    let (state, table) = compare_state(backend, home.path());

    let reordered = send(&table, &state, Method::GET, "/cmp/reordered", b"").await;
    assert_eq!(
        reordered,
        (StatusCode::OK, Bytes::from_static(SAME.as_bytes()))
    );
    let text = send(&table, &state, Method::GET, "/cmp/text", b"").await;
    assert_eq!(
        text,
        (StatusCode::OK, Bytes::from_static(br#"{"a":1,"b":2}"#))
    );

    let outcomes: Vec<_> = records(home.path())
        .iter()
        .map(|record| json!([record["path"], record["outcome"], record["detail"]]))
        .collect();
    assert_eq!(
        outcomes,
        vec![
            json!(["/cmp/reordered", "match", null]),
            json!(["/cmp/text", "diff", "bytes"]),
        ],
        "JSON compares by value; other bodies compare byte for byte"
    );
}

#[tokio::test]
async fn non_get_requests_run_only_the_proxied_leg() {
    let (backend, seen) = python().await;
    let home = tempfile::tempdir().expect("home");
    let (state, table) = compare_state(backend, home.path());

    let write = send(&table, &state, Method::POST, "/cmp/write", WRITE_BODY).await;
    assert_eq!(
        write,
        (StatusCode::CREATED, Bytes::from_static(WRITE_OK.as_bytes()))
    );
    let bad = send(&table, &state, Method::POST, "/cmp/write-bad", WRITE_BODY).await;
    assert_eq!(
        bad,
        (
            StatusCode::CREATED,
            Bytes::from_static(br#"{"id":"other"}"#)
        )
    );
    let unchecked = send(&table, &state, Method::POST, "/cmp/unchecked", WRITE_BODY).await;
    assert_eq!(unchecked.0, StatusCode::CREATED);

    assert_eq!(
        NATIVE_POSTS.load(Ordering::SeqCst),
        0,
        "the native router is never reached"
    );
    let paths = ["/cmp/write", "/cmp/write-bad", "/cmp/unchecked"];
    let backend_saw: Vec<_> = seen.lock().expect("seen").clone();
    assert_eq!(
        backend_saw,
        paths
            .iter()
            .map(|path| ("POST".to_owned(), (*path).to_owned(), WRITE_BODY.to_vec()))
            .collect::<Vec<_>>(),
        "the backend receives each request once with its original bytes"
    );
    let checked: Vec<_> = CHECKED
        .lock()
        .expect("checked")
        .iter()
        .filter(|(path, _, _)| paths.contains(&path.as_str()))
        .cloned()
        .collect();
    assert_eq!(
        checked,
        paths
            .iter()
            .map(|path| ((*path).to_owned(), WRITE_BODY.to_vec(), 201))
            .collect::<Vec<_>>(),
        "check_proxied receives the original request bytes and the proxied status"
    );

    let outcomes: Vec<_> = records(home.path())
        .iter()
        .map(|record| {
            json!([
                record["method"],
                record["path"],
                record["outcome"],
                record["native_status"],
                record["proxied_status"],
                record["detail"]
            ])
        })
        .collect();
    assert_eq!(
        outcomes,
        vec![
            json!(["POST", "/cmp/write", "verified", null, 201, null]),
            json!(["POST", "/cmp/write-bad", "mismatch", null, 201, "/id"]),
            json!(["POST", "/cmp/unchecked", "skipped", null, 201, null]),
        ]
    );
}

#[tokio::test]
async fn native_failure_returns_the_proxied_response() {
    let (backend, _seen) = python().await;
    let home = tempfile::tempdir().expect("home");
    let (state, table) = compare_state(backend, home.path());

    for path in ["/cmp/broken", "/cmp/panics"] {
        let response = send(&table, &state, Method::GET, path, b"").await;
        assert_eq!(
            response,
            (StatusCode::OK, Bytes::from_static(SAME.as_bytes())),
            "{path} still returns the proxied response"
        );
    }

    let outcomes: Vec<_> = records(home.path())
        .iter()
        .map(|record| json!([record["path"], record["outcome"], record["proxied_status"]]))
        .collect();
    assert_eq!(
        outcomes,
        vec![
            json!(["/cmp/broken", "native_error", 200]),
            json!(["/cmp/panics", "native_error", 200]),
        ]
    );
}

#[test]
fn report_fails_on_mismatch_and_empty_window() {
    let home = tempfile::tempdir().expect("home");
    let log = CompareLog::open(home.path()).expect("compare log");
    log.append(&record(100, "health", Outcome::Mismatch));
    log.append(&record(200, "health", Outcome::Match));
    log.append(&record(250, "health", Outcome::Match));
    log.append(&record(300, "runtime", Outcome::Verified));
    log.append(&record(300, "runtime", Outcome::Skipped));
    let path = log_path(home.path());

    let window = report(&path, Some(150), &manifest()).expect("report");
    assert_eq!(
        serde_json::to_value(&window).expect("report json"),
        json!({
            "since": 150,
            "first_ts": 200,
            "last_ts": 300,
            "total": 4,
            "families": {
                "health": {"match": 2},
                "runtime": {"verified": 1, "skipped": 1},
            },
        })
    );
    assert!(!window.passes(), "an unwaived skipped case fails readiness");
    let everything = report(&path, None, &manifest()).expect("report");
    assert_eq!(everything.total, 5);
    assert!(!everything.passes(), "a mismatch fails the report");
    let empty = report(&path, Some(1_000), &manifest()).expect("report");
    assert_eq!(empty.total, 0);
    assert!(!empty.passes(), "an empty window proves nothing");

    let exit = |args: &[&str]| {
        let output = Command::cargo_bin("gdaemon")
            .expect("gdaemon binary")
            .env("GOBBY_HOME", home.path())
            .arg("compare-report")
            .args(args)
            .output()
            .expect("run compare-report");
        let stdout: Option<Value> = serde_json::from_slice(&output.stdout).ok();
        (output.status.code(), stdout)
    };
    let printed = serde_json::to_value(&window).expect("report json");
    assert_eq!(exit(&["--since", "150"]), (Some(1), Some(printed)));
    assert_eq!(exit(&[]).0, Some(1), "the full window holds a mismatch");
    assert_eq!(exit(&["--since", "1000"]).0, Some(1), "the window is empty");

    let malformed = home.path().join("malformed.jsonl");
    std::fs::write(&malformed, "not json\n").expect("write malformed log");
    assert!(
        report(&malformed, None, &manifest()).is_err(),
        "a malformed line is an error"
    );
}

const WAIVER_ID: &str = "cron.patch-job.schedule-validation";
const WAIVER_DECISION: &str = ".gobby/plans/gdaemon-cron-family.md#3.2";
const NATIVE_ID: &str = "runtime.native-only.native-extension";
const NATIVE_SURFACE: &str = "HTTP GET /api/native-only";
const KEYED_ID: &str = "mcp.fixture-read.keyed-surface";
const KEYED_SURFACE: &str = "MCP stdio gobby:fixture_read";

fn manifest() -> WaiverManifest {
    let text = json!({
        "schema_version": 1,
        "waivers": [
            {
                "id": WAIVER_ID,
                "surface": "HTTP GET /api/x",
                "behaviour": "Rejects an invalid schedule.",
                "decision": WAIVER_DECISION,
                "replacement": "Native 422.",
            },
            {
                "id": KEYED_ID,
                "surface": KEYED_SURFACE,
                "behaviour": "Rejects an invalid tool argument.",
                "decision": WAIVER_DECISION,
                "replacement": "Native tool schema.",
            },
            {
                "id": NATIVE_ID,
                "surface": NATIVE_SURFACE,
                "behaviour": "Native-only runtime read.",
                "decision": "#24963",
                "replacement": "Native runtime read.",
            },
        ],
    });
    WaiverManifest::parse(&text.to_string()).expect("test manifest")
}

fn waived_at(ts: i64, method: &str, path: &str, id: &str, decision: &str) -> Record {
    Record {
        method: method.to_owned(),
        path: path.to_owned(),
        ..waived(ts, "cron", id, decision)
    }
}

#[test]
fn embedded_manifest_parses() {
    let committed = include_str!("../../../docs/contracts/parity-waivers.json");
    let embedded = WaiverManifest::embedded().expect("the committed parity waiver manifest parses");
    assert_eq!(
        embedded,
        WaiverManifest::parse(committed).expect("the committed file parses")
    );
}

#[test]
fn waived_record_must_cite_a_manifest_entry() {
    let home = tempfile::tempdir().expect("home");
    let log = CompareLog::open(home.path()).expect("compare log");
    log.append(&record(100, "cron", Outcome::Match));
    log.append(&waived(
        200,
        "cron",
        "cron.invented.behaviour",
        WAIVER_DECISION,
    ));

    let error = report(&log_path(home.path()), None, &manifest()).expect_err("unknown waiver");
    assert!(error.to_string().contains("not in the manifest"), "{error}");
}

#[test]
fn waived_record_must_cite_the_manifest_decision() {
    let home = tempfile::tempdir().expect("home");
    let log = CompareLog::open(home.path()).expect("compare log");
    log.append(&record(100, "cron", Outcome::Match));
    log.append(&waived(200, "cron", WAIVER_ID, "#999"));

    let error = report(&log_path(home.path()), None, &manifest()).expect_err("decision mismatch");
    assert!(error.to_string().contains("cites #999"), "{error}");
}

#[test]
fn waived_record_must_match_the_manifest_surface() {
    for (method, path) in [("PATCH", "/api/x"), ("GET", "/api/y")] {
        let home = tempfile::tempdir().expect("home");
        let log = CompareLog::open(home.path()).expect("compare log");
        log.append(&record(100, "cron", Outcome::Match));
        log.append(&waived_at(200, method, path, WAIVER_ID, WAIVER_DECISION));

        let error =
            report(&log_path(home.path()), None, &manifest()).expect_err("surface mismatch");
        assert!(
            error.to_string().contains("is not waiver"),
            "{method} {path}: {error}"
        );
    }
}

#[test]
fn native_extension_record_passes_with_its_manifest_entry() {
    let home = tempfile::tempdir().expect("home");
    let log = CompareLog::open(home.path()).expect("compare log");
    log.append(&record(100, "runtime", Outcome::Match));
    log.append(&Record {
        outcome: Outcome::NativeExtension,
        method: "GET".to_owned(),
        path: "/api/native-only".to_owned(),
        ..waived(200, "runtime", NATIVE_ID, "#24963")
    });

    let readiness = report(&log_path(home.path()), None, &manifest()).expect("report");
    assert!(
        readiness.passes(),
        "an approved native-only surface is not a skip"
    );
    assert_eq!(
        readiness.waived.get(NATIVE_ID).map(|waived| waived.count),
        Some(1)
    );
}

#[test]
fn waiver_kind_must_match_its_outcome() {
    let home = tempfile::tempdir().expect("home");
    let log = CompareLog::open(home.path()).expect("compare log");
    log.append(&Record {
        method: "GET".to_owned(),
        path: "/api/native-only".to_owned(),
        ..waived(200, "runtime", NATIVE_ID, "#24963")
    });
    let error = report(&log_path(home.path()), None, &manifest()).expect_err("native id as Waived");
    assert!(
        error.to_string().contains("cannot back a Waived record"),
        "{error}"
    );

    let other = tempfile::tempdir().expect("home");
    let log = CompareLog::open(other.path()).expect("compare log");
    log.append(&Record {
        outcome: Outcome::NativeExtension,
        ..waived_at(200, "GET", "/api/x", WAIVER_ID, WAIVER_DECISION)
    });
    let error =
        report(&log_path(other.path()), None, &manifest()).expect_err("Waived id as native");
    assert!(
        error
            .to_string()
            .contains("cannot back a NativeExtension record"),
        "{error}"
    );
}

/// One compare record line carrying a ledger key, as a keyed (MCP, WS or CLI) case writes it.
fn keyed_line(ts: i64, method: &str, path: &str, key: &str, id: &str) -> String {
    json!({
        "ts": ts,
        "family": "mcp",
        "method": method,
        "path": path,
        "outcome": "waived",
        "native_status": 200,
        "proxied_status": 200,
        "detail": null,
        "waiver": {"id": id, "decision": WAIVER_DECISION},
        "ledger_key": key,
    })
    .to_string()
}

/// Appends one raw line to the compare log that `CompareLog` created under `home`.
fn append_line(home: &Path, line: &str) {
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(log_path(home))
        .expect("compare log");
    writeln!(file, "{line}").expect("append record");
}

#[test]
fn record_without_a_ledger_key_serializes_as_before() {
    let home = tempfile::tempdir().expect("home");
    let log = CompareLog::open(home.path()).expect("compare log");
    log.append(&record(100, "cron", Outcome::Match));

    let text = std::fs::read_to_string(log_path(home.path())).expect("compare log");
    assert_eq!(
        text,
        "{\"ts\":100,\"family\":\"cron\",\"method\":\"GET\",\"path\":\"/api/x\",\
         \"outcome\":\"match\",\"native_status\":200,\"proxied_status\":200,\"detail\":null}\n"
    );
}

#[test]
fn keyed_record_keeps_its_ledger_key_when_written_again() {
    let line = keyed_line(
        200,
        "POST",
        "/api/mcp/gobby/tools/fixture_read",
        KEYED_SURFACE,
        KEYED_ID,
    );
    let record: Record = serde_json::from_str(&line).expect("keyed record");
    let written = serde_json::to_value(&record).expect("record json");
    assert_eq!(written["ledger_key"], json!(KEYED_SURFACE));
}

#[test]
fn keyed_record_is_checked_by_its_exact_ledger_key() {
    let home = tempfile::tempdir().expect("home");
    let log = CompareLog::open(home.path()).expect("compare log");
    log.append(&record(100, "cron", Outcome::Match));
    append_line(
        home.path(),
        &keyed_line(
            200,
            "POST",
            "/api/mcp/gobby/tools/fixture_read",
            KEYED_SURFACE,
            KEYED_ID,
        ),
    );

    let readiness = report(&log_path(home.path()), None, &manifest())
        .expect("a keyed record whose key is its waiver's surface verifies");
    assert!(readiness.passes());
    assert_eq!(
        readiness.waived.get(KEYED_ID).map(|waived| waived.count),
        Some(1)
    );
}

#[test]
fn keyed_record_rejects_a_key_outside_the_waiver_surface() {
    let home = tempfile::tempdir().expect("home");
    let log = CompareLog::open(home.path()).expect("compare log");
    log.append(&record(100, "cron", Outcome::Match));
    // The HTTP waiver covers GET /api/x, but this record's ledger key names a WS message, so
    // the request's method and path must not decide the match.
    append_line(
        home.path(),
        &keyed_line(200, "GET", "/api/x", "WS message fixture_event", WAIVER_ID),
    );

    let error = report(&log_path(home.path()), None, &manifest())
        .expect_err("a key that is not the waiver's surface");
    assert!(error.to_string().contains("is not waiver"), "{error}");
}

#[test]
fn all_skipped_report_fails_readiness() {
    let home = tempfile::tempdir().expect("home");
    let log = CompareLog::open(home.path()).expect("compare log");
    log.append(&record(100, "cron", Outcome::Skipped));
    log.append(&record(200, "cron", Outcome::Skipped));

    let skipped = report(&log_path(home.path()), None, &manifest()).expect("report");
    assert_eq!(skipped.total, 2);
    assert!(
        !skipped.passes(),
        "a skipped-only comparison is not parity evidence"
    );
}

#[test]
fn report_without_a_passed_case_fails_readiness() {
    let home = tempfile::tempdir().expect("home");
    let log = CompareLog::open(home.path()).expect("compare log");
    log.append(&waived(100, "cron", WAIVER_ID, WAIVER_DECISION));

    let waived_only = report(&log_path(home.path()), None, &manifest()).expect("report");
    assert_eq!(waived_only.total, 1);
    assert!(
        !waived_only.passes(),
        "a waived case is a changed behaviour, not a pass"
    );
}

#[test]
fn unwaived_skipped_fails_alongside_a_passed_case() {
    let home = tempfile::tempdir().expect("home");
    let log = CompareLog::open(home.path()).expect("compare log");
    log.append(&record(100, "cron", Outcome::Match));
    log.append(&record(200, "cron", Outcome::Skipped));

    let mixed = report(&log_path(home.path()), None, &manifest()).expect("report");
    assert!(
        !mixed.passes(),
        "an unwaived skipped case cannot establish readiness"
    );
}

#[test]
fn waived_behaviour_passes_and_reports_its_id_and_decision() {
    let home = tempfile::tempdir().expect("home");
    let log = CompareLog::open(home.path()).expect("compare log");
    log.append(&record(100, "cron", Outcome::Match));
    log.append(&waived(200, "cron", WAIVER_ID, WAIVER_DECISION));
    log.append(&waived(300, "cron", WAIVER_ID, WAIVER_DECISION));

    let readiness = report(&log_path(home.path()), None, &manifest()).expect("report");
    assert!(
        readiness.passes(),
        "one ordinary pass with waived changes is readiness"
    );
    let value = serde_json::to_value(&readiness).expect("report json");
    assert_eq!(value["families"]["cron"], json!({"match": 1, "waived": 2}));
    assert_eq!(
        value["waived"],
        json!({WAIVER_ID: {"decision": WAIVER_DECISION, "count": 2}})
    );
}

#[test]
fn verified_case_alone_is_an_ordinary_pass() {
    let home = tempfile::tempdir().expect("home");
    let log = CompareLog::open(home.path()).expect("compare log");
    log.append(&record(100, "runtime", Outcome::Verified));

    let verified = report(&log_path(home.path()), None, &manifest()).expect("report");
    assert!(verified.passes());
}

#[tokio::test]
async fn unreachable_backend_records_skipped() {
    let backend = refused_addr().await;
    let home = tempfile::tempdir().expect("home");
    let (state, table) = compare_state(backend, home.path());

    for (method, path) in [
        (Method::GET, "/cmp/same"),
        (Method::POST, "/cmp/write-refused"),
    ] {
        let (status, body) = send(&table, &state, method, path, WRITE_BODY).await;
        assert_eq!(
            status,
            StatusCode::SERVICE_UNAVAILABLE,
            "{path} returns the typed 503"
        );
        let body: Value = serde_json::from_slice(&body).expect("json body");
        assert_eq!(body["status"], "unavailable");
    }

    assert_eq!(NATIVE_POSTS.load(Ordering::SeqCst), 0);
    assert!(
        CHECKED
            .lock()
            .expect("checked")
            .iter()
            .all(|(path, _, _)| path != "/cmp/write-refused"),
        "check_proxied is skipped when Python gave no answer"
    );
    let outcomes: Vec<_> = records(home.path())
        .iter()
        .map(|record| {
            json!([
                record["method"],
                record["path"],
                record["outcome"],
                record["proxied_status"],
                record["detail"]
            ])
        })
        .collect();
    assert_eq!(
        outcomes,
        vec![
            json!(["GET", "/cmp/same", "skipped", null, "backend_unavailable"]),
            json!([
                "POST",
                "/cmp/write-refused",
                "skipped",
                null,
                "backend_unavailable"
            ]),
        ]
    );
}
