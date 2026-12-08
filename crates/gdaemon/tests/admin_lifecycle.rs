use std::net::SocketAddr;
use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::header::{AUTHORIZATION, CONTENT_TYPE, COOKIE, RETRY_AFTER};
use axum::http::{HeaderMap, Method, Request, Response, StatusCode};
use gobby_core::admission::{Admission, AgentClaims, Caller as Admitted, Refusal};
use gobby_core::{break_glass, session_credential};
use gobby_daemon::admin_lifecycle::admission::{Caller, admit, session_cookie};
use gobby_daemon::admin_lifecycle::bodies::{LOGIN_GUIDANCE, MANAGED_ACTIVATION_REFUSED};
use gobby_daemon::admin_lifecycle::ports::{AdminLifecyclePorts, ManagedVerdict, SignedHeaders};
use gobby_daemon::admin_lifecycle::{LEASE_HANDOFF_PATH, RESTART_PATH, SHUTDOWN_PATH};
use gobby_daemon::front_door::FrontDoorState;
use gobby_daemon::front_door::admission::cookie::bearer_token;
use gobby_daemon::lifecycle::stop::control::StopControl;
use gobby_daemon::lifecycle::worker_handshake::RunnerMode;
use serde_json::{Value, json};

use gobby_daemon as daemon;
mod admission_fixes;
mod admitted_identity;
mod blockers;
mod marker_oracle;
mod redaction;
mod restart;
pub(crate) mod seat;
mod shared_principal;
mod shutdown;
mod signed_ingress;
mod start_proof;
pub(crate) mod support;
use support::{Failure, Script, context, key, peer, ports, request, state};

pub(crate) const ROWS: [&str; 3] = [RESTART_PATH, SHUTDOWN_PATH, LEASE_HANDOFF_PATH];
const RESTART_SUPERVISOR: &str = "/api/admin/shutdown?restart_supervisor=true";
pub(crate) const AGENT: &str = "gobby-agent-v1.synthetic";

pub(crate) fn browser_cookie(token: &str) -> String {
    format!("{}{}", concat!("gobby_session=browser-", "testing."), token)
}

pub(crate) fn read_break_glass(home: &std::path::Path) -> String {
    break_glass::ensure_credential(home).unwrap();
    std::fs::read_to_string(break_glass::path(home))
        .unwrap()
        .trim()
        .to_owned()
}

struct Case {
    state: FrontDoorState,
    ports: AdminLifecyclePorts,
    script: Arc<Script>,
    home: tempfile::TempDir,
}

impl Case {
    fn new(script: Script) -> Self {
        let home = tempfile::tempdir().unwrap();
        let state = state(peer(), context(home.path(), RunnerMode::Rust, None));
        let script = Arc::new(script);
        let ports = ports(script.clone(), StopControl::new().0);
        Self {
            state,
            ports,
            script,
            home,
        }
    }

    /// The claim's answer for `request` from `from`, under the verdict shared admission
    /// reaches for it in Python's legacy precedence.
    async fn admit(
        &self,
        request: Request<Body>,
        from: SocketAddr,
    ) -> Result<Caller, Box<Response<Body>>> {
        let mut request = request;
        self.state.auth.authenticate(&mut request).await.unwrap();
        let verdict = self.legacy_verdict(request.headers(), from);
        self.claim(request, verdict).await
    }

    /// [`Case::admit`] with `verdict` as the shared admission's decision for the request.
    async fn admit_with(
        &self,
        request: Request<Body>,
        verdict: Admission,
    ) -> Result<Caller, Box<Response<Body>>> {
        let mut request = request;
        self.state.auth.authenticate(&mut request).await.unwrap();
        self.claim(request, verdict).await
    }

    async fn claim(
        &self,
        request: Request<Body>,
        verdict: Admission,
    ) -> Result<Caller, Box<Response<Body>>> {
        let (mut parts, body) = request.into_parts();
        parts.extensions.insert(verdict);
        admit(&self.state, &self.ports, &parts, body).await
    }

    /// A stand-in for shared admission's verdict: a stamped API key, then a loopback
    /// break-glass header matching this home's credential, then an agent bearer in the first
    /// `Authorization` value, then a session cookie. Any other request is unauthenticated.
    fn legacy_verdict(&self, headers: &HeaderMap, from: SocketAddr) -> Admission {
        if headers.contains_key("x-gobby-key-id") {
            return Admission::Admitted(Admitted::ApiKey {
                user_id: "user-1".into(),
                machine_id: "machine-1".into(),
                key_id: "key-1".into(),
            });
        }
        let break_glass = from.ip().is_loopback()
            && headers
                .get(break_glass::HEADER)
                .and_then(|value| value.to_str().ok())
                .is_some_and(|credential| {
                    break_glass::matches(&break_glass::path(self.home.path()), credential)
                });
        if break_glass {
            return Admission::Admitted(Admitted::BreakGlass);
        }
        if bearer_token(headers)
            .flatten()
            .is_some_and(|token| token.starts_with("gobby-agent-v1."))
        {
            return Admission::Admitted(Admitted::Agent(agent_claims()));
        }
        if session_cookie(headers).is_some() {
            return Admission::Admitted(Admitted::Browser {
                user_id: "user-1".into(),
            });
        }
        Admission::Unauthenticated
    }

    async fn refuse(&self, builder: axum::http::request::Builder, status: StatusCode) -> Value {
        self.refuse_from(builder, status, peer()).await
    }

    async fn refuse_from(
        &self,
        builder: axum::http::request::Builder,
        status: StatusCode,
        from: SocketAddr,
    ) -> Value {
        let response = self
            .admit(builder.body(Body::empty()).unwrap(), from)
            .await
            .unwrap_err();
        assert_eq!(response.status(), status);
        assert_eq!(response.headers()[CONTENT_TYPE], "application/json");
        assert!(!response.headers().contains_key(RETRY_AFTER));
        assert!(!self.ports.stop.in_progress());
        self.assert_no_marker();
        response_json(*response).await
    }

    fn assert_no_marker(&self) {
        assert!(!self.home.path().join("shutdown_source.json").exists());
    }

    fn assert_no_port_call(&self) {
        assert!(self.script.managed_requests.lock().unwrap().is_empty());
        assert!(self.script.cookies.lock().unwrap().is_empty());
    }
}

/// The synthetic claims of a live agent run.
fn agent_claims() -> AgentClaims {
    AgentClaims {
        kind: "agent_run".into(),
        session_id: "sess-1".into(),
        project_id: "proj-a".into(),
        machine_id: "machine-1".into(),
        agent_run_id: Some("run-1".into()),
        managed_execution_id: None,
        iat: 0,
        exp: i64::MAX,
    }
}

pub(crate) async fn response_json(response: Response<Body>) -> Value {
    serde_json::from_slice(&to_bytes(response.into_body(), 1024 * 1024).await.unwrap()).unwrap()
}

fn bearer(path: &str, token: &str, scheme: &str) -> axum::http::request::Builder {
    request(path).header(AUTHORIZATION, format!("{scheme} {token}"))
}

fn signed(builder: axum::http::request::Builder) -> axum::http::request::Builder {
    builder
        .header("x-gobby-signed-payload", "payload")
        .header("x-gobby-signed-nonce", "nonce")
        .header("x-gobby-signed-mac", "mac")
}

async fn presence_refusal(case: &Case, builder: axum::http::request::Builder, path: &str) {
    if path == LEASE_HANDOFF_PATH {
        assert_eq!(
            case.refuse(builder, StatusCode::UNAUTHORIZED).await,
            json!({"error":"Request rejected","code":"route_not_permitted"})
        );
    } else {
        assert_eq!(
            case.refuse(builder, StatusCode::FORBIDDEN).await,
            json!({"detail": MANAGED_ACTIVATION_REFUSED})
        );
    }
    case.assert_no_port_call();
}

async fn plain_presence(token: &str, scheme: &str) {
    let case = Case::new(Script::default());
    for path in [SHUTDOWN_PATH, LEASE_HANDOFF_PATH] {
        presence_refusal(&case, bearer(path, token, scheme), path).await;
    }
}

#[tokio::test]
async fn dead_agent_bearer_refused_by_presence() {
    plain_presence("gobby-agent-v1.dead", "Bearer").await;
}

#[tokio::test]
async fn forged_agent_bearer_refused_by_presence() {
    plain_presence("gobby-agent-v1.forged", "Bearer").await;
}

#[tokio::test]
async fn identity_mismatched_agent_bearer_refused_by_presence() {
    let case = Case::new(Script::default());
    for path in [SHUTDOWN_PATH, LEASE_HANDOFF_PATH] {
        let builder = bearer(path, AGENT, "Bearer")
            .header(session_credential::SESSION_ID_HEADER, "different-session");
        presence_refusal(&case, builder, path).await;
    }
}

#[tokio::test]
async fn lower_case_scheme_agent_bearer_refused() {
    plain_presence(AGENT, "bearer").await;
}

#[tokio::test]
async fn agent_bearer_with_valid_break_glass_refused() {
    let case = Case::new(Script::default());
    let credential = read_break_glass(case.home.path());
    for path in [SHUTDOWN_PATH, LEASE_HANDOFF_PATH] {
        let builder = bearer(path, AGENT, "Bearer").header(break_glass::HEADER, &credential);
        presence_refusal(&case, builder, path).await;
    }
}

#[tokio::test]
async fn holder_bearer_plain_shutdown_refused_by_presence() {
    let case = Case::new(Script::default());
    presence_refusal(&case, bearer(SHUTDOWN_PATH, AGENT, "Bearer"), SHUTDOWN_PATH).await;
}

async fn assert_managed(path: &str, scheme: &str) {
    let case = Case::new(Script::default());
    let request = signed(bearer(path, AGENT, scheme))
        .header("x-gobby-caller-project-id", "fixture-project")
        .header("x-gobby-project-id", "fixture-target")
        .header("x-gobby-session-id", "fixture-session")
        .header("x-gobby-agent-run-id", "fixture-run")
        .header("x-gobby-managed-execution-id", "fixture-execution")
        .header("x-gobby-terminal-context", "exclude")
        .header("x-gobby-front-door", "strip-spoofed-proof")
        .header(COOKIE, "gobby_session=ordinary")
        .header(break_glass::HEADER, "wrong")
        .body(Body::from("fixture"))
        .unwrap();
    let caller = case.admit(request, peer()).await;
    assert!(matches!(caller, Ok(Caller::Managed)), "{caller:?}");
    let requests = case.script.managed_requests.lock().unwrap();
    let [observed] = requests.as_slice() else {
        panic!("expected one managed port call: {requests:?}")
    };
    let (path, query) = path.split_once('?').unwrap_or((path, ""));
    assert_eq!(observed.method, Method::POST);
    assert_eq!(observed.raw_path, path);
    assert_eq!(observed.raw_query, query);
    assert_eq!(observed.bearer.as_deref(), Some(AGENT));
    if path == RESTART_PATH {
        assert_eq!(observed.body, "fixture");
        assert_eq!(
            observed.signed,
            Some(SignedHeaders {
                payload: "payload".into(),
                nonce: "nonce".into(),
                mac: "mac".into(),
            })
        );
    } else {
        assert!(observed.body.is_empty());
        assert!(observed.signed.is_none());
    }
    assert_eq!(observed.identity.len(), 5);
    assert_eq!(
        observed.identity["x-gobby-caller-project-id"],
        "fixture-project"
    );
    assert_eq!(observed.identity["x-gobby-project-id"], "fixture-target");
    assert_eq!(observed.identity["x-gobby-session-id"], "fixture-session");
    assert_eq!(observed.identity["x-gobby-agent-run-id"], "fixture-run");
    assert_eq!(
        observed.identity["x-gobby-managed-execution-id"],
        "fixture-execution"
    );
    assert!(case.script.cookies.lock().unwrap().is_empty());
}

#[tokio::test]
async fn holder_bearer_restart_admitted_through_port() {
    assert_managed("/api/admin/restart?force=1&opaque=%2B", "Bearer").await;
    restart::assert_holder_bearer_stop().await;
}

#[tokio::test]
async fn holder_bearer_restart_supervisor_shutdown_admitted_through_port() {
    assert_managed(RESTART_SUPERVISOR, "Bearer").await;
}

#[tokio::test]
async fn lower_case_scheme_bearer_on_restart_goes_to_port() {
    assert_managed(RESTART_PATH, "bearer").await;
}

async fn port_refusal(status: StatusCode, body: Value) {
    let case = Case::new(Script {
        managed: Ok(ManagedVerdict::Refused {
            status,
            body: body.clone(),
        }),
        ..Script::default()
    });
    assert_eq!(
        case.refuse(bearer(RESTART_PATH, AGENT, "Bearer"), status)
            .await,
        body
    );
    assert_eq!(case.script.managed_requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn non_holder_bearer_answers_port_403_verbatim() {
    port_refusal(
        StatusCode::FORBIDDEN,
        json!({"detail": MANAGED_ACTIVATION_REFUSED}),
    )
    .await;
}

#[tokio::test]
async fn rejected_bearer_answers_port_401_verbatim() {
    port_refusal(
        StatusCode::UNAUTHORIZED,
        json!({"error":"fixture rejected","code":"agent_invalid"}),
    )
    .await;
}

async fn port_unavailability(failure: Failure, managed: bool) {
    let (script, builder) = if managed {
        (
            Script {
                managed: Err(failure),
                ..Script::default()
            },
            bearer(RESTART_PATH, AGENT, "Bearer"),
        )
    } else {
        (
            Script {
                cookie: Err(failure),
                ..Script::default()
            },
            request(RESTART_PATH).header(COOKIE, "gobby_session=fixture"),
        )
    };
    let case = Case::new(script);
    let response = case
        .admit(builder.body(Body::empty()).unwrap(), peer())
        .await
        .unwrap_err();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(response.headers()[RETRY_AFTER], "1");
    assert_eq!(
        response_json(*response).await,
        json!({"status":"unavailable","backend":{"state":"down","target":peer().to_string()}})
    );
    assert_eq!(
        case.script.cookies.lock().unwrap().len(),
        usize::from(!managed)
    );
    assert_eq!(
        case.script.managed_requests.lock().unwrap().len(),
        usize::from(managed)
    );
    assert!(!case.ports.stop.in_progress());
    case.assert_no_marker();
}

#[tokio::test]
async fn managed_port_unavailable_answers_typed_503() {
    port_unavailability(Failure::Unreachable, true).await;
}

#[tokio::test(start_paused = true)]
async fn managed_port_deadline_answers_typed_503() {
    port_unavailability(Failure::Deadline, true).await;
}

#[tokio::test]
async fn cookie_port_unreachable_answers_typed_503() {
    port_unavailability(Failure::Unreachable, false).await;
}

#[tokio::test]
async fn cookie_port_odd_answer_answers_typed_503() {
    port_unavailability(Failure::OddAnswer, false).await;
}

#[tokio::test(start_paused = true)]
async fn cookie_port_deadline_answers_typed_503() {
    port_unavailability(Failure::Deadline, false).await;
}

async fn browser_refusal(case: &Case, builder: axum::http::request::Builder) {
    assert_eq!(
        case.refuse(builder, StatusCode::FORBIDDEN).await,
        json!({"error":"Request rejected","code":"browser_authority_refused"})
    );
    case.assert_no_port_call();
}

#[tokio::test]
async fn bearer_with_browser_cookie_on_restart_refused_403_without_port_call() {
    let case = Case::new(Script::default());
    browser_refusal(
        &case,
        bearer(RESTART_PATH, AGENT, "Bearer").header(COOKIE, browser_cookie("live")),
    )
    .await;
}

#[tokio::test]
async fn bearer_with_valid_break_glass_on_restart_is_break_glass_without_port_call() {
    let case = Case::new(Script::default());
    let credential = read_break_glass(case.home.path());
    let request = bearer(RESTART_PATH, AGENT, "Bearer")
        .header(break_glass::HEADER, &credential)
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        case.admit(request, peer()).await.ok(),
        Some(Caller::BreakGlass(credential))
    );
    case.assert_no_port_call();
}

async fn second_authorization_refusal(path: &str) {
    let case = Case::new(Script::default());
    let builder = bearer(path, &key(), "Bearer").header(AUTHORIZATION, format!("Bearer {AGENT}"));
    presence_refusal(&case, builder, path).await;
}

#[tokio::test]
async fn second_authorization_header_with_agent_bearer_on_restart_refused_without_port_call() {
    second_authorization_refusal(RESTART_PATH).await;
}

#[tokio::test]
async fn second_authorization_header_with_agent_bearer_refused() {
    second_authorization_refusal(SHUTDOWN_PATH).await;
}

#[tokio::test]
async fn dead_browser_cookie_refused_403() {
    let case = Case::new(Script {
        cookie: Ok(false),
        ..Script::default()
    });
    for path in ROWS {
        browser_refusal(&case, request(path).header(COOKIE, browser_cookie("dead"))).await;
    }
}

#[tokio::test]
async fn remote_break_glass_answers_missing_auth() {
    let case = Case::new(Script::default());
    let credential = read_break_glass(case.home.path());
    let remote = ([192, 0, 2, 1], 4321).into();
    assert_eq!(
        case.refuse_from(
            request(RESTART_PATH).header(break_glass::HEADER, credential),
            StatusCode::UNAUTHORIZED,
            remote
        )
        .await,
        json!({"error":LOGIN_GUIDANCE,"code":"missing_auth"})
    );
    case.assert_no_port_call();
}

#[tokio::test]
async fn signed_headers_on_shutdown_are_not_signed_admission() {
    let case = Case::new(Script::default());
    for path in [SHUTDOWN_PATH, RESTART_SUPERVISOR] {
        assert_eq!(
            case.refuse(signed(request(path)), StatusCode::UNAUTHORIZED)
                .await,
            json!({"error":LOGIN_GUIDANCE,"code":"missing_auth"})
        );
    }
    case.assert_no_port_call();
}

async fn selector_refusal(case: &Case, builder: axum::http::request::Builder) {
    for header in session_credential::SESSION_SELECTOR_HEADERS {
        let builder = builder
            .headers_ref()
            .map(|headers| {
                let mut request = request(RESTART_PATH);
                request.headers_mut().unwrap().clone_from(headers);
                request.header(header, "fixture-selector")
            })
            .unwrap();
        assert_eq!(
            case.refuse(builder, StatusCode::FORBIDDEN).await,
            json!({"error":"Session selection requires a credential bound to that session","code":"session_requires_bound_credential"})
        );
    }
    case.assert_no_port_call();
}

#[tokio::test]
async fn selector_header_with_break_glass_refused_403() {
    let case = Case::new(Script::default());
    let credential = read_break_glass(case.home.path());
    selector_refusal(
        &case,
        request(RESTART_PATH).header(break_glass::HEADER, credential),
    )
    .await;
}

#[tokio::test]
async fn machine_bearer_with_selector_refused_403() {
    let case = Case::new(Script::default());
    selector_refusal(&case, bearer(RESTART_PATH, &key(), "Bearer")).await;
}

#[tokio::test]
async fn missing_auth_body_uses_login_guidance() {
    let case = Case::new(Script::default());
    assert_eq!(
        case.refuse(request(RESTART_PATH), StatusCode::UNAUTHORIZED)
            .await,
        json!({"error":LOGIN_GUIDANCE,"code":"missing_auth"})
    );
}

#[tokio::test]
async fn quoted_octal_browser_cookie_refused_403() {
    let case = Case::new(Script::default());
    let raw = r#"gobby_session="browser\055testing.synthetic""#;
    browser_refusal(&case, request(RESTART_PATH).header(COOKIE, raw)).await;
}

#[tokio::test]
async fn duplicate_cookie_browser_last_refused_403() {
    let case = Case::new(Script::default());
    let builder = request(RESTART_PATH)
        .header(COOKIE, "gobby_session=ordinary; k=v")
        .header(COOKIE, browser_cookie("synthetic"));
    browser_refusal(&case, builder).await;
}

#[test]
fn cookie_parser_matches_starlette_vectors() {
    // Oracle: .venv/bin/python -c, importing starlette.requests.Request. For each
    // list hs of header bytes, evaluate Request(dict(type="http", headers=
    // [(b"cookie", h) for h in hs])).cookies.get("gobby_session").
    let vectors: &[(&[&str], Option<&str>)] = &[
        (&[" bare ; = ; k=v"], None),
        (&[" gobby_session = alpha=beta ; k=v"], Some("alpha=beta")),
        (&[r#"gobby_session="hello\040world""#], Some("hello world")),
        (&[r#"gobby_session="a\\b\"c\q""#], Some("a\\b\"cq")),
        (&[r#"gobby_session="\377\400\078""#], Some("ÿ400078")),
        (&[r#"gobby_session="last\""#], Some("last\\")),
        (
            &[
                "gobby_session=first; gobby_session=second",
                "gobby_session=last",
            ],
            Some("last"),
        ),
        (&["gobby_session="], Some("")),
    ];
    for &(headers, expected) in vectors {
        let mut map = HeaderMap::new();
        for &value in headers {
            map.append(COOKIE, value.parse().unwrap());
        }
        assert_eq!(session_cookie(&map).as_deref(), expected, "{headers:?}");
    }
}

#[tokio::test]
async fn non_token_cookie_answers_session_invalid_without_port_call() {
    let case = Case::new(Script::default());
    assert_eq!(
        case.refuse(
            request(RESTART_PATH).header(COOKIE, "gobby_session=alpha=beta"),
            StatusCode::UNAUTHORIZED
        )
        .await,
        json!({"error":LOGIN_GUIDANCE,"code":"session_invalid"})
    );
    case.assert_no_port_call();
}

#[tokio::test]
async fn worker_receives_only_normalized_cookie() {
    let case = Case::new(Script::default());
    let request = request(RESTART_PATH)
        .header(COOKIE, r#"other=private; gobby_session="test\055token""#)
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        case.admit(request, peer()).await.ok(),
        Some(Caller::Cookie("test-token".into()))
    );
    assert_eq!(*case.script.cookies.lock().unwrap(), ["test-token"]);
}

#[tokio::test]
async fn signed_restart_with_browser_cookie_refused_403() {
    let case = Case::new(Script::default());
    let builder = signed(request(RESTART_PATH)).header(COOKIE, browser_cookie("live"));
    browser_refusal(&case, builder).await;
}

#[tokio::test]
async fn browser_cookie_with_valid_api_key_refused_403() {
    let case = Case::new(Script::default());
    for path in ROWS {
        browser_refusal(
            &case,
            bearer(path, &key(), "Bearer").header(COOKIE, browser_cookie("live")),
        )
        .await;
    }
}

#[tokio::test]
async fn browser_cookie_with_valid_break_glass_refused_403() {
    let case = Case::new(Script::default());
    let credential = read_break_glass(case.home.path());
    for path in ROWS {
        let builder = request(path)
            .header(break_glass::HEADER, &credential)
            .header(COOKIE, browser_cookie("live"));
        browser_refusal(&case, builder).await;
    }
}

#[tokio::test]
async fn browser_cookie_with_agent_bearer_refused() {
    let case = Case::new(Script::default());
    for path in [SHUTDOWN_PATH, LEASE_HANDOFF_PATH] {
        presence_refusal(
            &case,
            bearer(path, AGENT, "Bearer").header(COOKIE, browser_cookie("live")),
            path,
        )
        .await;
    }
    for path in [RESTART_PATH, RESTART_SUPERVISOR] {
        browser_refusal(
            &case,
            bearer(path, AGENT, "Bearer").header(COOKIE, browser_cookie("live")),
        )
        .await;
    }
}

#[tokio::test]
async fn signed_body_over_limit_refuses() {
    let case = Case::new(Script::default());
    let request = signed(request(RESTART_PATH))
        .body(Body::from(vec![0_u8; 1024 * 1024 + 1]))
        .unwrap();
    let response = case.admit(request, peer()).await.unwrap_err();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        response_json(*response).await["code"],
        "signed_request_rejected"
    );
    case.assert_no_port_call();
}

#[tokio::test]
async fn restart_supervisor_bearer_admission_uses_fastapi_boolean_and_last_scalar_value() {
    let python = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.venv/bin/python");
    let oracle = r#"
import json
import sys
from fastapi import FastAPI
from fastapi.testclient import TestClient
app = FastAPI()
@app.get("/")
def read(restart_supervisor: bool = False):
    return restart_supervisor
client = TestClient(app)
print(json.dumps([client.get("/?" + query).json() is True for query in sys.argv[1:]]))
"#;
    let queries = [
        "",
        "restart_supervisor=1",
        "restart_supervisor=ON",
        "restart_supervisor=t",
        "restart_supervisor=TRUE",
        "restart_supervisor=y",
        "restart_supervisor=YES",
        "restart_supervisor=0",
        "restart_supervisor=OFF",
        "restart_supervisor=f",
        "restart_supervisor=FALSE",
        "restart_supervisor=n",
        "restart_supervisor=NO",
        "restart_supervisor=invalid",
        "restart_supervisor=%74",
        "restart_supervisor=off&restart_supervisor=on",
        "restart_supervisor=on&restart_supervisor=off",
    ];
    let output = std::process::Command::new(python)
        .args(["-c", oracle])
        .args(queries)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let expected: Vec<bool> = serde_json::from_slice(&output.stdout).unwrap();
    let case = Case::new(Script::default());
    for (query, restart) in queries.into_iter().zip(expected) {
        let uri = format!("{SHUTDOWN_PATH}?{query}");
        let builder = bearer(&uri, AGENT, "Bearer");
        if restart {
            let caller = case
                .admit(builder.body(Body::empty()).unwrap(), peer())
                .await;
            assert!(matches!(caller, Ok(Caller::Managed)), "{query}: {caller:?}");
        } else {
            assert_eq!(
                case.refuse(builder, StatusCode::FORBIDDEN).await,
                json!({"detail": MANAGED_ACTIVATION_REFUSED}),
                "{query}"
            );
        }
    }
}

#[tokio::test]
async fn admitted_break_glass_is_honoured_without_reading_the_credential_file() {
    let case = Case::new(Script::default());
    assert!(!break_glass::path(case.home.path()).exists());
    let request = request(RESTART_PATH)
        .header(break_glass::HEADER, "anything")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        case.admit_with(request, Admission::Admitted(Admitted::BreakGlass))
            .await
            .ok(),
        Some(Caller::BreakGlass("anything".into()))
    );
    case.assert_no_port_call();
}

#[tokio::test]
async fn a_valid_break_glass_header_under_a_browser_verdict_stays_the_cookie() {
    let case = Case::new(Script::default());
    let credential = read_break_glass(case.home.path());
    let request = request(RESTART_PATH)
        .header(break_glass::HEADER, credential)
        .header(COOKIE, "gobby_session=test-token")
        .body(Body::empty())
        .unwrap();
    let verdict = Admission::Admitted(Admitted::Browser {
        user_id: "user-1".into(),
    });
    assert_eq!(
        case.admit_with(request, verdict).await.ok(),
        Some(Caller::Cookie("test-token".into()))
    );
    assert_eq!(*case.script.cookies.lock().unwrap(), ["test-token"]);
}

/// The claim's refusal of an agent bearer on restart under `verdict`, with no port call.
async fn bearer_under_verdict_refusal(verdict: Admission) -> Value {
    let case = Case::new(Script::default());
    let request = bearer(RESTART_PATH, AGENT, "Bearer")
        .body(Body::empty())
        .unwrap();
    let response = case.admit_with(request, verdict).await.unwrap_err();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    case.assert_no_port_call();
    response_json(*response).await
}

#[tokio::test]
async fn an_unauthenticated_agent_bearer_on_restart_never_reaches_managed_admission() {
    assert_eq!(
        bearer_under_verdict_refusal(Admission::Unauthenticated).await,
        json!({"error":LOGIN_GUIDANCE,"code":"missing_auth"})
    );
}

#[tokio::test]
async fn a_rejected_agent_bearer_on_restart_never_reaches_managed_admission() {
    let refusal = Refusal::new(StatusCode::UNAUTHORIZED, Some("invalid_token"));
    assert_eq!(
        bearer_under_verdict_refusal(Admission::Rejected(refusal)).await,
        json!({"error":LOGIN_GUIDANCE,"code":"missing_auth"})
    );
}

#[tokio::test]
async fn an_agent_renewal_bearer_on_restart_is_not_permitted_without_managed_admission() {
    assert_eq!(
        bearer_under_verdict_refusal(Admission::Admitted(Admitted::AgentRenewal(agent_claims())))
            .await,
        json!({"error":"Request rejected","code":"route_not_permitted"})
    );
}

#[tokio::test]
async fn an_internal_caller_bearer_on_restart_is_not_permitted_without_managed_admission() {
    let verdict = Admission::Admitted(Admitted::Internal {
        family: "x",
        on_behalf: None,
    });
    assert_eq!(
        bearer_under_verdict_refusal(verdict).await,
        json!({"error":"Request rejected","code":"route_not_permitted"})
    );
}
