//! The configured and exposed `/mcp` hosts through the native mount, beside the guard verdict.
//!
//! The rows are Python's host tests (tests/servers/test_mcp_allowed_hosts.py and
//! test_mcp_admitted_hosts.py) with synthetic host names, plus the pairs where a missing
//! credential or an oversize body is answered before any host check. Each row asserts three
//! things together:
//! - the answer through a front door built with the native mount;
//! - what reached the backend: the native mount relays every admitted request whole, so a
//!   relayed row reaches it once with its Host and Origin unchanged, and Python's own Host
//!   and Origin checks answer it;
//! - the native guard verdict for the same request under the same allowance.
//!
//! The backend here stands in for Python: for each relayed row it answers the status and
//! body Python gives that request (the status from Python's test, the body from the MCP SDK's
//! answer), so a relayed row shows that the mount passes Python's answer through unchanged.
//! The front door's own answers (401 for no credential, 413 for an oversize body from an API
//! key) reach no backend.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, Request, Response};
use bytes::Bytes;
use gobby_core::admission::LOGIN_GUIDANCE;
use gobby_core::api_key_format;
use gobby_daemon::front_door::auth::{AuthState, KeyIdentity, KeyResolver, ResolveFuture};
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::routes::{FAMILIES, RouteTable};
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_daemon::mcp::guards::{AnswerBody, Exposure, ExposureMode, SdkAnswer, Verdict, legacy};
use gobby_daemon::mcp::surface::{BODY_CAP, GatewayMount};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1 as server_http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde_json::json;
use tokio::net::TcpListener;

use crate::mcp_runtime::host_policy_at_start;

/// The bind host of Python's host tests (the bootstrap default).
const BIND: &str = "127.0.0.1";

/// A name the configuration admits.
const LISTED: &str = "node.example.test";

/// The node name a fake Tailscale read answers while `/mcp` is exposed.
const NODE: &str = "tailnode.example.test";

/// A name nothing admits.
const ATTACKER: &str = "attacker.example.test";

const PEER: &str = "127.0.0.1:4000";

/// A representative SDK answer to an `initialize`, as Python streams it.
const PYTHON_OK: &str =
    "event: message\r\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\r\n\r\n";

/// Accepts any well-formed key and names one fixed identity.
struct AnyKey;

impl KeyResolver for AnyKey {
    fn resolve<'a>(&'a self, _key_hash: &'a str) -> ResolveFuture<'a> {
        Box::pin(async {
            Ok(Some(KeyIdentity {
                user_id: "user-1".into(),
                machine_id: "machine-1".into(),
                key_id: "key-1".into(),
            }))
        })
    }
}

/// An answer reduced to what the rows compare: status, content type and body.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Answer {
    status: u16,
    content_type: Option<String>,
    body: String,
}

impl Answer {
    fn new(status: u16, content_type: Option<&str>, body: &str) -> Self {
        Self {
            status,
            content_type: content_type.map(str::to_owned),
            body: body.to_owned(),
        }
    }
}

/// Python's answer that a row's backend gives, and what the front door answers instead.
#[derive(Debug, Clone)]
enum Python {
    /// Python answers this, and the request reaches it once.
    Relayed(Answer),
    /// The front door answers this itself, as Python does before its host checks, and the
    /// request reaches no backend.
    FrontDoor(Answer),
}

/// The Host and Origin a backend received.
type Seen = Arc<Mutex<Vec<(Option<String>, Option<String>)>>>;

/// A backend that records each request's Host and Origin and answers `answer`.
async fn oracle(answer: Answer) -> (SocketAddr, Seen) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a backend");
    let addr = listener.local_addr().expect("the backend address");
    let seen: Seen = Arc::default();
    let record = Arc::clone(&seen);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let record = Arc::clone(&record);
            let answer = answer.clone();
            tokio::spawn(async move {
                let service = service_fn(move |request: Request<Incoming>| {
                    let record = Arc::clone(&record);
                    let answer = answer.clone();
                    async move {
                        let (parts, body) = request.into_parts();
                        let _ = body.collect().await;
                        let header = |name: &str| {
                            parts
                                .headers
                                .get(name)
                                .map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned())
                        };
                        record
                            .lock()
                            .expect("backend record")
                            .push((header("host"), header("origin")));
                        let mut builder = Response::builder().status(answer.status);
                        if let Some(content_type) = &answer.content_type {
                            builder = builder.header("content-type", content_type);
                        }
                        Ok::<_, Infallible>(
                            builder
                                .body(Full::new(Bytes::from(answer.body)))
                                .expect("an answer"),
                        )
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

fn native_door(backend: SocketAddr) -> FrontDoor {
    let resolver: Option<Arc<dyn KeyResolver>> = Some(Arc::new(AnyKey));
    let auth = Arc::new(
        AuthState::new("boot-secret".into(), resolver, PathBuf::new()).expect("auth state"),
    );
    let state = FrontDoorState::new(backend, BackendState::Down, auth);
    let families = GatewayMount::Native.families(FAMILIES);
    let table = RouteTable::new(&families, &BTreeMap::new(), &state);
    FrontDoor::new(state, table)
}

/// An `initialize`, padded past the SDK's 4 MiB limit when `oversize`.
fn initialize(oversize: bool) -> Vec<u8> {
    let head = br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"host-allowlist-test","version":"0"},"pad":""#;
    let tail = br#""}}"#;
    let mut body = head.to_vec();
    if oversize {
        body.resize(BODY_CAP + 1 - tail.len(), b'x');
    }
    body.extend_from_slice(tail);
    body
}

/// One row: the configuration, the request, Python's answer, and the guard verdict.
struct Case {
    label: &'static str,
    configured: &'static [&'static str],
    exposure: Exposure,
    host: &'static str,
    origin: Option<&'static str>,
    bearer: bool,
    oversize: bool,
    python: Python,
    verdict: Verdict,
}

impl Case {
    fn headers(&self, bearer: &str) -> HeaderMap {
        let mut pairs = vec![
            ("host", self.host),
            ("accept", "application/json, text/event-stream"),
            ("content-type", "application/json"),
        ];
        if self.bearer {
            pairs.push(("authorization", bearer));
        }
        if let Some(origin) = self.origin {
            pairs.push(("origin", origin));
        }
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.append(
                HeaderName::from_bytes(name.as_bytes()).expect("a header name"),
                HeaderValue::from_str(value).expect("a header value"),
            );
        }
        map
    }

    /// The native guard verdict under the host policy a native runtime builds when it starts
    /// over this row's configuration, with the node name read by a fake that answers
    /// [`NODE`].
    async fn guard(&self, headers: &HeaderMap, body: &[u8]) -> Verdict {
        let mode = match self.exposure.mode {
            ExposureMode::Off => "off",
            ExposureMode::Tailnet => "tailnet",
            ExposureMode::Funnel => "funnel",
        };
        let values = json!({
            "mcp_allowed_hosts": self.configured,
            "mcp_exposure.mode": mode,
            "mcp_exposure.port": self.exposure.port,
        });
        let policy = host_policy_at_start(BIND, values, Some(NODE)).await;
        legacy(policy.as_ref(), &Method::POST, headers, body)
    }

    /// What the row observes: the door's answer, what the backend received, the verdict.
    async fn observe(&self) -> Observation {
        let backend_answer = match &self.python {
            Python::Relayed(answer) | Python::FrontDoor(answer) => answer.clone(),
        };
        let (backend, seen) = oracle(backend_answer).await;
        let door = native_door(backend);
        let bearer = format!("Bearer {}", api_key_format::generate());
        let headers = self.headers(&bearer);
        let body = initialize(self.oversize);
        let verdict = self.guard(&headers, &body).await;
        let mut request = Request::builder()
            .method(Method::POST)
            .uri("/mcp")
            .body(Body::from(body.clone()))
            .expect("a request");
        *request.headers_mut() = headers;
        request
            .headers_mut()
            .insert("content-length", HeaderValue::from(body.len()));
        let peer: SocketAddr = PEER.parse().expect("a fixture peer");
        let response =
            tokio::time::timeout(Duration::from_secs(30), door.handle(request, peer, false))
                .await
                .expect("the front door answers");
        let status = response.status().as_u16();
        let content_type = response
            .headers()
            .get("content-type")
            .map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned());
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("the answer body")
            .to_bytes();
        let answer = Answer {
            status,
            content_type,
            body: String::from_utf8_lossy(&bytes).into_owned(),
        };
        let received = std::mem::take(&mut *seen.lock().expect("backend record"));
        (answer, received, verdict)
    }

    fn expected(&self) -> Observation {
        match &self.python {
            Python::Relayed(answer) => (
                answer.clone(),
                vec![(Some(self.host.to_owned()), self.origin.map(str::to_owned))],
                self.verdict.clone(),
            ),
            Python::FrontDoor(answer) => (answer.clone(), Vec::new(), self.verdict.clone()),
        }
    }
}

type Observation = (Answer, Vec<(Option<String>, Option<String>)>, Verdict);

type Labelled = Vec<(&'static str, Observation)>;

/// Each row's observation beside its expectation, by label.
async fn run(cases: Vec<Case>) -> (Labelled, Labelled) {
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for case in &cases {
        observed.push((case.label, case.observe().await));
        expected.push((case.label, case.expected()));
    }
    (observed, expected)
}

const OFF: Exposure = Exposure {
    mode: ExposureMode::Off,
    port: 443,
};

const FUNNEL: Exposure = Exposure {
    mode: ExposureMode::Funnel,
    port: 443,
};

fn python_ok() -> Python {
    Python::Relayed(Answer::new(200, Some("text/event-stream"), PYTHON_OK))
}

fn python_bad_host() -> Python {
    Python::Relayed(Answer::new(421, None, "Invalid Host header"))
}

fn python_bad_origin() -> Python {
    Python::Relayed(Answer::new(403, None, "Invalid Origin header"))
}

/// Python's 401 for `/mcp` with no credential, which the front door gives itself.
fn no_credential() -> Python {
    let body = json!({"error": LOGIN_GUIDANCE, "code": "missing_auth"}).to_string();
    Python::FrontDoor(Answer::new(401, Some("application/json"), &body))
}

/// The SDK's 413, which the native mount gives an API key itself.
fn too_large() -> Python {
    Python::FrontDoor(Answer::new(413, None, "Request body too large"))
}

fn text(status: u16, body: &str) -> Verdict {
    Verdict::Answer(SdkAnswer {
        status,
        content_type: None,
        allow: None,
        body: AnswerBody::Text(body.to_owned()),
    })
}

fn bad_host() -> Verdict {
    text(421, "Invalid Host header")
}

fn bad_origin() -> Verdict {
    text(403, "Invalid Origin header")
}

/// A row with a bearer, no Origin and a body within the limit.
fn case(
    label: &'static str,
    configured: &'static [&'static str],
    exposure: Exposure,
    host: &'static str,
    python: Python,
    verdict: Verdict,
) -> Case {
    Case {
        label,
        configured,
        exposure,
        host,
        origin: None,
        bearer: true,
        oversize: false,
        python,
        verdict,
    }
}

#[tokio::test]
async fn configured_hosts_through_the_native_mount_answer_as_python_and_the_guard() {
    let (observed, expected) = run(vec![
        case(
            "listed host",
            &[LISTED],
            OFF,
            LISTED,
            python_ok(),
            Verdict::Pass,
        ),
        case(
            "unlisted host",
            &[LISTED],
            OFF,
            ATTACKER,
            python_bad_host(),
            bad_host(),
        ),
        case(
            "nothing listed, a tailnet name",
            &[],
            OFF,
            LISTED,
            python_bad_host(),
            bad_host(),
        ),
        case(
            "nothing listed, loopback",
            &[],
            OFF,
            "127.0.0.1:60887",
            python_ok(),
            Verdict::Pass,
        ),
        case(
            "loopback beside a listed host",
            &[LISTED],
            OFF,
            "localhost:60887",
            python_ok(),
            Verdict::Pass,
        ),
        case(
            "port wildcard, any port",
            &["node.example.test:*"],
            OFF,
            "node.example.test:8443",
            python_ok(),
            Verdict::Pass,
        ),
        Case {
            origin: Some("https://node.example.test"),
            ..case(
                "the listed host's https origin",
                &[LISTED],
                OFF,
                LISTED,
                python_ok(),
                Verdict::Pass,
            )
        },
        Case {
            origin: Some("https://attacker.example.test"),
            ..case(
                "a foreign origin",
                &[LISTED],
                OFF,
                LISTED,
                python_bad_origin(),
                bad_origin(),
            )
        },
    ])
    .await;
    assert_eq!(observed, expected);
}

#[tokio::test]
async fn the_exposed_node_name_through_the_native_mount_answers_as_python_and_the_guard() {
    let (observed, expected) = run(vec![
        case(
            "the node name",
            &[],
            FUNNEL,
            NODE,
            python_ok(),
            Verdict::Pass,
        ),
        case(
            "another host",
            &[],
            FUNNEL,
            ATTACKER,
            python_bad_host(),
            bad_host(),
        ),
        case(
            "the node name with :443",
            &[],
            FUNNEL,
            "tailnode.example.test:443",
            python_bad_host(),
            bad_host(),
        ),
        case(
            "the node name, not exposed",
            &[],
            OFF,
            NODE,
            python_bad_host(),
            bad_host(),
        ),
    ])
    .await;
    assert_eq!(observed, expected);
}

/// A missing credential is answered before the size and host checks, and an oversize body
/// from an API key before the host checks, so these answers never depend on the host; the
/// guard verdict is what the host checks would decide after them.
#[tokio::test]
async fn no_credential_and_oversize_answers_come_before_any_host_check() {
    let unauthenticated = |label, exposure, host, verdict| Case {
        bearer: false,
        ..case(label, &[LISTED], exposure, host, no_credential(), verdict)
    };
    let oversize = |label, bearer, host, python, verdict| Case {
        bearer,
        oversize: true,
        ..case(label, &[LISTED], OFF, host, python, verdict)
    };
    let (observed, expected) = run(vec![
        unauthenticated("listed host, no credential", OFF, LISTED, Verdict::Pass),
        unauthenticated("node name, no credential", FUNNEL, NODE, Verdict::Pass),
        unauthenticated("unlisted host, no credential", OFF, ATTACKER, bad_host()),
        oversize(
            "listed host, oversize",
            true,
            LISTED,
            too_large(),
            Verdict::Pass,
        ),
        oversize(
            "unlisted host, oversize",
            true,
            ATTACKER,
            too_large(),
            bad_host(),
        ),
        oversize(
            "unlisted host, oversize, no credential",
            false,
            ATTACKER,
            no_credential(),
            bad_host(),
        ),
    ])
    .await;
    assert_eq!(observed, expected);
}
