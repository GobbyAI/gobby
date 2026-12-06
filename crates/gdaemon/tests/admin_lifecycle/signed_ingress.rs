//! Signed restarts through the public ingress: the signed verifier owns the credential
//! decision before ordinary key authentication, the machine selector and bearer presence.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use axum::body::Body;
use axum::http::header::{AUTHORIZATION, COOKIE};
use axum::http::request::Builder;
use axum::http::{Request, StatusCode};
use gobby_core::{api_key_format, break_glass};
use gobby_daemon::admin_lifecycle::ports::SignedHeaders;
use gobby_daemon::front_door::FrontDoor;
use gobby_daemon::front_door::auth::{AuthState, KeyResolver, ResolveFuture};
use gobby_daemon::front_door::proxy::client_for;
use gobby_daemon::front_door::registry::FAMILIES;
use gobby_daemon::lifecycle::stop::control::{StopControl, StopRequests};
use gobby_daemon::lifecycle::worker_handshake::RunnerMode;
use gobby_daemon::startup::StartForm;
use serde_json::{Value, json};

use super::seat::with_credentials;
use super::support::{Script, context, key, native_door, peer, ports, request, state};
use super::{AGENT, RESTART_PATH, browser_cookie, read_break_glass, response_json, signed};

const SIGNED_HEADERS: [&str; 3] = [
    "x-gobby-signed-payload",
    "x-gobby-signed-nonce",
    "x-gobby-signed-mac",
];

/// Which ordinary key resolver the front door holds.
enum Resolver {
    /// The fixture key resolves; any other key does not.
    Fixture,
    /// The hub lookup fails.
    Outage,
    /// No resolver is configured.
    Absent,
}

struct Outage;

impl KeyResolver for Outage {
    fn resolve<'a>(&'a self, _key_hash: &'a str) -> ResolveFuture<'a> {
        Box::pin(async { Err(anyhow::anyhow!("hub unreachable")) })
    }
}

struct Ingress {
    home: tempfile::TempDir,
    stop: StopControl,
    door: FrontDoor,
    script: Arc<Script>,
    requests: StopRequests,
}

impl Ingress {
    fn new(script: Script, resolver: Resolver) -> Self {
        let home = tempfile::tempdir().unwrap();
        let (stop, requests) = StopControl::new();
        let script = Arc::new(script);
        let mut state = state(
            peer(),
            context(
                home.path(),
                RunnerMode::Rust,
                Some(ports(script.clone(), stop.clone())),
            ),
        );
        // The support state already holds the fixture resolver.
        let replacement: Option<Option<Arc<dyn KeyResolver>>> = match resolver {
            Resolver::Fixture => None,
            Resolver::Outage => Some(Some(Arc::new(Outage))),
            Resolver::Absent => Some(None),
        };
        if let Some(resolver) = replacement {
            state.auth = Arc::new(
                AuthState::new("fixture-door-proof".into(), resolver, Default::default()).unwrap(),
            );
        }
        state.client = client_for(StartForm::NoWorker);
        let state = with_credentials(state, home.path());
        Self {
            door: native_door(state, FAMILIES),
            home,
            stop,
            script,
            requests,
        }
    }

    async fn send(&self, request: Request<Body>) -> (StatusCode, Value) {
        let response = self.door.handle(request, peer(), false).await;
        let status = response.status();
        (status, response_json(response).await)
    }

    /// The request was refused as a signed request, before any port call or stop.
    async fn assert_signed_rejected(&mut self, request: Request<Body>) {
        let target = request.uri().clone();
        let (status, body) = self.send(request).await;
        assert_eq!(
            (status, body),
            (
                StatusCode::UNAUTHORIZED,
                json!({"error":"Request rejected","code":"signed_request_rejected"})
            ),
            "{target}"
        );
        self.assert_untouched();
    }

    /// The request reached the managed port with its signed headers and restarted.
    async fn assert_signed_restart(&mut self, request: Request<Body>) {
        let target = request.uri().clone();
        let (status, body) = self.send(request).await;
        assert_eq!(status, StatusCode::OK, "{target}: {body}");
        assert_eq!(body["status"], "restarting");
        let mut observed = self.script.managed_requests.lock().unwrap();
        let [managed] = observed.as_slice() else {
            panic!("expected one managed port call: {observed:?}")
        };
        assert_eq!(
            managed.signed,
            Some(SignedHeaders {
                payload: "payload".into(),
                nonce: "nonce".into(),
                mac: "mac".into(),
            })
        );
        observed.clear();
        assert!(self.script.cookies.lock().unwrap().is_empty());
        assert!(self.requests.try_recv().is_some(), "{target} committed");
    }

    fn assert_untouched(&mut self) {
        assert!(self.script.managed_requests.lock().unwrap().is_empty());
        assert!(self.script.cookies.lock().unwrap().is_empty());
        assert_eq!(self.script.protected_calls.load(Ordering::Relaxed), 0);
        assert!(self.requests.try_recv().is_none());
        assert!(!self.home.path().join("shutdown_source.json").exists());
    }
}

/// `builder` once with each signed header alone.
fn partial(builder: impl Fn() -> Builder) -> impl Iterator<Item = Request<Body>> {
    SIGNED_HEADERS.into_iter().map(move |name| {
        builder()
            .header(name, "fixture")
            .body(Body::empty())
            .unwrap()
    })
}

fn unknown_key() -> String {
    api_key_format::encode(&[7; 32])
}

#[tokio::test]
async fn partial_signed_header_with_an_unknown_api_key_takes_the_signed_path() {
    // test-quality: allow NO_ASSERTION -- Ingress::assert_signed_rejected asserts each 401 and that no port ran
    let mut ingress = Ingress::new(Script::default(), Resolver::Fixture);
    let builder =
        || request(RESTART_PATH).header(AUTHORIZATION, format!("Bearer {}", unknown_key()));
    for request in partial(builder) {
        ingress.assert_signed_rejected(request).await;
    }
}

#[tokio::test]
async fn partial_signed_header_with_a_malformed_authorization_takes_the_signed_path() {
    // test-quality: allow NO_ASSERTION -- Ingress::assert_signed_rejected asserts each 401 and that no port ran
    let mut ingress = Ingress::new(Script::default(), Resolver::Fixture);
    for request in partial(|| request(RESTART_PATH).header(AUTHORIZATION, "malformed")) {
        ingress.assert_signed_rejected(request).await;
    }
}

#[tokio::test]
async fn partial_signed_header_during_a_resolver_outage_takes_the_signed_path() {
    // test-quality: allow NO_ASSERTION -- Ingress::assert_signed_rejected asserts each 401 and that no port ran
    for resolver in [Resolver::Outage, Resolver::Absent] {
        let mut ingress = Ingress::new(Script::default(), resolver);
        let builder = || request(RESTART_PATH).header(AUTHORIZATION, format!("Bearer {}", key()));
        for request in partial(builder) {
            ingress.assert_signed_rejected(request).await;
        }
    }
}

#[tokio::test]
async fn signed_restart_during_a_resolver_outage_reaches_the_signed_verifier() {
    // test-quality: allow NO_ASSERTION -- Ingress::assert_signed_restart asserts the 200, the managed call and the stop
    for resolver in [Resolver::Outage, Resolver::Absent] {
        let mut ingress = Ingress::new(Script::default(), resolver);
        let request = signed(request(RESTART_PATH))
            .header(AUTHORIZATION, format!("Bearer {}", key()))
            .body(Body::empty())
            .unwrap();
        ingress.assert_signed_restart(request).await;
    }
}

#[tokio::test]
async fn signed_restart_with_a_machine_selector_reaches_the_signed_verifier() {
    // test-quality: allow NO_ASSERTION -- Ingress::assert_signed_restart asserts the 200, the managed call and the stop
    let mut ingress = Ingress::new(Script::default(), Resolver::Fixture);
    let key_and_selector = signed(request(RESTART_PATH))
        .header(AUTHORIZATION, format!("Bearer {}", key()))
        .header("x-gobby-session-id", "fixture-session")
        .body(Body::empty())
        .unwrap();
    ingress.assert_signed_restart(key_and_selector).await;

    let mut ingress = Ingress::new(Script::default(), Resolver::Fixture);
    let break_glass_and_selector = signed(request(RESTART_PATH))
        .header(break_glass::HEADER, read_break_glass(ingress.home.path()))
        .header("x-gobby-session-id", "fixture-session")
        .body(Body::empty())
        .unwrap();
    ingress
        .assert_signed_restart(break_glass_and_selector)
        .await;
}

/// A partial signed request with a key or break-glass session selector takes the signed
/// path, never the selector's bound-credential refusal.
#[tokio::test]
async fn partial_signed_header_with_a_machine_selector_takes_the_signed_path() {
    // test-quality: allow NO_ASSERTION -- Ingress::assert_signed_rejected asserts each 401 and that no port ran
    let mut ingress = Ingress::new(Script::default(), Resolver::Fixture);
    let key_and_selector = || {
        request(RESTART_PATH)
            .header(AUTHORIZATION, format!("Bearer {}", key()))
            .header("x-gobby-session-id", "fixture-session")
    };
    for request in partial(key_and_selector) {
        ingress.assert_signed_rejected(request).await;
    }

    let mut ingress = Ingress::new(Script::default(), Resolver::Fixture);
    let secret = read_break_glass(ingress.home.path());
    let break_glass_and_selector = || {
        request(RESTART_PATH)
            .header(break_glass::HEADER, secret.as_str())
            .header("x-gobby-session-id", "fixture-session")
    };
    for request in partial(break_glass_and_selector) {
        ingress.assert_signed_rejected(request).await;
    }
}

#[tokio::test]
async fn signed_restart_with_mixed_credentials_reaches_the_signed_verifier() {
    // test-quality: allow NO_ASSERTION -- Ingress::assert_signed_restart asserts the 200, the managed call and the stop
    let mixed: [fn() -> Builder; 4] = [
        // An agent bearer beside a second Authorization value.
        || {
            signed(request(RESTART_PATH))
                .header(AUTHORIZATION, format!("Bearer {AGENT}"))
                .header(AUTHORIZATION, format!("Bearer {}", key()))
        },
        // An unknown API key.
        || signed(request(RESTART_PATH)).header(AUTHORIZATION, format!("Bearer {}", unknown_key())),
        // Control: an ordinary session cookie beside an API key. This case also passed
        // before the signed-first ingress, so it pins the route rather than the fix.
        || {
            signed(request(RESTART_PATH))
                .header(AUTHORIZATION, format!("Bearer {}", key()))
                .header(COOKIE, "gobby_session=ordinary")
        },
        // A malformed Authorization value.
        || signed(request(RESTART_PATH)).header(AUTHORIZATION, "malformed"),
    ];
    for builder in mixed {
        let mut ingress = Ingress::new(Script::default(), Resolver::Fixture);
        ingress
            .assert_signed_restart(builder().body(Body::empty()).unwrap())
            .await;
    }
}

#[tokio::test]
async fn signed_restart_meets_the_shutdown_gate_after_its_shape_check() {
    let mut ingress = Ingress::new(Script::default(), Resolver::Fixture);
    let first = request(RESTART_PATH)
        .header(AUTHORIZATION, format!("Bearer {}", key()))
        .body(Body::empty())
        .unwrap();
    assert_eq!(ingress.send(first).await.0, StatusCode::OK);
    assert!(ingress.requests.try_recv().is_some());
    assert!(ingress.stop.in_progress());
    // A well-formed signed set is still unverified at the shutdown gate, so it gets the
    // generic closed answer and learns nothing of the running stop.
    let complete = signed(request(RESTART_PATH)).body(Body::empty()).unwrap();
    let (status, body) = ingress.send(complete).await;
    assert_eq!(
        (status, body),
        (
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"error": "Service unavailable", "code": "service_unavailable"})
        )
    );
    // An incomplete set, or one whose query repeats a restart flag, is refused as signed
    // first: the shape is the signed verifier's own first check.
    for request in [
        request(RESTART_PATH)
            .header(SIGNED_HEADERS[0], "fixture")
            .body(Body::empty())
            .unwrap(),
        signed(request(&format!("{RESTART_PATH}?force=true&force=false")))
            .body(Body::empty())
            .unwrap(),
    ] {
        let (status, body) = ingress.send(request).await;
        assert_eq!(
            (status, body),
            (
                StatusCode::UNAUTHORIZED,
                json!({"error":"Request rejected","code":"signed_request_rejected"})
            )
        );
    }
    assert!(ingress.script.managed_requests.lock().unwrap().is_empty());
    assert!(
        ingress.stop.in_progress(),
        "the running stop keeps its intent"
    );
}

#[tokio::test]
async fn signed_restart_with_a_browser_testing_cookie_never_reaches_the_signed_verifier() {
    let mut ingress = Ingress::new(Script::default(), Resolver::Fixture);
    for request in [
        signed(request(RESTART_PATH)).header(COOKIE, browser_cookie("fixture")),
        request(RESTART_PATH)
            .header(SIGNED_HEADERS[1], "fixture")
            .header(COOKIE, browser_cookie("fixture")),
    ] {
        let (status, body) = ingress.send(request.body(Body::empty()).unwrap()).await;
        assert!(status.is_client_error(), "{status}: {body}");
        assert_ne!(body["code"], "signed_request_rejected");
        ingress.assert_untouched();
    }
}

/// The MAC covers the sorted query pairs while the handler reads a scalar flag's last
/// occurrence, so a repeated flag the restart handler reads is refused before any action.
#[tokio::test]
async fn signed_restart_refuses_a_repeated_restart_flag_before_any_action() {
    // test-quality: allow NO_ASSERTION -- Ingress::assert_signed_rejected and assert_signed_restart assert each outcome
    let protected = Script {
        protected: Ok(vec![
            json!({"job_name": "run in progress", "elapsed_seconds": 1.0}),
        ]),
        ..Script::default()
    };
    let mut ingress = Ingress::new(protected, Resolver::Fixture);
    for query in [
        "force=false&force=true",
        "%66orce=false&force=true",
        "force=true&force=true",
        "force=true&terminals=false&terminals=true",
        "terminals=0&force=1&terminals=1",
    ] {
        let request = signed(request(&format!("{RESTART_PATH}?{query}")))
            .body(Body::empty())
            .unwrap();
        ingress.assert_signed_rejected(request).await;
    }
    let single = signed(request(&format!(
        "{RESTART_PATH}?force=true&terminals=true&opaque=1&opaque=2"
    )))
    .body(Body::empty())
    .unwrap();
    ingress.assert_signed_restart(single).await;
}
