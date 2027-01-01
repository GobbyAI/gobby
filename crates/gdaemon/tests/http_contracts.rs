//! Replays the HTTP contract corpus (`tests/contracts/http/`) through `gdaemon serve`.
//!
//! The loader, secret redaction, masks, and response normalization mirror
//! `tests/contracts/http_corpus.py`, so both harnesses compare like with like.
//! Each case replays in its declared `backend` state: `up` against a case-driven stub
//! backend, `down` against `common::refused_addr`, which refuses connections at once.

use super::common;
use super::http_replay::Door;

use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use common::{TIMEOUT, refused_addr};
use gobby_core::bootstrap::RouteBackend;
use gobby_daemon::front_door::FrontDoorState;
use gobby_daemon::front_door::compare::{Outcome, WaiverRef};
use gobby_daemon::front_door::health::{HealthFamily, SERVED_BY_HEADER};
use gobby_daemon::front_door::routes::{FAMILIES, RouteFamily, unimplemented_families};
use gobby_daemon::front_door::waivers::{WaiverManifest, is_native_extension, surface_matches};
use gobby_daemon::serve::{PublicListener, serve};
use gobby_projects::PROJECTS;
use gobby_test_support::corpus_v2::{
    CORPUS_DIR, RESPONSE_HEADER_ALLOWLIST, apply_masks, cite_http_fixtures, http_cited_citations,
    is_json, load_all_cases, load_manifest, normalized_response, read_json, redact_secrets,
    request_target, waivers_with_http_cited,
};
use gobby_test_support::listeners::{bind_loopback, local_addr};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::header::HeaderMap;
use hyper::server::conn::http1 as server_http1;
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use serde_json::{Map, Value, json};
use tokio::net::TcpStream;

#[path = "sessions_contract.rs"]
mod sessions_contract;
#[cfg(unix)]
#[path = "sessions_family.rs"]
mod sessions_family;

/// The gdaemon-authored family: its typed 503 covers every proxied path, so it is not
/// a `RouteFamily` and the parity precheck exempts it.
const SYNTHETIC_FAMILY: &str = "front_door";
const NATIVE_CHALLENGE_FAMILY: &str = "runtime_challenge";

mod proxy_admission {
    use std::sync::atomic::Ordering;

    use axum::{Router, body::Body};
    use gobby_daemon::front_door::FrontDoor;
    use gobby_daemon::front_door::auth::AuthState;
    use gobby_daemon::front_door::health::BackendState;
    use gobby_daemon::front_door::proxy::{self, ProxyClient};
    use gobby_daemon::front_door::routes::RouteTable;
    use gobby_daemon::startup::StartForm;
    use hyper::StatusCode;

    use super::{
        Arc, BTreeMap, BodyExt, Bytes, FAMILIES, FrontDoorState, Request, RouteBackend,
        RouteFamily, SocketAddr, common,
    };

    const PROXY_PATHS: [&str; 4] = [
        "/api/projects",
        "/api/files/tree",
        "/api/chat/attachments/probe/content",
        "/api/proxy-probe/item",
    ];
    const BAD_BEARER: Option<&str> = Some("Bearer not-a-key");

    struct ProxyProbe;

    impl RouteFamily<FrontDoorState> for ProxyProbe {
        fn name(&self) -> &'static str {
            "proxy-probe"
        }

        fn prefixes(&self) -> &'static [&'static str] {
            &["/api/proxy-probe"]
        }

        fn router(&self) -> Router<FrontDoorState> {
            Router::new()
        }

        fn default_backend(&self) -> RouteBackend {
            RouteBackend::Proxy
        }
    }

    fn proxy_door(target: SocketAddr, client: ProxyClient) -> FrontDoor {
        let auth = AuthState::new("boot-secret".into(), None, Default::default()).expect("auth");
        let mut state = FrontDoorState::new(target, BackendState::Down, Arc::new(auth));
        state.client = client;
        let mut families = FAMILIES.to_vec();
        families.push(&ProxyProbe);
        let table = RouteTable::new(&families, &BTreeMap::new(), &state);
        FrontDoor::new(state, table)
    }

    async fn response(
        door: &FrontDoor,
        path: &str,
        authorization: Option<&str>,
    ) -> (StatusCode, Bytes) {
        let mut request = Request::get(path);
        if let Some(authorization) = authorization {
            request = request.header("authorization", authorization);
        }
        let request = request.body(Body::empty()).expect("request");
        let peer = "127.0.0.1:1234".parse().expect("peer");
        let response = door.handle(request, peer, false).await;
        let status = response.status();
        let body = response
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes();
        (status, body)
    }

    #[tokio::test]
    async fn proxy_without_worker_refuses_bad_credentials() {
        let (target, dialed) = common::recording_listener("127.0.0.1:0".parse().unwrap()).await;
        let door = proxy_door(target, proxy::client_for(StartForm::NoWorker));
        let (status, refusal) = response(&door, "/api/unclaimed-probe", BAD_BEARER).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        let mut responses = Vec::new();
        for path in PROXY_PATHS {
            responses.push((path, response(&door, path, BAD_BEARER).await));
        }
        assert_eq!(dialed.load(Ordering::SeqCst), 0);
        assert_eq!(
            responses,
            PROXY_PATHS.map(|path| (path, (status, refusal.clone())))
        );
    }

    #[tokio::test]
    async fn proxy_without_worker_keeps_unavailable_when_no_credential_is_presented() {
        let (target, dialed) = common::recording_listener("127.0.0.1:0".parse().unwrap()).await;
        let door = proxy_door(target, proxy::client_for(StartForm::NoWorker));

        for path in PROXY_PATHS {
            let (status, _) = response(&door, path, None).await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{path}");
        }
        assert_eq!(dialed.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn worker_proxy_leaves_presented_credentials_to_the_backend() {
        let (target, dialed) = common::recording_listener("127.0.0.1:0".parse().unwrap()).await;
        let door = proxy_door(target, proxy::client());

        for (index, path) in PROXY_PATHS.into_iter().enumerate() {
            let (status, body) = response(&door, path, BAD_BEARER).await;
            assert_eq!(
                (status, body.as_ref()),
                (StatusCode::OK, b"recorded".as_slice()),
                "{path}"
            );
            assert_eq!(dialed.load(Ordering::SeqCst), index + 1, "{path}");
        }
    }
}

fn family_field<'a>(manifest: &'a Value, family: &str, field: &str) -> &'a str {
    manifest["families"][family][field]
        .as_str()
        .unwrap_or_else(|| panic!("family {family:?} has no {field}"))
}

fn parity(value: &str) -> RouteBackend {
    match value {
        "proxy" => RouteBackend::Proxy,
        "native" => RouteBackend::Native,
        other => panic!("unknown parity {other:?}"),
    }
}

/// What the stub backend received.
struct Seen {
    method: String,
    target: String,
    headers: HeaderMap,
    body: Bytes,
}

type SeenLog = Arc<Mutex<Vec<Seen>>>;

fn recorded_response(recorded: &Value) -> Response<Full<Bytes>> {
    let status = u16::try_from(recorded["status"].as_u64().expect("recorded status"))
        .expect("status fits u16");
    let headers = recorded["headers"].as_object().expect("recorded headers");
    let mut builder = Response::builder().status(status);
    for (name, value) in headers {
        builder = builder.header(name, value.as_str().expect("header value"));
    }
    let content_type = headers.get("content-type").and_then(Value::as_str);
    let body = match &recorded["body"] {
        Value::Null => Bytes::new(),
        Value::String(text) if !is_json(content_type) => Bytes::from(text.clone()),
        body => Bytes::from(serde_json::to_vec(body).expect("serialize body")),
    };
    builder.body(Full::new(body)).expect("recorded response")
}

/// A loopback backend that logs every request and answers with the case's recording.
async fn stub_backend(case: &Value) -> (SocketAddr, SeenLog) {
    let listener = bind_loopback(0).await.expect("bind stub");
    let addr = local_addr(&listener).expect("stub addr");
    let seen: SeenLog = Arc::default();
    let log = Arc::clone(&seen);
    let recorded = case.get("response").cloned();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let log = Arc::clone(&log);
            let recorded = recorded.clone();
            tokio::spawn(async move {
                let service = service_fn(move |request: Request<Incoming>| {
                    let log = Arc::clone(&log);
                    // Native-only cases have no Python response to synthesize.
                    // Unexpected forwarding is recorded and fails the runner.
                    let response = recorded.as_ref().map_or_else(
                        || {
                            Response::builder()
                                .status(500)
                                .body(Full::new(Bytes::new()))
                                .expect("unexpected backend response")
                        },
                        recorded_response,
                    );
                    async move {
                        let (parts, body) = request.into_parts();
                        let body = body.collect().await.expect("request body").to_bytes();
                        log.lock().expect("seen log").push(Seen {
                            method: parts.method.to_string(),
                            target: parts.uri.to_string(),
                            headers: parts.headers,
                            body,
                        });
                        Ok::<_, Infallible>(response)
                    }
                });
                let _ = server_http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    (addr, seen)
}

async fn start_front_door(
    backend: SocketAddr,
    routes: BTreeMap<String, RouteBackend>,
) -> SocketAddr {
    let home = tempfile::tempdir().expect("bootstrap home");
    let bootstrap_path = home.path().join("bootstrap.yaml");
    std::fs::write(
        &bootstrap_path,
        "database_url: postgresql://test@127.0.0.1/test\napi_key: corpus-test-api-key\n",
    )
    .expect("write bootstrap");
    let listener = bind_loopback(0).await.expect("bind front door");
    let addr = local_addr(&listener).expect("front door addr");
    tokio::spawn(async move {
        let _home = home;
        serve(
            vec![PublicListener {
                listener,
                backend,
                ws_listener: false,
            }],
            &routes,
            None,
            Arc::new(
                gobby_daemon::front_door::auth::AuthState::new(
                    "test-secret".into(),
                    None,
                    bootstrap_path,
                )
                .expect("auth"),
            ),
            std::future::pending(),
        )
        .await
        .expect("front door serve");
    });
    addr
}

/// Send the case's request through the front door; return its normalized response and
/// the raw response headers.
async fn replay(front_door: SocketAddr, case: &Value) -> (Value, HeaderMap) {
    let request = &case["request"];
    let mut builder = Request::builder()
        .method(request["method"].as_str().expect("request method"))
        .uri(request_target(request))
        .header("host", "localhost");
    for (name, value) in request["headers"].as_object().expect("request headers") {
        builder = builder.header(name, value.as_str().expect("header value"));
    }
    let body = match &request["body"] {
        Value::Null => Bytes::new(),
        body => {
            builder = builder.header("content-type", "application/json");
            Bytes::from(serde_json::to_vec(body).expect("serialize request body"))
        }
    };
    let request = builder.body(Full::new(body)).expect("request");

    let stream = TcpStream::connect(front_door)
        .await
        .expect("connect front door");
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .expect("client handshake");
    tokio::spawn(connection);
    let response = tokio::time::timeout(TIMEOUT, sender.send_request(request))
        .await
        .expect("response timed out")
        .expect("send request");

    let (parts, body) = response.into_parts();
    let body = body.collect().await.expect("response body").to_bytes();
    let content_type = parts
        .headers
        .get("content-type")
        .map(|value| value.to_str().expect("content-type is text"));
    let body = if body.is_empty() {
        Value::Null
    } else if is_json(content_type) {
        serde_json::from_slice(&body).expect("json response body")
    } else {
        Value::String(String::from_utf8(body.to_vec()).expect("utf-8 response body"))
    };
    let headers: Map<String, Value> = RESPONSE_HEADER_ALLOWLIST
        .iter()
        .filter_map(|name| {
            let value = parts.headers.get(*name)?;
            let value = value.to_str().expect("allowlisted header is text");
            Some(((*name).to_owned(), Value::String(value.to_owned())))
        })
        .collect();
    let captured = json!({
        "response": {"status": parts.status.as_u16(), "headers": headers, "body": body},
    });
    (normalized_response(captured, &case["mask"]), parts.headers)
}

fn expected_response(case: &Value) -> Value {
    normalized_response(case.clone(), &case["mask"])
}

/// Assert the stub received exactly the case's request.
fn assert_request_unchanged(case: &Value, seen: &SeenLog) {
    let name = case["name"].as_str().expect("case name");
    let request = &case["request"];
    let seen = seen.lock().expect("seen log");
    assert_eq!(seen.len(), 1, "{name}: stub request count");
    let seen = &seen[0];
    assert_eq!(
        seen.method,
        request["method"].as_str().expect("method"),
        "{name}"
    );
    assert_eq!(seen.target, request_target(request), "{name}");
    for (header, value) in request["headers"].as_object().expect("request headers") {
        let received = seen
            .headers
            .get(header.to_ascii_lowercase())
            .map(|value| value.to_str().expect("header is text"));
        assert_eq!(received, value.as_str(), "{name}: request header {header}");
    }
    match &request["body"] {
        Value::Null => assert!(seen.body.is_empty(), "{name}: request body"),
        body => {
            let received: Value = serde_json::from_slice(&seen.body).expect("json request body");
            assert_eq!(&received, body, "{name}: request body");
        }
    }
}

/// The backend a case replays against, held until its assertions finish.
enum CaseBackend {
    /// The case-driven stub, with the requests it received.
    Up(SeenLog),
    /// A refused address. A bound, never-listening socket is not one on macOS: its
    /// dials time out after about 8 s instead of being refused.
    Down,
}

/// Replay `case` through a front door whose backend is in the case's declared state, assert
/// the normalized response, and return the response headers.
///
/// The routes map holds the case's `{family: parity}`; the synthetic `front_door` family
/// keeps it empty so the request takes the proxy fallback.
struct ReplayResult {
    headers: HeaderMap,
    outcome: Outcome,
    waiver: Option<WaiverRef>,
}

async fn replay_in_declared_backend_state(
    manifest: &Value,
    case: &Value,
    waivers: &WaiverManifest,
) -> ReplayResult {
    let name = case["name"].as_str().expect("case name");
    let (expected, outcome, waiver) = if let Some(id) = case.get("waiver") {
        let id = id.as_str().expect("waiver id must be text");
        let entry = waivers
            .get(id)
            .unwrap_or_else(|| panic!("{name}: unknown waiver {id}"));
        assert!(
            surface_matches(
                &entry.surface,
                case["request"]["method"].as_str().expect("request method"),
                case["request"]["path"].as_str().expect("request path"),
            ),
            "{name}: request does not match waiver surface {}",
            entry.surface
        );
        let native_extension = is_native_extension(id);
        assert!(
            !native_extension || case.get("response").is_none(),
            "{name}: native-extension cannot cite a Python response"
        );
        let native = case
            .get("native_response")
            .filter(|response| response.is_object())
            .unwrap_or_else(|| panic!("{name}: waived case requires native_response"));
        (
            normalized_response(json!({"response": native}), &case["mask"]),
            if native_extension {
                Outcome::NativeExtension
            } else {
                Outcome::Waived
            },
            Some(WaiverRef {
                id: id.to_owned(),
                decision: entry.decision.clone(),
            }),
        )
    } else {
        assert!(
            case.get("response").is_some(),
            "{name}: no Python response and no waiver"
        );
        (expected_response(case), Outcome::Match, None)
    };
    let (backend_addr, backend) = if case["backend"] == "up" {
        let (addr, seen) = stub_backend(case).await;
        (addr, CaseBackend::Up(seen))
    } else {
        (refused_addr().await, CaseBackend::Down)
    };
    let family = case["family"].as_str().expect("case family");
    let routes = if matches!(family, SYNTHETIC_FAMILY | NATIVE_CHALLENGE_FAMILY) {
        BTreeMap::new()
    } else {
        let backend = parity(family_field(manifest, family, "parity"));
        // A proxy family forwards every request unchanged, so the live family whose prefix
        // owns the request path is proxied with it, whatever its compiled default (#27132).
        let owner = (backend == RouteBackend::Proxy)
            .then(|| {
                Door::compiled().path_owner(case["request"]["path"].as_str().expect("request path"))
            })
            .flatten();
        [Some(family), owner]
            .into_iter()
            .flatten()
            .map(|name| (name.to_owned(), backend))
            .collect()
    };
    let front_door = start_front_door(backend_addr, routes).await;

    let (actual, headers) = replay(front_door, case).await;

    let contract = if waiver.is_some() {
        "native contract"
    } else {
        "Python response"
    };
    assert_eq!(actual, expected, "{name}: {contract}");
    match backend {
        CaseBackend::Up(seen)
            if family == NATIVE_CHALLENGE_FAMILY || outcome == Outcome::NativeExtension =>
        {
            assert!(
                seen.lock().expect("seen log").is_empty(),
                "{name}: native-only request reached Python"
            );
        }
        CaseBackend::Up(seen) => assert_request_unchanged(case, &seen),
        CaseBackend::Down => {}
    }
    if let Some(citation) = &waiver {
        let label = if outcome == Outcome::NativeExtension {
            "native-extension"
        } else {
            "Waived"
        };
        println!(
            "{name}: {label} waiver={} decision={}",
            citation.id, citation.decision
        );
    }
    ReplayResult {
        headers,
        outcome,
        waiver,
    }
}

/// Whether a family serves requests itself. Router routes always count. Route claims count
/// only when the family's compiled default backend is Native: under a Proxy default the
/// front door never consults a claim, so the family serves nothing natively yet.
fn has_native_surface(family: &dyn RouteFamily<FrontDoorState>) -> bool {
    family.router().has_routes()
        || (family.default_backend() == RouteBackend::Native && !family.route_claims().is_empty())
}

/// Every parity violation between the manifest and the families gdaemon registers.
///
/// Each registered family declares "native" or "proxy". A "native" family needs corpus
/// cases. A "proxy" family forwards every request unchanged and needs none, so "proxy"
/// is refused for a family with router routes or route claims.
fn parity_violations(
    manifest_families: &Map<String, Value>,
    case_families: &BTreeSet<String>,
    families: &[&dyn RouteFamily<FrontDoorState>],
) -> Vec<String> {
    let mut violations = Vec::new();
    for family in families {
        let name = family.name();
        let declared = manifest_families
            .get(name)
            .and_then(|entry| entry["parity"].as_str());
        match declared {
            Some("native") => {
                if !case_families.contains(name) {
                    violations.push(format!("{name}: registered family has no corpus case"));
                }
            }
            Some("proxy") if !has_native_surface(*family) => {}
            Some("proxy") => violations.push(format!(
                "{name}: registered family has parity Some(\"proxy\") but serves native routes"
            )),
            other => violations.push(format!(
                "{name}: registered family has parity {other:?}, expected \"native\" or \"proxy\""
            )),
        }
    }
    let routes: BTreeMap<String, RouteBackend> = manifest_families
        .iter()
        .filter(|(name, _)| !matches!(name.as_str(), SYNTHETIC_FAMILY | NATIVE_CHALLENGE_FAMILY))
        .map(|(name, entry)| {
            let declared = entry["parity"].as_str().expect("family parity");
            (name.clone(), parity(declared))
        })
        .collect();
    for name in unimplemented_families(families, &routes) {
        violations.push(format!(
            "{name}: native parity but gdaemon registers no such family"
        ));
    }
    violations
}

#[tokio::test]
async fn cases_replay_in_declared_backend_state() {
    let manifest = load_manifest();
    // The committed manifest plus the D48 fixture copies of entries whose surface is not yet
    // activated, each with its citation written into the recorded case.
    let waivers = WaiverManifest::parse(&waivers_with_http_cited()).expect("waiver manifest");
    let mut cases = load_all_cases(&manifest);
    cite_http_fixtures(&mut cases);
    for state in ["up", "down"] {
        assert!(
            cases.iter().any(|case| case["backend"] == state),
            "the corpus has no {state} case"
        );
    }
    // Each case runs in its own task, so one run names every failing case. A failing case prints
    // its own assertion.
    let (manifest, waivers) = (Arc::new(manifest), Arc::new(waivers));
    let mut failed = Vec::new();
    for case in cases {
        let name = case["name"].as_str().expect("case name").to_owned();
        let (manifest, waivers) = (manifest.clone(), waivers.clone());
        let replay = tokio::spawn(async move {
            replay_in_declared_backend_state(&manifest, &case, &waivers).await;
        });
        if replay.await.is_err() {
            failed.push(name);
        }
    }
    assert_eq!(failed, Vec::<String>::new(), "the failing cases");
}

/// The fixture citations are exactly the ones this change set holds. A new fixture citation
/// changes this list on purpose; its activation commit deletes the entry and empties the list.
#[test]
fn http_cited_citations_are_pinned() {
    let names: Vec<String> = http_cited_citations().keys().cloned().collect();
    assert_eq!(names, ["terminal_backend_down"]);
}

/// Each fixture citation names a corpus case that cites no committed waiver, cites a fixture
/// entry absent from the committed manifest, and matches that entry's surface. Once the
/// activation commit moves the entry into docs/contracts/parity-waivers.json, this fails and
/// tells that commit to delete the fixture copy.
#[test]
fn http_cited_fixture_stays_outside_the_committed_manifest() {
    let committed = WaiverManifest::embedded().expect("waiver manifest");
    let merged = WaiverManifest::parse(&waivers_with_http_cited()).expect("merged manifest");
    let cases = load_all_cases(&load_manifest());
    for (name, citation) in http_cited_citations() {
        let id = citation["waiver"].as_str().expect("citation waiver id");
        assert!(
            committed.get(id).is_none(),
            "{name}: {id} is in the committed manifest; delete the fixture copy"
        );
        let entry = merged
            .get(id)
            .unwrap_or_else(|| panic!("{name}: fixture entry {id} missing"));
        let case = cases
            .iter()
            .find(|case| case["name"] == name.as_str())
            .unwrap_or_else(|| panic!("{name}: no corpus case"));
        assert!(
            case.get("waiver").is_none(),
            "{name}: the case already cites a waiver"
        );
        assert!(
            surface_matches(
                &entry.surface,
                case["request"]["method"].as_str().expect("request method"),
                case["request"]["path"].as_str().expect("request path"),
            ),
            "{name}: request does not match fixture surface {}",
            entry.surface
        );
    }
}

const SEARCH_PROJECT: &str = "1135b833-e617-5e4c-b41d-f1198e9046e9";
const SEARCH_NO_SELECTOR: &str = "b662b01f-07fd-4a9a-ada1-650603daa01e";
const SEARCH_LOCAL: &str = "3b1bec02-2656-4b18-8c7f-054e6ab5faaa";
const SEARCH_FOREIGN: &str = "8dc9096c-9402-4039-9b2b-37462dcb8144";

fn search_run_database(
    home: &Path,
    disabled_home: &Path,
) -> gobby_test_support::database::RunDatabase {
    use gobby_core::postgres::connect_readwrite_without_grant;
    use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};

    let url = database_url_for_tests().expect("DATABASE_URL must name the isolated test hub");
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
        .expect("isolated test hub");
    let run = crate::fixture_database::migrated_database(&guard).expect("start run database");
    let mut client = connect_readwrite_without_grant(run.url()).expect("connect run database");
    for (home, active_values) in [
        (home, json!({"code_index.graph_enabled": false})),
        (disabled_home, json!({"code_index.enabled": false})),
    ] {
        let active = json!({
            "desired_values": {}, "active_values": active_values,
            "desired_overrides": {}, "pending_restart_keys": [], "failed_live_keys": {},
            "desired_bindings": {}, "active_bindings": {}
        });
        client
            .execute(
                "INSERT INTO config_active_state (deployment_token, revision, state)
                 VALUES ($1, 1, $2::text::jsonb)",
                &[
                    &gobby_core::grant::deployment_token(home),
                    &active.to_string(),
                ],
            )
            .expect("publish fixture config");
    }
    client
        .execute(
            "INSERT INTO code_indexed_projects (id) VALUES ($1::text::uuid), ($2::text::uuid)",
            &[&SEARCH_PROJECT, &SEARCH_NO_SELECTOR],
        )
        .expect("seed project");
    client
        .batch_execute(
            "INSERT INTO users (id, email, name, password_hash)
             VALUES (gen_random_uuid(), 'cix-search@example.invalid', 'Search fixture', 'unused')",
        )
        .expect("seed machine owner");
    for machine in [SEARCH_LOCAL, SEARCH_FOREIGN] {
        client
            .execute(
                "INSERT INTO machines (id, hostname, owner_user_id)
                 SELECT $1::text::uuid, $1::text, id FROM users
                 WHERE email = 'cix-search@example.invalid'",
                &[&machine],
            )
            .expect("seed fixture machine");
        client
            .execute(
                "INSERT INTO code_indexed_project_states (machine_id, project_id, root_path)
                 VALUES ($1::text::uuid, $2::text::uuid, $3)",
                &[
                    &machine,
                    &SEARCH_PROJECT,
                    &home.to_str().expect("fixture path"),
                ],
            )
            .expect("seed machine selector");
    }
    for (id, file, name, qualified, machine) in [
        (1, "z.rs", "Needle", "local::Needle", SEARCH_LOCAL),
        (2, "b.rs", "Needle", "local::Needle", SEARCH_LOCAL),
        (3, "c.rs", "Needlework", "local::Needlework", SEARCH_LOCAL),
        (4, "a.rs", "Alpha", "Needle::Alpha", SEARCH_LOCAL),
        (5, "s.rs", "Spaced", "local::a b", SEARCH_LOCAL),
        (6, "f.rs", "Needle", "foreign::Needle", SEARCH_FOREIGN),
    ] {
        client
            .execute(
                "WITH file AS (
                   INSERT INTO code_indexed_files
                       (id, project_id, file_path, language, content_hash, symbol_count, byte_size)
                   VALUES (gen_random_uuid(), $1::text::uuid, $2, 'rust', $2, 1, 19)
                 )
                 INSERT INTO code_symbols
                     (id, project_id, file_path, name, qualified_name, kind, language,
                      byte_start, byte_end, line_start, line_end, file_content_hash, content_hash)
                 VALUES ($3::text::uuid, $1::text::uuid, $2, $4, $5, 'function', 'rust',
                         0, 19, 1, 1, $2, $2)",
                &[
                    &SEARCH_PROJECT,
                    &file,
                    &format!("00000000-0000-0000-0000-{id:012}"),
                    &name,
                    &qualified,
                ],
            )
            .expect("seed fixture symbol");
        client
            .execute(
                "INSERT INTO code_indexed_file_states (machine_id, project_id, file_path, content_hash)
                 VALUES ($1::text::uuid, $2::text::uuid, $3, $3)",
                &[&machine, &SEARCH_PROJECT, &file],
            )
            .expect("select file version");
    }
    // The Python FTS path treats an unavailable BM25 index as no results.
    client
        .batch_execute("DROP INDEX code_symbols_search_bm25")
        .expect("force the name fallback on the isolated index");
    run
}

#[test]
fn code_index_search_fallback_matches_python() {
    let home = tempfile::tempdir().expect("fixture home");
    let disabled_home = tempfile::tempdir().expect("disabled fixture home");
    let run = search_run_database(home.path(), disabled_home.path());
    let mismatches = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime")
        .block_on(check_code_index_search_fallback(
            run.url(),
            home.path(),
            disabled_home.path(),
        ));
    run.teardown().expect("drop run database");
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

async fn check_code_index_search_fallback(
    url: &str,
    home: &Path,
    disabled_home: &Path,
) -> Vec<String> {
    use super::front_door::{door_answer, forwarding_door_with_context, forwarding_request};
    use gobby_core::family::{ConfigEpoch, ContextParts, FamilyContext, config_channel};
    use gobby_core::postgres_pool::{Pool, PoolSettings};
    use gobby_daemon::front_door::proxy;
    use gobby_daemon::websocket::broker::{BroadcastBroker, BroadcastBrokerPublisher};
    use hyper::StatusCode;

    let pool = Arc::new(
        Pool::build(
            url,
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-code-index-search-test".to_owned(),
                acquire_timeout: TIMEOUT,
            },
        )
        .expect("fixture pool"),
    );
    for home in [home, disabled_home] {
        std::fs::write(home.join("machine_id"), SEARCH_LOCAL).expect("fixture machine");
        std::fs::write(
            home.join("bootstrap.yaml"),
            format!("database_url: {url}\n"),
        )
        .expect("fixture bootstrap");
    }
    let make_context = |home: &Path| {
        let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
        FamilyContext::new(ContextParts {
            publisher: Arc::new(BroadcastBrokerPublisher::new(BroadcastBroker::default())),
            backend: None,
            lease: None,
            budget: None,
            serve_pool: Some(pool.clone()),
            config,
            home: home.to_path_buf(),
            degraded: Default::default(),
            config_publisher,
            startup: None,
            extensions: Default::default(),
        })
    };
    let (target, _) = common::recording_listener("127.0.0.1:0".parse().expect("loopback")).await;
    let door = forwarding_door_with_context(
        target,
        &[("code_index", RouteBackend::Native)],
        proxy::client(),
        make_context(home),
    );
    let disabled = forwarding_door_with_context(
        target,
        &[("code_index", RouteBackend::Native)],
        proxy::client(),
        make_context(disabled_home),
    );
    let path = "/api/code-index/graph/search";
    for (query, expected) in [
        ("q=Needle&limit=4", vec!["z.rs", "b.rs", "c.rs", "a.rs"]),
        ("q=&limit=3", vec!["a.rs", "z.rs", "b.rs"]),
        ("q=%20", vec!["s.rs"]),
    ] {
        let url = format!("{path}?project_id={SEARCH_PROJECT}&{query}");
        let (status, _, body) = door_answer(&door, forwarding_request(&url, false)).await;
        assert_eq!(status, StatusCode::OK);
        let result: Value = serde_json::from_slice(&body).expect("native search response");
        let rows = result["results"].as_array().expect("results array");
        let files: Vec<_> = rows
            .iter()
            .map(|row| row["file_path"].as_str().unwrap())
            .collect();
        assert_eq!(files, expected, "{query}");
        assert!(rows.iter().all(|row| {
            row.as_object().unwrap().len() == 7
                && row["type"] == row["kind"]
                && row["line_start"] == 1
                && row.get("signature").is_some()
                && row.get("id").is_some()
                && row.get("name").is_some()
        }));
    }

    let missing_query: Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/v3/code_index_graph_search_missing_query.json"
    ))
    .expect("REC missing-query case");
    for (suffix, status, expected) in [
        (
            "?q=Needle".to_owned(),
            StatusCode::BAD_REQUEST,
            json!({"detail":"project_id is required"}),
        ),
        (
            format!("?project_id={SEARCH_PROJECT}"),
            StatusCode::UNPROCESSABLE_ENTITY,
            missing_query["response"]["body"].clone(),
        ),
        (
            format!("?project_id={SEARCH_PROJECT}&q=Needle&limit=-1"),
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"detail":"Code graph request failed"}),
        ),
    ] {
        let (actual, _, body) =
            door_answer(&door, forwarding_request(&format!("{path}{suffix}"), false)).await;
        assert_eq!(actual, status, "{suffix}");
        assert_eq!(
            serde_json::from_slice::<Value>(&body).expect("native error"),
            expected
        );
    }

    let mut mismatches = Vec::new();
    for (door, suffix, status, body) in [
        (
            &door,
            "?project_id=not-a-uuid&q=Needle".to_owned(),
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"detail":"Code graph request failed"}),
        ),
        (
            &disabled,
            format!("?project_id={SEARCH_PROJECT}&q=Needle"),
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"detail":"Code indexer not available"}),
        ),
        (
            &door,
            format!("?project_id={SEARCH_PROJECT}&q=Needle&limit=abc"),
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"detail":[{
                "type":"int_parsing", "loc":["query","limit"],
                "msg":"Input should be a valid integer, unable to parse string as an integer",
                "input":"abc",
            }]}),
        ),
        (
            &door,
            format!("?project_id={SEARCH_NO_SELECTOR}&q=Needle"),
            StatusCode::OK,
            json!({"results": []}),
        ),
    ] {
        let (actual_status, _, actual_body) =
            door_answer(door, forwarding_request(&format!("{path}{suffix}"), false)).await;
        let actual_body: Value = serde_json::from_slice(&actual_body).expect("native JSON");
        if actual_status != status || actual_body != body {
            mismatches.push(format!(
                "{suffix}: expected {status} {body}, got {actual_status} {actual_body}"
            ));
        }
    }
    mismatches
}

#[tokio::test]
async fn code_index_default_replays_recorded_worker_responses() {
    let up: Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/v3/code_index_graph_search_ok.json"
    ))
    .expect("recorded code-index search");
    let (worker, seen) = stub_backend(&up).await;
    let default = start_front_door(worker, BTreeMap::new()).await;
    let (actual, _) = replay(default, &up).await;
    assert_eq!(actual, expected_response(&up), "{}", up["name"]);
    assert_request_unchanged(&up, &seen);

    let down: Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/http/code_index_backend_down.json"
    ))
    .expect("recorded code-index worker outage");
    let default = start_front_door(refused_addr().await, BTreeMap::new()).await;
    let (actual, _) = replay(default, &down).await;
    assert_eq!(actual, expected_response(&down), "{}", down["name"]);
}

#[tokio::test]
async fn native_health_replays_equal_up_and_down() {
    let manifest = load_manifest();
    let waivers = WaiverManifest::embedded().expect("waiver manifest");
    assert_eq!(family_field(&manifest, "health", "parity"), "native");
    let cases: Vec<Value> = load_all_cases(&manifest)
        .into_iter()
        .filter(|case| case["family"] == "health")
        .collect();
    let states: BTreeSet<&str> = cases
        .iter()
        .map(|case| case["backend"].as_str().expect("case backend"))
        .collect();
    assert_eq!(states, BTreeSet::from(["down", "up"]));

    for case in &cases {
        let result = replay_in_declared_backend_state(&manifest, case, &waivers).await;
        let headers = result.headers;

        assert_eq!(headers[SERVED_BY_HEADER], "gdaemon", "{}", case["name"]);
        if case["backend"] == "down" {
            assert_eq!(case["response"]["status"], 503, "{}", case["name"]);
        }
    }
}

fn waived_case(native_extension: bool) -> (Value, WaiverManifest) {
    // The handshake is gdaemon-authored and has no Python counterpart; health
    // exercises an intentional difference from a recorded Python response.
    let (file, id, surface) = if native_extension {
        (
            "runtime_handshake_challenge.json",
            "runtime.handshake.native-extension",
            "HTTP POST /api/runtime/handshake/challenge",
        )
    } else {
        (
            "health_backend_down.json",
            "health.api.backend-down",
            "HTTP GET /api/health",
        )
    };
    let mut case = read_json(&Path::new(CORPUS_DIR).join(file));
    case["name"] = json!("waived_http");
    case["native_response"] = case["response"].clone();
    if native_extension {
        case.as_object_mut()
            .expect("case object")
            .remove("response");
    } else {
        case["response"]["status"] = json!(599);
    }
    case["waiver"] = json!(id);
    let waivers = WaiverManifest::parse(
        &json!({"schema_version": 1, "waivers": [{
            "id": id, "surface": surface,
            "behaviour": "The case answers its native contract.", "decision": "#24963",
            "replacement": "The asserted native_response."
        }]})
        .to_string(),
    )
    .expect("fixture waiver manifest");
    (case, waivers)
}

#[tokio::test]
async fn waived_case_replays_native_contract_with_citation() {
    let (case, waivers) = waived_case(false);
    let result = replay_in_declared_backend_state(&load_manifest(), &case, &waivers).await;
    assert_eq!(result.outcome, Outcome::Waived);
    assert_eq!(
        result.waiver,
        Some(WaiverRef {
            id: "health.api.backend-down".into(),
            decision: "#24963".into(),
        })
    );
}

#[tokio::test]
async fn native_extension_replays_without_python_response() {
    let (case, waivers) = waived_case(true);
    assert!(case.get("response").is_none());
    let result = replay_in_declared_backend_state(&load_manifest(), &case, &waivers).await;
    assert_eq!(result.outcome, Outcome::NativeExtension);
    assert_eq!(
        result.waiver,
        Some(WaiverRef {
            id: "runtime.handshake.native-extension".into(),
            decision: "#24963".into(),
        })
    );
}

#[tokio::test]
#[should_panic(expected = "native contract")]
async fn waived_replay_rejects_native_contract_drift() {
    let (mut case, waivers) = waived_case(false);
    case["native_response"]["status"] = json!(598);
    replay_in_declared_backend_state(&load_manifest(), &case, &waivers).await;
}

#[tokio::test]
#[should_panic(expected = "unknown waiver")]
async fn replay_rejects_unknown_waiver() {
    let (mut case, waivers) = waived_case(false);
    case["waiver"] = json!("health.api.missing");
    replay_in_declared_backend_state(&load_manifest(), &case, &waivers).await;
}

#[tokio::test]
#[should_panic(expected = "waiver surface")]
async fn replay_rejects_wrong_waiver_surface() {
    let (mut case, waivers) = waived_case(false);
    case["request"]["method"] = json!("POST");
    replay_in_declared_backend_state(&load_manifest(), &case, &waivers).await;
}

#[tokio::test]
#[should_panic(expected = "cannot cite a Python response")]
async fn native_extension_rejects_python_response() {
    let (mut case, waivers) = waived_case(true);
    case["response"] = case["native_response"].clone();
    replay_in_declared_backend_state(&load_manifest(), &case, &waivers).await;
}

#[tokio::test]
#[should_panic(expected = "native_response")]
async fn waived_replay_requires_native_contract() {
    let (mut case, waivers) = waived_case(false);
    case.as_object_mut()
        .expect("case object")
        .remove("native_response");
    replay_in_declared_backend_state(&load_manifest(), &case, &waivers).await;
}

#[tokio::test]
#[should_panic(expected = "native contract")]
async fn native_extension_rejects_native_contract_drift() {
    let (mut case, waivers) = waived_case(true);
    case["native_response"]["status"] = json!(598);
    replay_in_declared_backend_state(&load_manifest(), &case, &waivers).await;
}

#[tokio::test]
#[should_panic(expected = "no Python response and no waiver")]
async fn native_extension_requires_a_manifest_waiver() {
    let (mut case, waivers) = waived_case(true);
    case.as_object_mut().expect("case object").remove("waiver");
    replay_in_declared_backend_state(&load_manifest(), &case, &waivers).await;
}

#[tokio::test]
#[should_panic(expected = "waiver surface")]
async fn replay_rejects_wrong_waiver_path() {
    let (mut case, waivers) = waived_case(false);
    case["request"]["path"] = json!("/api/other");
    replay_in_declared_backend_state(&load_manifest(), &case, &waivers).await;
}

#[test]
fn mask_matches_python_vector() {
    let vector = read_json(&Path::new(CORPUS_DIR).join("mask_vector.json"));
    let entries = vector.as_array().expect("mask vector entries");
    assert!(!entries.is_empty(), "mask vector has no entries");
    for entry in entries {
        let mut document = entry["input"].clone();
        redact_secrets(&mut document);
        apply_masks(&mut document, &entry["mask"]);
        assert_eq!(document, entry["expected"], "{}", entry["name"]);
    }
}

#[test]
fn every_native_family_has_corpus_cases() {
    let manifest = load_manifest();
    let mut case_families: BTreeSet<String> = load_all_cases(&manifest)
        .iter()
        .map(|case| case["family"].as_str().expect("case family").to_owned())
        .collect();
    let mut families = manifest["families"]
        .as_object()
        .expect("manifest families")
        .clone();
    let v3_path = super::http_replay::v3_manifest();
    let v3 = read_json(&v3_path);
    let v3_cases = super::http_replay::proxied_cases(&v3_path);
    // The Agents native run detail and name tests replay these Python recordings
    // from the v3 proxy corpus (gagents/tests/run_detail_route.rs).
    if ["agents_http_run_detail", "agents_http_run_name"]
        .iter()
        .all(|name| {
            v3_cases
                .iter()
                .any(|case| case.family == "agents_http" && case.name == *name)
        })
    {
        case_families.insert("agents".to_owned());
        families.insert(
            "agents".to_owned(),
            json!({"parity": "native", "origin": "python"}),
        );
    }
    // The v3 corpus records the attention routes among its `agents_http` cases.
    if v3_cases
        .iter()
        .any(|case| case.name == "agents_http_attention_roster_listed")
    {
        case_families.insert("attention".to_owned());
    }
    // The v3 corpus records the pipeline definitions GET among its `catalog_tpl` cases.
    if v3_cases
        .iter()
        .any(|case| case.name == "catalog_tpl_http_pipelines_get_ok")
    {
        case_families.insert("pipelines".to_owned());
    }
    // The mux corpus records both MCP bridge endpoints.
    if ["mux_bridge_ready_session", "mux_bridge_tool_timeouts"]
        .iter()
        .all(|name| {
            v3_cases
                .iter()
                .any(|case| case.family == "mux" && case.name == *name)
        })
    {
        case_families.insert("mcp-bridge".to_owned());
    }
    // The mux corpus records the MCP status and refresh routes.
    if ["mux_status_after_first_connect", "mux_refresh_stdio"]
        .iter()
        .all(|name| {
            v3_cases
                .iter()
                .any(|case| case.family == "mux" && case.name == *name)
        })
    {
        case_families.insert("mcp-operations".to_owned());
    }
    case_families.extend(v3_cases.into_iter().map(|case| case.family));
    // The v3 corpus records the Skills routes under its `catalog_skills` family.
    if case_families.contains("catalog_skills") {
        case_families.insert("skills".to_owned());
    }
    // The mux corpus includes the external server management cut.
    if case_families.contains("mux") {
        case_families.insert("mcp-registry".to_owned());
    }
    for (name, family) in v3["families"].as_object().expect("v3 manifest families") {
        // A proxy recording in one corpus does not undo native coverage in the other.
        if family["parity"] == "native" {
            families.insert(name.clone(), family.clone());
        } else {
            families
                .entry(name.clone())
                .or_insert_with(|| family.clone());
        }
    }

    // The schema-v2 Tasks case replays the recorded proxy response. Native Tasks parity
    // uses the schema-v3 tasks_http corpus (see tasks_read.rs and tasks_read_activation.rs).
    if case_families.contains("tasks_http") {
        families.insert(
            "tasks".to_owned(),
            json!({"parity": "native", "origin": "python"}),
        );
    }

    let violations = parity_violations(&families, &case_families, FAMILIES);

    assert!(violations.is_empty(), "parity violations: {violations:#?}");
}

#[test]
fn precheck_rejects_missing_or_mismatched_parity() {
    let registered: &[&dyn RouteFamily<FrontDoorState>] = &[&HealthFamily];
    let families = |value: Value| value.as_object().expect("families").clone();
    let cases = |names: &[&str]| -> BTreeSet<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    };

    let missing_case = parity_violations(
        &families(json!({"health": {"parity": "native", "origin": "python"}})),
        &cases(&[]),
        registered,
    );
    assert_eq!(
        missing_case,
        ["health: registered family has no corpus case"]
    );

    let proxied = parity_violations(
        &families(json!({"health": {"parity": "proxy", "origin": "python"}})),
        &cases(&["health"]),
        registered,
    );
    assert_eq!(
        proxied,
        ["health: registered family has parity Some(\"proxy\") but serves native routes"]
    );

    let unregistered = parity_violations(
        &families(json!({
            "health": {"parity": "native", "origin": "python"},
            "tasks": {"parity": "native", "origin": "python"},
            "front_door": {"parity": "native", "origin": "gdaemon"},
        })),
        &cases(&["health", "tasks", "front_door"]),
        registered,
    );
    assert_eq!(
        unregistered,
        ["tasks: native parity but gdaemon registers no such family"]
    );

    let no_surface: &[&dyn RouteFamily<FrontDoorState>] = &[&NoSurfaceFamily];

    let proxy_without_case = parity_violations(
        &families(json!({"no_surface": {"parity": "proxy", "origin": "python"}})),
        &cases(&[]),
        no_surface,
    );
    assert_eq!(proxy_without_case, Vec::<String>::new());

    let native_without_case = parity_violations(
        &families(json!({"no_surface": {"parity": "native", "origin": "python"}})),
        &cases(&[]),
        no_surface,
    );
    assert_eq!(
        native_without_case,
        ["no_surface: registered family has no corpus case"]
    );

    let absent = parity_violations(&families(json!({})), &cases(&[]), no_surface);
    assert_eq!(
        absent,
        ["no_surface: registered family has parity None, expected \"native\" or \"proxy\""]
    );

    // A family whose compiled default is Native and whose only surface is route claims
    // still serves natively, so parity "proxy" is refused for it.
    let native_claims: &[&dyn RouteFamily<FrontDoorState>] = &[&NativeClaimsFamily];
    let proxied_claims = parity_violations(
        &families(json!({"native_claims": {"parity": "proxy", "origin": "gdaemon"}})),
        &cases(&[]),
        native_claims,
    );
    assert_eq!(
        proxied_claims,
        ["native_claims: registered family has parity Some(\"proxy\") but serves native routes"]
    );
}

/// A family with no router routes and no route claims, on the Proxy default.
struct NoSurfaceFamily;

impl RouteFamily<FrontDoorState> for NoSurfaceFamily {
    fn name(&self) -> &'static str {
        "no_surface"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &[]
    }

    fn router(&self) -> axum::Router<FrontDoorState> {
        axum::Router::new()
    }
}

/// A family with no router routes, the Projects claim rows and a compiled Native default.
struct NativeClaimsFamily;

impl RouteFamily<FrontDoorState> for NativeClaimsFamily {
    fn name(&self) -> &'static str {
        "native_claims"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &[]
    }

    fn router(&self) -> axum::Router<FrontDoorState> {
        axum::Router::new()
    }

    fn default_backend(&self) -> RouteBackend {
        RouteBackend::Native
    }

    fn route_claims(&self) -> &'static [gobby_core::route_family::RouteClaim] {
        <gobby_projects::ProjectsFamily as RouteFamily<FrontDoorState>>::route_claims(&PROJECTS)
    }
}
