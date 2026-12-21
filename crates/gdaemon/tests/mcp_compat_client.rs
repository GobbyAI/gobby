//! The gateway's client for Python's loopback compatibility endpoint, against stub
//! backends.
//!
//! Every ordinary request goes through the internal caller, so the backend sees only the
//! credential the front door verified plus the per-boot proof, and never the daemon-owned
//! class header. A credential with no outbound form sends nothing. The daemon-owned
//! forward always sends one `POST` to the compatibility call path, with the body's
//! authority written from its typed argument, the proof and the class header, and no
//! credential. Replies are bounded before any body byte is read, a large reply holds one
//! of a few permits until it is dropped, and no call is ever sent twice: a refused connect
//! is unavailable, and a call whose reply is lost after it was sent may have run. A call's
//! reply body is bounded by the call's own deadline, a metadata route's by the route bound,
//! and a failed call logs one redacted warning.

use std::convert::Infallible;
use std::io::{self, Write};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, Request, Response};
use bytes::Bytes;
use gobby_core::admission::{
    Admission, AgentClaims, Caller, Confinement, InternalCall, InternalCallError, LauncherScope,
    OutboundRequest,
};
use gobby_daemon::front_door::FrontDoorState;
use gobby_daemon::front_door::auth::{AuthState, KeyIdentity};
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::internal_call::{InternalCaller, VerifiedCredential};
use gobby_daemon::mcp::authority::DaemonOwnedAuthority;
use gobby_daemon::mcp::compat_client::{
    CallReq, CompatClient, CompatError, ContextReply, ContextReq, ListReq, REQUEST_MAX_BYTES,
    SchemaReq,
};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1 as server_http1;
use hyper::service::service_fn;
use serde_json::{Value as Json, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};

/// The per-boot secret the test doors share with Python.
const SECRET: &str = "compat-client-boot-secret";
const PREFIX: &str = "/api/internal/mcp-compat";
const USER: &str = "4f000000-0000-4000-8000-0000000000a1";
const MACHINE: &str = "4f000000-0000-4000-8000-0000000000b1";
const SESSION: &str = "4f000000-0000-4000-8000-0000000000c1";
const PROJECT: &str = "4f000000-0000-4000-8000-0000000000d1";
const RUN: &str = "4f000000-0000-4000-8000-0000000000e1";
const PIPELINE: &str = "4f000000-0000-4000-8000-0000000000f1";
const AGENT_BEARER: &str = "Bearer gobby-agent-v1.eyJraW5kIjoiYWdlbnQifQ.c2ln";
/// The endpoint's context answer.
const CONTEXT_REPLY: &str = "{\"compat\":1,\"session_id\":\"4f000000-0000-4000-8000-0000000000c1\",\
     \"project_id\":\"4f000000-0000-4000-8000-0000000000d1\",\
     \"dispatch_project_id\":\"4f000000-0000-4000-8000-0000000000d1\"}";

/// One request the backend received: the method, the target, every header but `host` and
/// `content-length` (sorted), and the body.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Received {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    body: String,
}

type Seen = Arc<Mutex<Vec<Received>>>;

/// One credential class: its label, inbound parts and the headers it stamps.
type ClassRow = (&'static str, Parts, Vec<(&'static str, &'static str)>);

/// One sent call: method, target, headers and decoded body.
type SentCall = (String, String, Vec<(String, String)>, Json);

fn received(parts: &axum::http::request::Parts, body: &[u8]) -> Received {
    let mut headers: Vec<(String, String)> = parts
        .headers
        .iter()
        .filter(|(name, _)| !matches!(name.as_str(), "host" | "content-length"))
        .map(|(name, value)| {
            (
                name.as_str().to_owned(),
                String::from_utf8_lossy(value.as_bytes()).into_owned(),
            )
        })
        .collect();
    headers.sort();
    Received {
        method: parts.method.to_string(),
        target: parts
            .uri
            .path_and_query()
            .map_or_else(String::new, |value| value.as_str().to_owned()),
        headers,
        body: String::from_utf8_lossy(body).into_owned(),
    }
}

fn take(seen: &Seen) -> Vec<Received> {
    std::mem::take(&mut *seen.lock().expect("backend record"))
}

/// A backend that records every request and answers it with 200 and `reply`.
async fn recording_backend(reply: &'static str) -> (SocketAddr, Seen) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("stub backend");
    let addr = listener.local_addr().expect("stub backend address");
    let seen: Seen = Arc::default();
    let record = Arc::clone(&seen);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let record = Arc::clone(&record);
            tokio::spawn(async move {
                let service = service_fn(move |request: Request<Incoming>| {
                    let record = Arc::clone(&record);
                    async move {
                        let (parts, body) = request.into_parts();
                        let body = body
                            .collect()
                            .await
                            .map(|b| b.to_bytes())
                            .unwrap_or_default();
                        record
                            .lock()
                            .expect("backend record")
                            .push(received(&parts, &body));
                        let mut response =
                            Response::new(Full::new(Bytes::from_static(reply.as_bytes())));
                        response
                            .headers_mut()
                            .insert("content-type", HeaderValue::from_static("application/json"));
                        Ok::<_, Infallible>(response)
                    }
                });
                let _ = server_http1::Builder::new()
                    .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    (addr, seen)
}

/// What a raw backend does after it has read one whole request.
#[derive(Clone, Copy)]
enum Raw {
    /// Writes these bytes and keeps the connection open.
    Answer(&'static str),
    /// Writes these bytes and closes the connection.
    AnswerClose(&'static str),
    /// Closes the connection without answering.
    Close,
    /// Never answers.
    Hold,
    /// Writes the first bytes, waits, then writes the rest and keeps the connection open.
    Trickle(&'static str, Duration, &'static str),
}

/// A backend that reads each request through its body, counts it, then does `then`.
async fn raw_backend(then: Raw) -> (SocketAddr, Arc<Mutex<usize>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("raw backend");
    let addr = listener.local_addr().expect("raw backend address");
    let count = Arc::new(Mutex::new(0_usize));
    let counted = Arc::clone(&count);
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let counted = Arc::clone(&counted);
            tokio::spawn(async move {
                read_request(&mut stream).await;
                *counted.lock().expect("request count") += 1;
                match then {
                    Raw::Answer(bytes) => {
                        let _ = stream.write_all(bytes.as_bytes()).await;
                        tokio::time::sleep(Duration::from_secs(30)).await;
                    }
                    Raw::AnswerClose(bytes) => {
                        let _ = stream.write_all(bytes.as_bytes()).await;
                        let _ = stream.shutdown().await;
                    }
                    Raw::Close => drop(stream),
                    Raw::Hold => tokio::time::sleep(Duration::from_secs(30)).await,
                    Raw::Trickle(first, pause, rest) => {
                        let _ = stream.write_all(first.as_bytes()).await;
                        let _ = stream.flush().await;
                        tokio::time::sleep(pause).await;
                        let _ = stream.write_all(rest.as_bytes()).await;
                        tokio::time::sleep(Duration::from_secs(30)).await;
                    }
                }
            });
        }
    });
    (addr, count)
}

/// Reads one request: its head, then the body its `content-length` names.
async fn read_request(stream: &mut TcpStream) {
    let mut buffer = Vec::new();
    loop {
        let mut chunk = [0_u8; 4096];
        let read = stream.read(&mut chunk).await.unwrap_or(0);
        if read == 0 {
            return;
        }
        buffer.extend_from_slice(&chunk[..read]);
        let text = String::from_utf8_lossy(&buffer).into_owned();
        if let Some(end) = text.find("\r\n\r\n") {
            let length = text[..end]
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())?
                })
                .unwrap_or(0);
            if buffer.len() >= end + 4 + length {
                return;
            }
        }
    }
}

fn header_map(pairs: &[(&str, &str)]) -> HeaderMap {
    let mut headers = HeaderMap::new();
    for (name, value) in pairs {
        headers.append(
            HeaderName::from_bytes(name.as_bytes()).expect("a fixture header name"),
            HeaderValue::from_str(value).expect("a fixture header value"),
        );
    }
    headers
}

fn state(backend: SocketAddr) -> FrontDoorState {
    let auth = Arc::new(AuthState::new(SECRET.into(), None, Default::default()).expect("auth"));
    FrontDoorState::new(backend, BackendState::Down, auth)
}

fn caller(backend: SocketAddr) -> InternalCaller {
    InternalCaller::new(state(backend))
}

fn client(backend: SocketAddr) -> CompatClient {
    CompatClient::new(caller(backend), 1024 * 1024, 2)
}

/// Inbound parts with `admitted` and `credential`, carrying `pairs` as headers.
fn inbound(
    pairs: &[(&str, &str)],
    admitted: Option<Caller>,
    credential: Option<VerifiedCredential>,
) -> Parts {
    let mut parts = Request::new(()).into_parts().0;
    parts.headers = header_map(pairs);
    if let Some(caller) = admitted {
        parts.extensions.insert(Admission::Admitted(caller));
    }
    if let Some(credential) = credential {
        parts.extensions.insert(credential);
    }
    parts
}

fn api_key_caller() -> Caller {
    Caller::ApiKey {
        user_id: USER.into(),
        machine_id: MACHINE.into(),
        key_id: "key-1".into(),
    }
}

fn agent_caller() -> Caller {
    Caller::Agent(AgentClaims {
        kind: "agent_run".into(),
        session_id: SESSION.into(),
        project_id: PROJECT.into(),
        machine_id: MACHINE.into(),
        agent_run_id: Some(RUN.into()),
        managed_execution_id: None,
        iat: 1_700_000_000,
        exp: 1_700_003_600,
    })
}

fn api_key_inbound(pairs: &[(&str, &str)]) -> Parts {
    inbound(
        pairs,
        Some(api_key_caller()),
        Some(VerifiedCredential::ApiKey(KeyIdentity {
            user_id: USER.into(),
            machine_id: MACHINE.into(),
            key_id: "key-1".into(),
        })),
    )
}

fn agent_bound() -> [(&'static str, &'static str); 3] {
    [
        ("x-gobby-agent-run-id", RUN),
        ("x-gobby-project-id", PROJECT),
        ("x-gobby-session-id", SESSION),
    ]
}

fn agent_inbound() -> Parts {
    inbound(
        &[],
        Some(agent_caller()),
        Some(VerifiedCredential::Bearer {
            authorization: HeaderValue::from_static(AGENT_BEARER),
            bound: header_map(&agent_bound()),
        }),
    )
}

fn browser_inbound() -> Parts {
    inbound(
        &[],
        Some(Caller::Browser {
            user_id: USER.into(),
        }),
        Some(VerifiedCredential::BrowserCookie("tok-a".into())),
    )
}

fn context_req() -> ContextReq {
    ContextReq {
        surface: "rest".into(),
        arguments: json!({"value": "x"}),
        body: None,
        session_id: None,
        project_id: None,
    }
}

fn call_req(timeout: Option<f64>) -> CallReq {
    CallReq {
        surface: "rest".into(),
        server_name: "synthetic-server".into(),
        tool_name: "synthetic_tool".into(),
        arguments: json!({"value": "x"}),
        body: None,
        session_id: None,
        project_id: None,
        decided: None,
        prepared: None,
        timeout,
        cli_internal: false,
    }
}

fn pairs(list: &[(&str, &str)]) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = list
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    out.sort();
    out
}

fn context_body() -> String {
    serde_json::to_string(&context_req()).expect("context body")
}

#[tokio::test]
async fn each_class_reaches_the_endpoint_with_its_credential_the_proof_and_no_class_header() {
    let (backend, seen) = recording_backend(CONTEXT_REPLY).await;
    let client = client(backend);
    // The caller's own CLI-internal marker and wrapper protocol header reach the endpoint
    // beside the credential, as they reach Python's own route.
    let kept = [
        ("x-gobby-cli-internal", "1"),
        ("x-gobby-mcp-wrapper-protocol-version", "1"),
    ];
    let rows: Vec<ClassRow> = vec![
        (
            "api key",
            api_key_inbound(&kept),
            vec![
                ("x-gobby-front-door", SECRET),
                ("x-gobby-key-id", "key-1"),
                ("x-gobby-machine-id", MACHINE),
                ("x-gobby-user-id", USER),
                ("x-gobby-cli-internal", "1"),
                ("x-gobby-mcp-wrapper-protocol-version", "1"),
            ],
        ),
        (
            "class A cookie",
            browser_inbound(),
            vec![("cookie", "gobby_session=tok-a")],
        ),
        (
            "agent token",
            agent_inbound(),
            agent_bound()
                .into_iter()
                .chain([("authorization", AGENT_BEARER)])
                .collect(),
        ),
    ];

    let mut actual = Vec::new();
    let mut expected = Vec::new();
    let body = context_body();
    for (label, parts, stamp) in rows {
        let outcome = client.context(&parts, context_req()).await;
        actual.push((label, outcome, take(&seen)));
        let headers: Vec<(&str, &str)> = stamp
            .into_iter()
            .chain([
                ("content-type", "application/json"),
                ("x-gobby-internal-call", SECRET),
            ])
            .collect();
        expected.push((
            label,
            Ok(ContextReply {
                session_id: Some(SESSION.into()),
                project_id: Some(PROJECT.into()),
                dispatch_project_id: Some(PROJECT.into()),
                server_resolution: None,
            }),
            vec![Received {
                method: "POST".into(),
                target: format!("{PREFIX}/tools/context"),
                headers: pairs(&headers),
                body: body.clone(),
            }],
        ));
    }

    assert_eq!(actual, expected);
}

#[tokio::test]
async fn list_and_schema_answer_the_endpoint_json_for_the_caller() {
    let (backend, seen) = recording_backend("{\"compat\":1,\"tools\":[]}").await;
    let client = client(backend);
    let parts = api_key_inbound(&[]);

    let list = client
        .list(
            &parts,
            ListReq {
                server_name: Some("synthetic-server".into()),
                session_id: None,
                project_id: None,
                brief: true,
            },
        )
        .await;
    let schema = client
        .schema(
            &parts,
            SchemaReq {
                server_name: "synthetic-server".into(),
                tool_name: "synthetic_tool".into(),
                project_id: None,
            },
        )
        .await;
    let targets: Vec<(String, String)> = take(&seen)
        .into_iter()
        .map(|request| (request.target, request.body))
        .collect();

    assert_eq!(
        (list, schema, targets),
        (
            Ok(json!({"compat": 1, "tools": []})),
            Ok(json!({"compat": 1, "tools": []})),
            vec![
                (
                    format!("{PREFIX}/tools/list"),
                    "{\"server_name\":\"synthetic-server\",\"brief\":true}".to_owned()
                ),
                (
                    format!("{PREFIX}/tools/schema"),
                    "{\"server_name\":\"synthetic-server\",\"tool_name\":\"synthetic_tool\"}"
                        .to_owned()
                ),
            ]
        )
    );
}

#[tokio::test]
async fn a_credential_with_no_outbound_form_sends_nothing() {
    let (backend, seen) = recording_backend(CONTEXT_REPLY).await;
    let client = client(backend);
    let confined = Caller::BrowserConfined(Confinement {
        user_id: USER.into(),
        project_id: PROJECT.into(),
        session_id: Some(SESSION.into()),
        run_id: None,
        expires_at: 1_700_003_600,
    });
    let rows = vec![
        ("break-glass", inbound(&[], Some(Caller::BreakGlass), None)),
        (
            "confined cookie",
            inbound(
                &[],
                Some(confined),
                Some(VerifiedCredential::BrowserConfinedCookie("tok-b".into())),
            ),
        ),
        (
            "no verified credential",
            inbound(&[], Some(api_key_caller()), None),
        ),
    ];

    let mut actual = Vec::new();
    for (label, parts) in rows {
        let context = client.context(&parts, context_req()).await;
        let call = client
            .call(&parts, call_req(Some(1.0)))
            .await
            .map(|r| r.reply);
        actual.push((label, context, call));
    }

    let wanted: Vec<_> = ["break-glass", "confined cookie", "no verified credential"]
        .into_iter()
        .map(|label| {
            (
                label,
                Err(CompatError::NoOutboundForm),
                Err(CompatError::NoOutboundForm),
            )
        })
        .collect();
    assert_eq!((actual, take(&seen)), (wanted, Vec::new()));
}

#[tokio::test]
async fn forward_still_refuses_an_inbound_daemon_owned_caller() {
    let (backend, seen) = recording_backend(CONTEXT_REPLY).await;
    let caller = caller(backend);
    let parts = inbound(
        &[],
        Some(Caller::daemon_owned(Some(&api_key_caller()), None, None)),
        Some(VerifiedCredential::ApiKey(KeyIdentity {
            user_id: USER.into(),
            machine_id: MACHINE.into(),
            key_id: "key-1".into(),
        })),
    );
    let outbound = OutboundRequest {
        method: Method::POST,
        path: format!("{PREFIX}/tools/call"),
        query: None,
        headers: HeaderMap::new(),
        body: Body::from("{}"),
    };

    let outcome = caller.forward(&parts, outbound).await.map(|r| r.status());

    assert_eq!(
        (outcome, take(&seen)),
        (Err(InternalCallError::DaemonOwnedUnsupported), Vec::new())
    );
}

#[tokio::test]
async fn forward_stamps_the_proof_only_on_the_compat_prefix_and_never_the_class_header() {
    let (backend, seen) = recording_backend("{}").await;
    let caller = caller(backend);
    let forged = [
        ("x-gobby-caller-class", "daemon_owned"),
        ("x-gobby-internal-call", "forged-proof"),
    ];
    let mut actual = Vec::new();
    for (label, parts) in [
        ("api key", api_key_inbound(&[])),
        ("class A cookie", browser_inbound()),
        ("agent token", agent_inbound()),
    ] {
        for path in [
            format!("{PREFIX}/tools/list"),
            "/api/sessions/list".to_owned(),
        ] {
            let outbound = OutboundRequest {
                method: Method::POST,
                path: path.clone(),
                query: None,
                headers: header_map(&forged),
                body: Body::from("{}"),
            };
            let status = caller
                .forward(&parts, outbound)
                .await
                .map(|r| r.status().as_u16());
            let marks: Vec<(String, Option<String>)> = take(&seen)
                .into_iter()
                .flat_map(|request| {
                    let get = |name: &str| {
                        request
                            .headers
                            .iter()
                            .find(|(key, _)| key == name)
                            .map(|(_, value)| value.clone())
                    };
                    [
                        ("class".to_owned(), get("x-gobby-caller-class")),
                        ("proof".to_owned(), get("x-gobby-internal-call")),
                    ]
                })
                .collect();
            actual.push((label, path, status, marks));
        }
    }

    let mut wanted = Vec::new();
    for label in ["api key", "class A cookie", "agent token"] {
        wanted.push((
            label,
            format!("{PREFIX}/tools/list"),
            Ok(200),
            vec![
                ("class".to_owned(), None),
                ("proof".to_owned(), Some(SECRET.to_owned())),
            ],
        ));
        wanted.push((
            label,
            "/api/sessions/list".to_owned(),
            Ok(200),
            vec![("class".to_owned(), None), ("proof".to_owned(), None)],
        ));
    }
    assert_eq!(actual, wanted);
}

fn daemon_owned(launcher: LauncherScope) -> Caller {
    Caller::DaemonOwned {
        pipeline_execution_id: Some(PIPELINE.into()),
        launcher,
    }
}

#[tokio::test]
async fn forward_daemon_owned_sends_one_fixed_request_with_the_typed_authority() {
    let (backend, seen) = recording_backend("{\"compat\":1}").await;
    let caller = caller(backend);
    let body = json!({"surface": "daemon", "server_name": "synthetic-server", "tool_name": "synthetic_tool", "arguments": {}});
    let scopes = [
        ("unbound", LauncherScope::unbound(), false, Json::Null),
        (
            "bound with a user",
            LauncherScope::bound(Some(USER.into())),
            true,
            json!(USER),
        ),
        (
            "bound with no user",
            LauncherScope::bound(None),
            true,
            Json::Null,
        ),
    ];

    let mut actual = Vec::new();
    let mut wanted = Vec::new();
    for (label, scope, bound, user) in scopes {
        let authority = DaemonOwnedAuthority::from_caller(&daemon_owned(scope));
        let status = match &authority {
            Some(authority) => caller
                .forward_daemon_owned(authority, body.clone())
                .await
                .map(|r| r.status().as_u16()),
            None => Err(InternalCallError::BadGateway(
                "no daemon-owned authority".into(),
            )),
        };
        let requests: Vec<SentCall> = take(&seen)
            .into_iter()
            .map(|request| {
                let body = serde_json::from_str(&request.body).unwrap_or(Json::Null);
                (request.method, request.target, request.headers, body)
            })
            .collect();
        actual.push((label, status, requests));
        let mut sent = body.clone();
        sent["authority"] = json!({
            "class": "daemon_owned",
            "pipeline_execution_id": PIPELINE,
            "launcher_bound": bound,
            "launcher_user_id": user,
        });
        wanted.push((
            label,
            Ok(200),
            vec![(
                "POST".to_owned(),
                format!("{PREFIX}/tools/call"),
                pairs(&[
                    ("content-type", "application/json"),
                    ("x-gobby-caller-class", "daemon_owned"),
                    ("x-gobby-internal-call", SECRET),
                ]),
                sent,
            )],
        ));
    }

    assert_eq!(actual, wanted);
}

#[tokio::test]
async fn forward_daemon_owned_refuses_a_body_that_already_carries_an_authority() {
    let (backend, seen) = recording_backend("{\"compat\":1}").await;
    let caller = caller(backend);
    let authority = DaemonOwnedAuthority::from_caller(&daemon_owned(LauncherScope::unbound()));
    let body = json!({"surface": "daemon", "authority": {"class": "daemon_owned"}});

    let outcome = match &authority {
        Some(authority) => caller
            .forward_daemon_owned(authority, body)
            .await
            .map(|r| r.status().as_u16()),
        None => Err(InternalCallError::BadGateway(
            "no daemon-owned authority".into(),
        )),
    };

    assert_eq!(
        (authority.is_some(), outcome, take(&seen)),
        (
            true,
            Err(InternalCallError::DaemonOwnedUnsupported),
            Vec::new()
        )
    );
}

#[test]
fn from_caller_is_some_only_for_daemon_owned_and_copies_the_launcher() {
    let confined = Caller::BrowserConfined(Confinement {
        user_id: USER.into(),
        project_id: PROJECT.into(),
        session_id: None,
        run_id: None,
        expires_at: 1_700_003_600,
    });
    let others = [
        ("api key", api_key_caller()),
        ("break-glass", Caller::BreakGlass),
        (
            "browser",
            Caller::Browser {
                user_id: USER.into(),
            },
        ),
        ("confined", confined),
        ("agent", agent_caller()),
        (
            "internal",
            Caller::Internal {
                family: "synthetic",
                on_behalf: None,
            },
        ),
    ];
    let mut actual: Vec<(&str, Option<Json>)> = others
        .iter()
        .map(|(label, caller)| {
            (
                *label,
                DaemonOwnedAuthority::from_caller(caller).map(|a| a.to_wire()),
            )
        })
        .collect();
    let owned = DaemonOwnedAuthority::from_caller(&Caller::daemon_owned(
        Some(&api_key_caller()),
        None,
        None,
    ))
    .map(|a| a.to_wire());
    actual.push(("daemon-owned", owned));

    let mut wanted: Vec<(&str, Option<Json>)> =
        others.iter().map(|(label, _)| (*label, None)).collect();
    wanted.push((
        "daemon-owned",
        Some(json!({
            "class": "daemon_owned",
            "pipeline_execution_id": null,
            "launcher_bound": true,
            "launcher_user_id": USER,
        })),
    ));
    assert_eq!(actual, wanted);
}

#[tokio::test]
async fn call_daemon_owned_answers_the_endpoint_reply() {
    let (backend, seen) = recording_backend("{\"compat\":1,\"dispatched\":true}").await;
    let client = client(backend);
    let authority = DaemonOwnedAuthority::from_caller(&daemon_owned(LauncherScope::unbound()));

    let outcome = match &authority {
        Some(authority) => client
            .call_daemon_owned(authority, call_req(Some(1.0)))
            .await
            .map(|r| r.reply),
        None => Err(CompatError::NoOutboundForm),
    };
    let surfaces: Vec<Json> = take(&seen)
        .into_iter()
        .map(|request| {
            let body: Json = serde_json::from_str(&request.body).unwrap_or(Json::Null);
            json!([body["surface"], body["authority"]["class"]])
        })
        .collect();

    assert_eq!(
        (outcome, surfaces),
        (
            Ok(json!({"compat": 1, "dispatched": true})),
            vec![json!(["daemon", "daemon_owned"])]
        )
    );
}

#[tokio::test]
async fn a_refused_connect_is_unavailable() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a port");
    let closed = listener.local_addr().expect("its address");
    drop(listener);
    let client = client(closed);

    let call = client
        .call(&api_key_inbound(&[]), call_req(Some(1.0)))
        .await
        .map(|r| r.reply);
    let context = client.context(&api_key_inbound(&[]), context_req()).await;

    assert_eq!(
        (call, context),
        (Err(CompatError::Unavailable), Err(CompatError::Unavailable))
    );
}

#[tokio::test]
async fn a_call_whose_reply_is_lost_after_it_was_sent_is_dispatch_unknown_and_sent_once() {
    let mut actual = Vec::new();
    for (label, then) in [("held", Raw::Hold), ("closed", Raw::Close)] {
        let (backend, count) = raw_backend(then).await;
        let client = client(backend)
            .with_deadlines(Duration::from_millis(300), Duration::from_millis(300))
            .with_reply_budget(Duration::from_millis(300));
        let outcome = tokio::time::timeout(
            Duration::from_secs(10),
            client.call(&api_key_inbound(&[]), call_req(Some(0.0))),
        )
        .await
        .map(|outcome| outcome.map(|r| r.reply));
        // The backend counts a request before it closes or holds, and the client's outcome
        // follows that close or its deadline.
        let sent = *count.lock().expect("request count");
        actual.push((label, outcome, sent));
    }

    assert_eq!(
        actual,
        vec![
            ("held", Ok(Err(CompatError::DispatchUnknown)), 1),
            ("closed", Ok(Err(CompatError::DispatchUnknown)), 1),
        ]
    );
}

#[tokio::test]
async fn a_route_with_no_effect_past_its_deadline_is_a_timeout() {
    let (backend, count) = raw_backend(Raw::Hold).await;
    let client =
        client(backend).with_deadlines(Duration::from_millis(300), Duration::from_millis(300));

    let outcome = tokio::time::timeout(
        Duration::from_secs(10),
        client.context(&api_key_inbound(&[]), context_req()),
    )
    .await;
    let sent = *count.lock().expect("request count");

    assert_eq!((outcome, sent), (Ok(Err(CompatError::Timeout)), 1));
}

#[tokio::test]
async fn an_unbounded_or_oversized_call_reply_is_too_large_before_any_body_byte() {
    // Each backend sends only the head and holds, so a client that read the body would
    // wait out the ten-second guard instead of answering.
    let heads = [
        (
            "no content-length",
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ntransfer-encoding: chunked\r\n\r\n",
        ),
        (
            "above the bound",
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 2048\r\n\r\n",
        ),
    ];
    let mut actual = Vec::new();
    for (label, head) in heads {
        let (backend, _count) = raw_backend(Raw::Answer(head)).await;
        let client = CompatClient::new(caller(backend), 1024, 2);
        let outcome = tokio::time::timeout(
            Duration::from_secs(10),
            client.call(&api_key_inbound(&[]), call_req(Some(30.0))),
        )
        .await
        .map(|outcome| outcome.map(|r| r.reply));
        actual.push((label, outcome));
    }

    assert_eq!(
        actual,
        vec![
            ("no content-length", Ok(Err(CompatError::TooLarge))),
            ("above the bound", Ok(Err(CompatError::TooLarge))),
        ]
    );
}

#[tokio::test]
async fn a_body_shorter_or_longer_than_its_content_length_is_a_decode_failure() {
    let replies = [
        (
            "short",
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 40\r\n\r\n{\"compat\":1}",
        ),
        (
            "long",
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 5\r\n\r\n{\"compat\":1}",
        ),
    ];
    let mut actual = Vec::new();
    for (label, reply) in replies {
        let (backend, _count) = raw_backend(Raw::AnswerClose(reply)).await;
        let client =
            client(backend).with_deadlines(Duration::from_millis(500), Duration::from_millis(500));
        let outcome = tokio::time::timeout(
            Duration::from_secs(10),
            client.call(&api_key_inbound(&[]), call_req(Some(0.0))),
        )
        .await
        .map(|outcome| outcome.map(|r| r.reply));
        actual.push((label, outcome));
    }

    assert_eq!(
        actual,
        vec![
            ("short", Ok(Err(CompatError::Decode))),
            ("long", Ok(Err(CompatError::Decode))),
        ]
    );
}

#[tokio::test]
async fn a_second_large_reply_waits_for_the_first_to_be_dropped() {
    let (backend, seen) =
        recording_backend("{\"compat\":1,\"payload\":\"0123456789abcdef\"}").await;
    let client = CompatClient::new(caller(backend), 1024, 1).with_large_reply_bytes(16);
    let parts = api_key_inbound(&[]);

    let first = client.call(&parts, call_req(Some(5.0))).await;
    let held = first
        .as_ref()
        .map(|reply| reply.holds_large_permit())
        .map_err(Clone::clone);
    let second = client.call(&parts, call_req(Some(5.0)));
    tokio::pin!(second);
    let early = tokio::time::timeout(Duration::from_millis(300), &mut second).await;
    let waited = early.is_err();
    drop(first);
    let second = match early {
        Ok(outcome) => Ok(outcome.map(|reply| reply.holds_large_permit())),
        Err(_) => tokio::time::timeout(Duration::from_secs(5), second)
            .await
            .map(|outcome| outcome.map(|reply| reply.holds_large_permit())),
    };

    assert_eq!(
        (held, waited, second, take(&seen).len()),
        (Ok(true), true, Ok(Ok(true)), 2)
    );
}

#[tokio::test]
async fn a_permit_wait_past_the_call_deadline_is_dispatch_unknown() {
    let (backend, _seen) =
        recording_backend("{\"compat\":1,\"payload\":\"0123456789abcdef\"}").await;
    let client = CompatClient::new(caller(backend), 1024, 1)
        .with_large_reply_bytes(16)
        .with_deadlines(Duration::from_millis(300), Duration::from_millis(300))
        .with_reply_budget(Duration::from_millis(300));
    let parts = api_key_inbound(&[]);

    let first = client.call(&parts, call_req(Some(0.0))).await;
    let held = first
        .as_ref()
        .map(|reply| reply.holds_large_permit())
        .map_err(Clone::clone);
    let second = tokio::time::timeout(
        Duration::from_secs(10),
        client.call(&parts, call_req(Some(0.0))),
    )
    .await
    .map(|outcome| outcome.map(|reply| reply.reply));

    assert_eq!(
        (held, second),
        (Ok(true), Ok(Err(CompatError::DispatchUnknown)))
    );
    drop(first);
}

#[tokio::test]
async fn a_refusal_answers_its_status_and_body() {
    let (backend, _count) = raw_backend(Raw::Answer(
        "HTTP/1.1 409 Conflict\r\ncontent-type: application/json\r\ncontent-length: 34\r\n\r\n{\"error\":\"caller_context_changed\"}",
    ))
    .await;
    let client = client(backend);

    let outcome = tokio::time::timeout(
        Duration::from_secs(10),
        client.call(&api_key_inbound(&[]), call_req(Some(1.0))),
    )
    .await
    .map(|outcome| outcome.map(|r| r.reply));

    assert_eq!(
        outcome,
        Ok(Err(CompatError::Status(
            409,
            json!({"error": "caller_context_changed"})
        )))
    );
}

/// A call reply's head and the first part of its 33-byte body.
const STREAMED_HEAD: &str =
    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 33\r\n\r\n{\"compat\":1,";
/// The rest of that body.
const STREAMED_REST: &str = "\"payload\":\"streamed\"}";

#[tokio::test]
async fn a_call_reply_body_that_streams_past_the_route_bound_is_answered_whole() {
    let (backend, count) = raw_backend(Raw::Trickle(
        STREAMED_HEAD,
        Duration::from_millis(900),
        STREAMED_REST,
    ))
    .await;
    let client =
        client(backend).with_deadlines(Duration::from_millis(300), Duration::from_millis(300));

    let outcome = tokio::time::timeout(
        Duration::from_secs(10),
        client.call(&api_key_inbound(&[]), call_req(Some(5.0))),
    )
    .await
    .map(|outcome| outcome.map(|r| r.reply));
    let sent = *count.lock().expect("request count");

    assert_eq!(
        (outcome, sent),
        (Ok(Ok(json!({"compat": 1, "payload": "streamed"}))), 1)
    );
}

#[tokio::test]
async fn a_call_reply_body_that_stalls_past_the_calls_own_deadline_is_dispatch_unknown() {
    // The route bound is longer than the call's 600 ms deadline, so only the call's own
    // deadline can end this read.
    let (backend, count) = raw_backend(Raw::Trickle(
        STREAMED_HEAD,
        Duration::from_secs(30),
        STREAMED_REST,
    ))
    .await;
    let client = client(backend)
        .with_deadlines(Duration::from_millis(100), Duration::from_secs(5))
        .with_reply_budget(Duration::from_millis(600));

    let started = std::time::Instant::now();
    let outcome = tokio::time::timeout(
        Duration::from_secs(10),
        client.call(&api_key_inbound(&[]), call_req(Some(0.0))),
    )
    .await
    .map(|outcome| outcome.map(|r| r.reply));
    let within_the_call_deadline = started.elapsed() < Duration::from_secs(3);
    let sent = *count.lock().expect("request count");

    assert_eq!(
        (outcome, within_the_call_deadline, sent),
        (Ok(Err(CompatError::DispatchUnknown)), true, 1)
    );
}

#[tokio::test]
async fn a_route_reply_body_that_stalls_past_the_route_bound_is_a_timeout() {
    let (backend, count) = raw_backend(Raw::Trickle(
        STREAMED_HEAD,
        Duration::from_secs(30),
        STREAMED_REST,
    ))
    .await;
    let client =
        client(backend).with_deadlines(Duration::from_millis(300), Duration::from_millis(300));

    let outcome = tokio::time::timeout(
        Duration::from_secs(10),
        client.context(&api_key_inbound(&[]), context_req()),
    )
    .await;
    let sent = *count.lock().expect("request count");

    assert_eq!((outcome, sent), (Ok(Err(CompatError::Timeout)), 1));
}

/// Private call argument text that must never reach a log.
const ARG_SENTINEL: &str = "compat-call-private-argument";
/// Private reply body text that must never reach a log.
const BODY_SENTINEL: &str = "compat-reply-private-body";
/// A refusal whose body carries [`BODY_SENTINEL`].
const REFUSAL_WITH_SENTINEL: &str = "HTTP/1.1 500 Internal Server Error\r\ncontent-type: application/json\r\ncontent-length: 37\r\n\r\n{\"error\":\"compat-reply-private-body\"}";

/// Everything the test's subscriber writes.
#[derive(Clone, Default)]
struct CapturedLog(Arc<Mutex<Vec<u8>>>);

impl Write for CapturedLog {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .expect("captured log")
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A call to a server name that needs escaping, whose arguments carry [`ARG_SENTINEL`].
fn sentinel_call_req() -> CallReq {
    CallReq {
        server_name: "synthetic\"server".into(),
        arguments: json!({"value": ARG_SENTINEL}),
        ..call_req(Some(0.0))
    }
}

/// Runs `call` under a capturing subscriber. Answers its outcome, the `gobby.mcp` lines
/// with any `elapsed_ms` value replaced by `N`, and whether either sentinel was written.
async fn logged_call<F>(call: F) -> (Result<Json, CompatError>, Vec<String>, bool)
where
    F: std::future::Future<Output = Result<Json, CompatError>>,
{
    let log = CapturedLog::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || writer.clone())
        .finish();
    let outcome = {
        let _default = tracing::subscriber::set_default(subscriber);
        tokio::time::timeout(Duration::from_secs(10), call)
            .await
            .unwrap_or(Err(CompatError::Timeout))
    };
    let text = String::from_utf8_lossy(&log.0.lock().expect("captured log")).into_owned();
    let leaked = text.contains(ARG_SENTINEL) || text.contains(BODY_SENTINEL);
    let lines = text
        .lines()
        .filter(|line| line.contains(" gobby.mcp: "))
        .map(|line| {
            let line = line.trim();
            match line.split_once("elapsed_ms=") {
                Some((head, tail)) => {
                    let rest = tail.trim_start_matches(|c: char| c.is_ascii_digit());
                    let value = if tail.len() > rest.len() { "N" } else { "" };
                    format!("{head}elapsed_ms={value}{rest}")
                }
                None => line.to_owned(),
            }
        })
        .collect();
    (outcome, lines, leaked)
}

/// The one warning a failed call logs: `error` names the variant, and `status` appears
/// only for a refusal.
fn failed_call_warning(error: &str, status: Option<u16>) -> Vec<String> {
    let status = status.map_or(String::new(), |code| format!(" status={code}"));
    vec![format!(
        "WARN gobby.mcp: MCP compat call failed server_name=\"synthetic\\\"server\" \
         tool_name=\"synthetic_tool\" error=\"{error}\"{status} elapsed_ms=N"
    )]
}

#[tokio::test]
async fn a_held_inbound_call_logs_one_redacted_dispatch_unknown_warning() {
    let (backend, _count) = raw_backend(Raw::Hold).await;
    let client = client(backend)
        .with_deadlines(Duration::from_millis(300), Duration::from_millis(300))
        .with_reply_budget(Duration::from_millis(300));
    let parts = api_key_inbound(&[]);

    let observed = logged_call(async {
        client
            .call(&parts, sentinel_call_req())
            .await
            .map(|r| r.reply)
    })
    .await;

    assert_eq!(
        observed,
        (
            Err(CompatError::DispatchUnknown),
            failed_call_warning("dispatch_unknown", None),
            false
        )
    );
}

#[tokio::test]
async fn a_refused_inbound_call_logs_one_redacted_status_warning() {
    let (backend, _count) = raw_backend(Raw::Answer(REFUSAL_WITH_SENTINEL)).await;
    let client = client(backend);
    let parts = api_key_inbound(&[]);

    let observed = logged_call(async {
        client
            .call(&parts, sentinel_call_req())
            .await
            .map(|r| r.reply)
    })
    .await;

    assert_eq!(
        observed,
        (
            Err(CompatError::Status(500, json!({"error": BODY_SENTINEL}))),
            failed_call_warning("status", Some(500)),
            false
        )
    );
}

#[tokio::test]
async fn a_refused_daemon_owned_call_logs_one_redacted_status_warning() {
    let (backend, _count) = raw_backend(Raw::Answer(REFUSAL_WITH_SENTINEL)).await;
    let client = client(backend);
    let authority = DaemonOwnedAuthority::from_caller(&daemon_owned(LauncherScope::unbound()))
        .expect("a daemon-owned authority");

    let observed = logged_call(async {
        client
            .call_daemon_owned(&authority, sentinel_call_req())
            .await
            .map(|r| r.reply)
    })
    .await;

    assert_eq!(
        observed,
        (
            Err(CompatError::Status(500, json!({"error": BODY_SENTINEL}))),
            failed_call_warning("status", Some(500)),
            false
        )
    );
}

#[tokio::test]
async fn a_redirect_is_answered_and_never_followed() {
    let (backend, count) = raw_backend(Raw::Answer(
        "HTTP/1.1 307 Temporary Redirect\r\nlocation: /api/sessions/list\r\ncontent-type: application/json\r\ncontent-length: 2\r\n\r\n{}",
    ))
    .await;
    let client = client(backend);

    let outcome = tokio::time::timeout(
        Duration::from_secs(10),
        client.context(&api_key_inbound(&[]), context_req()),
    )
    .await;
    let sent = *count.lock().expect("request count");

    assert_eq!(
        (outcome, sent),
        (Ok(Err(CompatError::Status(307, json!({})))), 1)
    );
}

/// The session selector and project headers Python's route reads to pick a call's scope.
const SCOPE_HEADERS: [&str; 6] = [
    "x-gobby-agent-run-id",
    "x-gobby-caller-project-id",
    "x-gobby-managed-execution-id",
    "x-gobby-project-id",
    "x-gobby-session-id",
    "x-gobby-terminal-context",
];
const TERMINAL: &str = "{\"session_id\":\"4f000000-0000-4000-8000-0000000000c1\"}";
const OTHER_SESSION: &str = "4f000000-0000-4000-8000-0000000000c2";

/// The scope headers one received request carried, sorted.
fn scope_headers(request: &Received) -> Vec<(String, String)> {
    request
        .headers
        .iter()
        .filter(|(name, _)| SCOPE_HEADERS.contains(&name.as_str()))
        .cloned()
        .collect()
}

#[tokio::test]
async fn a_scope_header_the_inbound_connection_field_nominates_does_not_reach_the_compat_endpoint()
{
    let (backend, seen) = recording_backend(CONTEXT_REPLY).await;
    let client = client(backend);
    // Python's own route never sees a field `Connection` names, since every hop strips it.
    let parts = api_key_inbound(&[
        ("connection", "X-Gobby-Session-Id, keep-alive"),
        ("x-gobby-session-id", SESSION),
        ("x-gobby-project-id", PROJECT),
    ]);

    let outcome = client.context(&parts, context_req()).await.map(|_| ());
    let scopes: Vec<_> = take(&seen).iter().map(scope_headers).collect();

    assert_eq!(
        (outcome, scopes),
        (Ok(()), vec![pairs(&[("x-gobby-project-id", PROJECT)])])
    );
}

#[tokio::test]
async fn a_bearer_bound_selector_the_inbound_connection_field_nominates_does_not_reach_the_compat_endpoint()
 {
    let (backend, seen) = recording_backend(CONTEXT_REPLY).await;
    let caller = caller(backend);
    // Admission binds the bearer's selectors from the same inbound headers, so the bound set
    // carries the nominated session; ordinary proxying strips it, and so does compat.
    let bound = [
        ("x-gobby-agent-run-id", RUN),
        ("x-gobby-project-id", PROJECT),
        ("x-gobby-session-id", SESSION),
    ];
    let headers: Vec<(&str, &str)> = [("connection", "X-Gobby-Session-Id, keep-alive")]
        .into_iter()
        .chain(bound)
        .collect();
    let parts = inbound(
        &headers,
        Some(agent_caller()),
        Some(VerifiedCredential::Bearer {
            authorization: HeaderValue::from_static(AGENT_BEARER),
            bound: header_map(&bound),
        }),
    );

    let outbound = OutboundRequest {
        method: Method::POST,
        path: format!("{PREFIX}/tools/context"),
        query: None,
        headers: HeaderMap::new(),
        body: Body::from("{}"),
    };
    let status = caller
        .forward(&parts, outbound)
        .await
        .map(|r| r.status().as_u16());
    let scopes: Vec<_> = take(&seen).iter().map(scope_headers).collect();

    assert_eq!(
        (status, scopes),
        (
            Ok(200),
            vec![pairs(&[
                ("x-gobby-agent-run-id", RUN),
                ("x-gobby-project-id", PROJECT),
            ])]
        )
    );
}

#[tokio::test]
async fn the_inbound_scope_headers_reach_the_compat_endpoint_for_every_class_and_no_other_path() {
    let (backend, seen) = recording_backend(CONTEXT_REPLY).await;
    let caller = caller(backend);
    let selected = [
        ("x-gobby-session-id", SESSION),
        ("x-gobby-project-id", PROJECT),
        ("x-gobby-caller-project-id", PROJECT),
        ("x-gobby-terminal-context", TERMINAL),
    ];
    let bearer_bound = [
        ("x-gobby-agent-run-id", RUN),
        ("x-gobby-caller-project-id", PROJECT),
        ("x-gobby-project-id", PROJECT),
        ("x-gobby-session-id", SESSION),
    ];
    let bearer_headers: Vec<(&str, &str)> = bearer_bound
        .into_iter()
        .chain([("x-gobby-terminal-context", TERMINAL)])
        .collect();
    let rows = [
        ("api key", api_key_inbound(&selected)),
        (
            "class A cookie",
            inbound(
                &selected,
                Some(Caller::Browser {
                    user_id: USER.into(),
                }),
                Some(VerifiedCredential::BrowserCookie("tok-a".into())),
            ),
        ),
        (
            "agent token",
            inbound(
                &bearer_headers,
                Some(agent_caller()),
                Some(VerifiedCredential::Bearer {
                    authorization: HeaderValue::from_static(AGENT_BEARER),
                    bound: header_map(&bearer_bound),
                }),
            ),
        ),
    ];
    // A family's own selector never stands in for the inbound request's.
    let family = [("x-gobby-session-id", OTHER_SESSION)];

    let mut actual = Vec::new();
    for (label, parts) in &rows {
        for path in [
            format!("{PREFIX}/tools/context"),
            "/api/sessions/list".to_owned(),
        ] {
            let outbound = OutboundRequest {
                method: Method::POST,
                path: path.clone(),
                query: None,
                headers: header_map(&family),
                body: Body::from("{}"),
            };
            let status = caller
                .forward(parts, outbound)
                .await
                .map(|r| r.status().as_u16());
            let scopes: Vec<_> = take(&seen).iter().map(scope_headers).collect();
            actual.push((*label, path, status, scopes));
        }
    }

    let bound_only = pairs(&bearer_bound);
    let wanted = vec![
        (
            "api key",
            format!("{PREFIX}/tools/context"),
            Ok(200),
            vec![pairs(&selected)],
        ),
        (
            "api key",
            "/api/sessions/list".to_owned(),
            Ok(200),
            vec![vec![]],
        ),
        (
            "class A cookie",
            format!("{PREFIX}/tools/context"),
            Ok(200),
            vec![pairs(&selected)],
        ),
        (
            "class A cookie",
            "/api/sessions/list".to_owned(),
            Ok(200),
            vec![vec![]],
        ),
        (
            "agent token",
            format!("{PREFIX}/tools/context"),
            Ok(200),
            vec![pairs(&bearer_headers)],
        ),
        (
            "agent token",
            "/api/sessions/list".to_owned(),
            Ok(200),
            vec![bound_only],
        ),
    ];
    assert_eq!(actual, wanted);
}

/// One byte over the outbound request bound, as a JSON string's content.
fn oversized_value() -> Json {
    Json::String("x".repeat(16 * 1024 * 1024))
}

#[tokio::test]
async fn a_request_over_the_request_bound_is_unavailable_and_never_sent() {
    let (backend, count) = raw_backend(Raw::Hold).await;
    let client =
        client(backend).with_deadlines(Duration::from_millis(300), Duration::from_millis(300));
    let parts = api_key_inbound(&[]);
    let mut call = call_req(Some(0.0));
    call.arguments = json!({"value": oversized_value()});
    let mut context = context_req();
    context.arguments = json!({"value": oversized_value()});
    let authority = DaemonOwnedAuthority::from_caller(&daemon_owned(LauncherScope::unbound()))
        .expect("a daemon-owned authority");

    let mut actual = Vec::new();
    actual.push((
        "call",
        tokio::time::timeout(Duration::from_secs(10), client.call(&parts, call.clone()))
            .await
            .map(|outcome| outcome.map(|r| r.reply)),
    ));
    actual.push((
        "context",
        tokio::time::timeout(Duration::from_secs(10), client.context(&parts, context))
            .await
            .map(|outcome| outcome.map(|_| Json::Null)),
    ));
    actual.push((
        "daemon-owned call",
        tokio::time::timeout(
            Duration::from_secs(10),
            client.call_daemon_owned(&authority, call),
        )
        .await
        .map(|outcome| outcome.map(|r| r.reply)),
    ));
    // A request that reached the holding backend would end in a deadline outcome, never
    // Unavailable, so the outcomes alone show none was sent; the count is a second witness.
    let sent = *count.lock().expect("request count");

    assert_eq!(
        (actual, sent),
        (
            vec![
                ("call", Ok(Err(CompatError::Unavailable))),
                ("context", Ok(Err(CompatError::Unavailable))),
                ("daemon-owned call", Ok(Err(CompatError::Unavailable))),
            ],
            0
        )
    );
}

/// `req` with its argument padded so the body the client sends, plus `overhead` bytes the
/// forward adds, is exactly `total` bytes.
fn padded_to(req: &CallReq, overhead: usize, total: usize) -> CallReq {
    let mut sized = req.clone();
    sized.arguments = json!({"value": ""});
    let encoded = serde_json::to_vec(&serde_json::to_value(&sized).expect("a call value"))
        .expect("a call body")
        .len();
    sized.arguments = json!({"value": "x".repeat(total - encoded - overhead)});
    sized
}

/// The daemon-owned call body the client sends: its surface fixed, no pair and no ticket.
fn daemon_body(req: &CallReq) -> CallReq {
    CallReq {
        surface: "daemon".into(),
        decided: None,
        prepared: None,
        ..req.clone()
    }
}

#[tokio::test]
async fn a_request_of_exactly_the_bound_is_sent_and_the_authority_overhead_alone_refuses_one() {
    let (backend, seen) = recording_backend("{\"compat\":1}").await;
    let client = client(backend);
    let parts = api_key_inbound(&[]);
    let authority = DaemonOwnedAuthority::from_caller(&daemon_owned(LauncherScope::unbound()))
        .expect("a daemon-owned authority");
    let added = ",\"authority\":".len()
        + serde_json::to_vec(&authority.to_wire())
            .expect("the authority wire")
            .len();
    let bound = REQUEST_MAX_BYTES;

    let exact = padded_to(&call_req(None), 0, bound);
    let call = client.call(&parts, exact).await.map(|r| r.reply);
    let call_sent: Vec<usize> = take(&seen).iter().map(|r| r.body.len()).collect();

    let owned_exact = padded_to(&daemon_body(&call_req(None)), added, bound);
    let owned = client
        .call_daemon_owned(&authority, owned_exact)
        .await
        .map(|r| r.reply);
    let owned_sent: Vec<usize> = take(&seen).iter().map(|r| r.body.len()).collect();

    // The body alone is exactly the bound; only the authority the forward adds passes it.
    let over = padded_to(&daemon_body(&call_req(None)), 0, bound);
    let refused = client
        .call_daemon_owned(&authority, over)
        .await
        .map(|r| r.reply);
    let refused_sent = take(&seen).len();

    assert_eq!(
        (call, call_sent, owned, owned_sent, refused, refused_sent),
        (
            Ok(json!({"compat": 1})),
            vec![bound],
            Ok(json!({"compat": 1})),
            vec![bound],
            Err(CompatError::Unavailable),
            0
        )
    );
}

/// Whether a connect to `addr` is still unanswered after a short wait.
async fn connect_stalls(addr: SocketAddr) -> bool {
    tokio::time::timeout(Duration::from_millis(300), TcpStream::connect(addr))
        .await
        .is_err()
}

/// A loopback address whose connect stalls in its handshake, with whatever keeps it
/// stalled. An unconfigured loopback address drops the handshake where the host does that
/// (macOS); elsewhere a listener whose accept queue is full and never drained drops it
/// (Linux). The returned streams and listener keep that queue full while they live.
async fn stalled_backend() -> (SocketAddr, Vec<TcpStream>, Option<TcpListener>) {
    let unconfigured: SocketAddr = "127.0.0.2:9".parse().expect("a loopback address");
    if connect_stalls(unconfigured).await {
        return (unconfigured, Vec::new(), None);
    }
    let socket = tokio::net::TcpSocket::new_v4().expect("a socket");
    socket
        .bind("127.0.0.1:0".parse().expect("a loopback address"))
        .expect("a port");
    let listener = socket.listen(1).expect("a listener");
    let addr = listener.local_addr().expect("its address");
    let mut held = Vec::new();
    for _ in 0..256 {
        match tokio::time::timeout(Duration::from_millis(300), TcpStream::connect(addr)).await {
            Ok(Ok(stream)) => held.push(stream),
            Ok(Err(error)) => panic!("a connect to a full queue was refused: {error}"),
            Err(_) => return (addr, held, Some(listener)),
        }
    }
    panic!("the accept queue never filled");
}

#[tokio::test]
async fn a_stalled_connect_is_unavailable_at_the_connect_bound_before_the_call_deadline() {
    let (backend, _held, _listener) = stalled_backend().await;
    let client = client(backend).with_deadlines(Duration::from_secs(10), Duration::from_secs(10));

    let started = std::time::Instant::now();
    let outcome = tokio::time::timeout(
        Duration::from_secs(30),
        client.call(&api_key_inbound(&[]), call_req(Some(0.0))),
    )
    .await
    .map(|outcome| outcome.map(|r| r.reply));
    let within_connect_bound = started.elapsed() < Duration::from_secs(5);

    assert_eq!(
        (outcome, within_connect_bound),
        (Ok(Err(CompatError::Unavailable)), true)
    );
}
