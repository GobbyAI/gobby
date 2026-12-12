//! Replay the production HTTP cases recorded by tests/contracts/webui_inprocess.py.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::fs::{self, File, FileTimes};
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use std::sync::atomic::Ordering;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use axum::routing::get;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use bytes::Bytes;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::break_glass;
use gobby_core::route_family::RouteFamily;
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_daemon::startup::StartForm;
use http_body_util::BodyExt;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde::Deserialize;
use serde_json::Value;

use tokio::net::{TcpListener, TcpStream};

use crate::common;
use crate::ui_dispatch::fixture::{Answer, Site, door};

#[derive(Deserialize)]
struct Recording {
    schema_version: u32,
    family: String,
    name: String,
    request: RecordedRequest,
    response: RecordedResponse,
    mask: Vec<String>,
}

#[derive(Deserialize)]
struct RecordedRequest {
    method: String,
    path: String,
}

#[derive(Deserialize)]
struct RecordedResponse {
    status: u16,
    headers: BTreeMap<String, String>,
    body: Value,
}

impl RecordedResponse {
    fn bytes(&self) -> Vec<u8> {
        match &self.body {
            Value::Null => Vec::new(),
            Value::String(text) => text.as_bytes().to_vec(),
            Value::Object(map) if map.contains_key("base64") => STANDARD
                .decode(map["base64"].as_str().expect("recorded binary body"))
                .expect("valid base64 recording"),
            body => serde_json::to_vec(body).expect("serialize recorded JSON"),
        }
    }
}

fn repo_tests() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests")
}

fn files(directory: &Path) -> Vec<PathBuf> {
    let mut paths: Vec<_> = fs::read_dir(directory)
        .expect("read fixture directory")
        .map(|entry| entry.expect("read fixture entry").path())
        .collect();
    paths.sort();
    paths
}

fn copy_fixture(source: &Path, target: &Path) {
    fs::create_dir_all(target).expect("create fixture directory");
    for path in files(source) {
        let destination = target.join(path.file_name().expect("fixture file name"));
        if path.is_dir() {
            copy_fixture(&path, &destination);
        } else {
            fs::copy(&path, &destination).expect("copy fixture file");
        }
    }
}

fn set_fixture_mtime(directory: &Path, mtime: FileTimes) {
    for path in files(directory) {
        if path.is_dir() {
            set_fixture_mtime(&path, mtime);
        } else {
            File::open(&path)
                .expect("open fixture file")
                .set_times(mtime)
                .expect("pin file mtime");
        }
    }
}

fn write_recorded_site(web: &Path) {
    let fixture = repo_tests().join("fixtures/webui");
    let dist = web.join("dist");
    copy_fixture(&fixture.join("site"), &dist);
    copy_fixture(&fixture.join("outside"), web);
    let mut blob = vec![0, 1, 2, 3, 0xfe, 0xff, 0x80, 0x7f];
    blob.extend_from_slice(b"webui fixture blob\n");
    fs::write(dist.join("blob.bin"), blob).expect("write binary fixture");
    set_fixture_mtime(
        web,
        FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(1_767_225_600)),
    );
    for (link, target) in [
        ("leak.txt", "../secret.txt"),
        ("inside-link.txt", "plain.txt"),
        ("assets/leak.txt", "../../secret.txt"),
        ("assets/dirlink", "../.."),
    ] {
        symlink(target, dist.join(link)).expect("create fixture symlink");
    }
}

fn recordings() -> impl Iterator<Item = Recording> {
    files(&repo_tests().join("contracts/webui"))
        .into_iter()
        .filter_map(|path| {
            let name = path
                .file_stem()
                .expect("recording name")
                .to_str()
                .expect("UTF-8 name");
            if name.starts_with("dev_") || name.starts_with("vite_down_") {
                return None;
            }
            let recording: Value =
                serde_json::from_slice(&fs::read(&path).expect("read web UI recording"))
                    .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
            (recording["kind"] == "http").then(|| {
                serde_json::from_value(recording)
                    .unwrap_or_else(|error| panic!("{}: {error}", path.display()))
            })
        })
}

// Keep the projection in sync with RESPONSE_HEADERS in the Python recorder.
const RECORDED_HEADERS: &[&str] = &[
    "content-type",
    "content-length",
    "content-encoding",
    "allow",
    "accept-ranges",
    "etag",
    "last-modified",
    "cache-control",
    "connection",
    "x-fake-vite",
];

fn recording_difference(case: &Recording, answer: Answer) -> Option<String> {
    assert_eq!(case.schema_version, 3, "{}", case.name);
    assert_eq!(case.family, "webui", "{}", case.name);
    assert!(case.mask.is_empty(), "{}", case.name);
    let headers: BTreeMap<_, _> = RECORDED_HEADERS
        .iter()
        .filter_map(|&name| {
            answer.headers.get(name).map(|value| {
                (
                    name,
                    value.to_str().expect("ASCII recorded response header"),
                )
            })
        })
        .collect();
    let expected_headers: BTreeMap<_, _> = case
        .response
        .headers
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect();
    let status = StatusCode::from_u16(case.response.status).expect("recorded status");
    let body = case.response.bytes();
    if answer.status == status && headers == expected_headers && answer.body.as_ref() == body {
        return None;
    }
    Some(format!(
        "{}: status {}, expected {}; headers {:?}, expected {:?}; body {:?}, expected {:?}",
        case.name,
        answer.status,
        status,
        headers,
        expected_headers,
        answer.body,
        Bytes::from(body),
    ))
}

fn pin_bridge_over_http_native_404(answer: Answer) {
    // AUTH ruling H3b reserves this namespace for the native WebSocket family.
    assert_eq!(answer.status, StatusCode::NOT_FOUND);
    assert_eq!(answer.headers["content-length"], "0");
    assert!(!answer.headers.contains_key("content-type"));
    assert!(answer.body.is_empty());
}

/// The protected daemon-owned cases whose anonymous request no claim takes with no worker.
/// The web UI claim does not match a daemon-owned path, and no family of this door has a
/// prefix covering it, so the request meets the unclaimed answer, a 404, where Python's
/// middleware answers 401.
const UNCLAIMED_ANONYMOUS: &[&str] = &["api_missing_post", "owned_api", "owned_mcp"];

/// The daemon-owned cases whose admitted request gets the unclaimed 404 with no worker,
/// where the recorded Python UI answers otherwise (405 with `allow: GET` for a POST).
const UNCLAIMED_ADMITTED: &[&str] = &["api_missing_post"];

/// How `answer` differs from the no-worker unclaimed answer, `health::not_found`'s 404.
fn unclaimed_difference(name: &str, request: &str, answer: &Answer) -> Option<String> {
    let content_type = answer
        .headers
        .get("content-type")
        .and_then(|value| value.to_str().ok());
    let allow = answer.headers.get("allow");
    if answer.status == StatusCode::NOT_FOUND
        && content_type == Some("application/json")
        && allow.is_none()
        && answer.body.as_ref() == br#"{"detail":"Not Found"}"#
    {
        return None;
    }
    Some(format!(
        "{name} ({request}): status {}, content-type {content_type:?}, allow {allow:?}, \
         body {:?}; expected the unclaimed 404",
        answer.status, answer.body,
    ))
}

struct RecordedProbe;

impl RouteFamily<FrontDoorState> for RecordedProbe {
    fn name(&self) -> &'static str {
        "recorded-webui-probe"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &["/api/probe"]
    }

    fn default_backend(&self) -> RouteBackend {
        RouteBackend::Native
    }

    fn router(&self) -> Router<FrontDoorState> {
        Router::new().route(
            "/api/probe",
            get(|| async {
                (
                    [("content-type", "application/json")],
                    r#"{"route":"probe"}"#,
                )
            }),
        )
    }
}

async fn send_over_http(app: &FrontDoor, listener: &TcpListener, request: Request<Body>) -> Answer {
    let server = async {
        let (stream, peer) = listener.accept().await.expect("accept replay connection");
        let service = service_fn(|request: Request<hyper::body::Incoming>| async move {
            Ok::<_, Infallible>(app.handle(request.map(Body::new), peer, false).await)
        });
        common::serve_http1(stream, service)
            .await
            .expect("close replay server");
    };
    let client = async {
        let address = listener.local_addr().expect("replay address");
        let stream = TcpStream::connect(address)
            .await
            .expect("connect replay client");
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .expect("open replay HTTP connection");
        let exchange = async {
            let response = sender
                .send_request(request)
                .await
                .expect("send replay request");
            let (parts, body) = response.into_parts();
            Answer {
                status: parts.status,
                headers: parts.headers,
                body: body.collect().await.expect("read replay body").to_bytes(),
            }
        };
        tokio::select! {
            biased;
            answer = exchange => answer,
            result = connection => panic!("replay connection closed before its answer: {result:?}"),
        }
    };
    let ((), answer) =
        tokio::time::timeout(common::TIMEOUT, async { tokio::join!(server, client) })
            .await
            .expect("complete replay exchange");
    answer
}

#[tokio::test]
async fn production_http_recordings() {
    let site = Site::new();
    write_recorded_site(&site.web());
    let empty = Site::new();
    // The UI-only recorder runs without the daemon's admission layer.
    let credential_home = tempfile::tempdir().expect("replay credential home");
    break_glass::ensure_credential(credential_home.path()).expect("create replay credential");
    let credential = break_glass::credential(&break_glass::path(credential_home.path()))
        .expect("read replay credential");
    let (state, dials) = site.state("production", StartForm::NoWorker).await;
    let (empty_state, empty_dials) = empty.state("production", StartForm::NoWorker).await;
    let app = door(
        state.with_credential_home(credential_home.path().to_owned()),
        &[&RecordedProbe],
        RouteBackend::Native,
    )
    .await;
    let empty_app = door(empty_state, &[], RouteBackend::Native).await;
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind replay front door");
    let cases: Vec<_> = recordings().collect();
    assert!(cases.iter().any(|case| case.name == "root_index"));
    assert!(cases.iter().any(|case| case.name == "production_no_dist"));

    let mut differences = Vec::new();
    for case in &cases {
        let app = if case.name == "production_no_dist" {
            &empty_app
        } else {
            &app
        };
        let recorded_request = || {
            Request::builder()
                .method(
                    Method::from_bytes(case.request.method.as_bytes()).expect("recorded method"),
                )
                .uri(&case.request.path)
                .header("host", "testserver")
                .body(Body::empty())
                .expect("recorded request")
        };
        let protected = matches!(
            case.name.as_str(),
            "api_missing_post" | "memory_not_owned" | "owned_api" | "owned_mcp"
        );
        if protected {
            let anonymous = send_over_http(app, &listener, recorded_request()).await;
            if UNCLAIMED_ANONYMOUS.contains(&case.name.as_str()) {
                differences.extend(unclaimed_difference(&case.name, "anonymous", &anonymous));
            } else {
                assert_eq!(anonymous.status, StatusCode::UNAUTHORIZED, "{}", case.name);
            }
        }
        let mut request = recorded_request();
        if protected || case.name == "registered_route_wins" {
            request.headers_mut().insert(
                break_glass::HEADER,
                credential.parse().expect("replay credential header"),
            );
        }
        let answer = send_over_http(app, &listener, request).await;
        if case.name == "bridge_over_http" {
            pin_bridge_over_http_native_404(answer);
        } else if UNCLAIMED_ADMITTED.contains(&case.name.as_str()) {
            differences.extend(unclaimed_difference(&case.name, "admitted", &answer));
        } else {
            differences.extend(recording_difference(case, answer));
        }
    }
    assert_eq!(dials.load(Ordering::SeqCst), 0);
    assert_eq!(empty_dials.load(Ordering::SeqCst), 0);
    assert!(differences.is_empty(), "{}", differences.join("\n"));
}
