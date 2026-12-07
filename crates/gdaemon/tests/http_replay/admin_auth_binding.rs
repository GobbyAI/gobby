//! R6's admin rows on the front door's class A cookie admission: one session lookup per
//! request, the verifier's answers as the refusals, and Python's CORS on credentialed
//! cross-origin calls and preflights.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

use axum::body::Body;
use axum::http::header::COOKIE;
use axum::http::{Method, Request, Response, StatusCode};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_daemon::admin_lifecycle::admission::admit;
use gobby_daemon::admin_lifecycle::bindings::SessionCookies;
use gobby_daemon::admin_lifecycle::ports::AdminLifecyclePorts;
use gobby_daemon::front_door::admission::cookie::SessionCookieVerifier;
use gobby_daemon::front_door::proxy::client_for;
use gobby_daemon::front_door::registry::FAMILIES;
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_daemon::lifecycle::stop::control::StopControl;
use gobby_daemon::lifecycle::worker_handshake::RunnerMode;
use gobby_daemon::startup::StartForm;
use gobby_test_support::database::RunDatabase;
use tokio::runtime::Runtime;

use crate::admin_lifecycle::support::{Failure, Script, context, native_door, peer, ports, state};
use crate::admin_lifecycle::{ROWS, response_json};
use crate::admission_cookie::{insert_session, run_database};
use crate::common;

const ORIGIN: &str = "http://localhost:5173";

fn runtime() -> Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

/// A run database with a live class A session `live`, and the one verifier both the front door
/// and R6 read through. The verifier's clock is read once per session row a lookup finds, so
/// its reads count the lookups of a live cookie. Fields drop in order: every connection
/// closes before the run database is dropped.
struct Rig {
    verifier: Arc<SessionCookieVerifier>,
    client: postgres::Client,
    clock_reads: Arc<AtomicUsize>,
    runtime: Runtime,
    _run: RunDatabase,
}

impl Rig {
    /// `None` when no test hub is configured.
    fn new() -> Option<Self> {
        let (run, mut client) = run_database()?;
        insert_session(&mut client, "live", "1 hour");
        let runtime = runtime();
        let pool = {
            let _entered = runtime.enter();
            Pool::build(
                run.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-admin-auth-binding-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )
            .unwrap()
        };
        let clock_reads = Arc::new(AtomicUsize::new(0));
        let reads = Arc::clone(&clock_reads);
        let clock = Arc::new(move || {
            reads.fetch_add(1, Ordering::SeqCst);
            SystemTime::now()
        });
        Some(Self {
            verifier: Arc::new(SessionCookieVerifier::with_clock(Arc::new(pool), clock)),
            client,
            clock_reads,
            runtime,
            _run: run,
        })
    }

    /// The door with R6's rows on `script` in `form`, both admissions reading this rig's
    /// verifier, with `backend` as the worker.
    fn door(
        &self,
        home: &Path,
        script: Arc<Script>,
        stop: StopControl,
        form: StartForm,
        backend: std::net::SocketAddr,
    ) -> FrontDoor {
        let ports = admin_ports(script, stop, &self.verifier);
        let mut state = state(backend, context(home, RunnerMode::Rust, Some(ports)));
        state.client = client_for(form);
        native_door(
            state.with_session_cookies(Arc::clone(&self.verifier)),
            FAMILIES,
        )
    }

    /// The no-worker door.
    fn no_worker_door(&self, home: &Path, script: Arc<Script>, stop: StopControl) -> FrontDoor {
        self.door(home, script, stop, StartForm::NoWorker, peer())
    }

    fn send(&self, door: &FrontDoor, request: Request<Body>) -> Response<Body> {
        let _entered = self.runtime.enter();
        self.runtime.block_on(door.handle(request, peer(), false))
    }
}

/// R6's ports on `script`, with the class A cookie read through `verifier`.
fn admin_ports(
    script: Arc<Script>,
    stop: StopControl,
    verifier: &Arc<SessionCookieVerifier>,
) -> AdminLifecyclePorts {
    let mut ports = ports(script, stop);
    ports.cookie = Arc::new(SessionCookies::new(Some(Arc::clone(verifier))));
    ports
}

/// A script whose every post-admission read is unreachable, so an admitted caller is answered
/// by the handler's 503 and nothing stops.
fn unreachable_script() -> Arc<Script> {
    Arc::new(Script {
        blockers: Err(Failure::Unreachable),
        protected: Err(Failure::Unreachable),
        ..Script::default()
    })
}

fn post(path: &str, cookie: &str) -> Request<Body> {
    Request::post(path)
        .header(COOKIE, format!("gobby_session={cookie}"))
        .body(Body::empty())
        .unwrap()
}

fn header(response: &Response<Body>, name: &str) -> Option<String> {
    response
        .headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

/// Each row with a live cookie costs exactly one session lookup: the front door's.
#[test]
fn one_lookup_per_request() {
    let Some(rig) = Rig::new() else { return };
    let home = tempfile::tempdir().unwrap();
    let (stop, _requests) = StopControl::new();
    let door = rig.no_worker_door(home.path(), unreachable_script(), stop.clone());
    let statuses = ROWS.map(|path| rig.send(&door, post(path, "live")).status());
    assert_eq!(statuses, [StatusCode::SERVICE_UNAVAILABLE; 3]);
    assert_eq!(rig.clock_reads.load(Ordering::SeqCst), ROWS.len());
    assert!(!stop.in_progress());
}

/// The verifier's own answers decide every row: a live session reaches the handler, and an
/// expired, unknown or empty one is refused 401 `session_invalid`. The expired row is deleted.
#[test]
fn admin_cookie_cases_on_real_verifier() {
    let Some(mut rig) = Rig::new() else { return };
    let home = tempfile::tempdir().unwrap();
    let mut observed = Vec::new();
    for path in ROWS {
        insert_session(&mut rig.client, "expired", "-1 hour");
        let (stop, _requests) = StopControl::new();
        let door = rig.no_worker_door(home.path(), unreachable_script(), stop.clone());
        for cookie in ["live", "expired", "unknown", ""] {
            let response = rig.send(&door, post(path, cookie));
            let status = response.status();
            let body = rig.runtime.block_on(response_json(response));
            observed.push((
                path,
                cookie,
                status,
                body["code"].as_str().map(str::to_owned),
            ));
        }
        let expired_rows: i64 = rig
            .client
            .query_one(
                "SELECT count(*) FROM auth_sessions \
                 WHERE token_hash = encode(sha256('expired'::bytea), 'hex')",
                &[],
            )
            .unwrap()
            .get(0);
        assert_eq!(expired_rows, 0, "{path}");
        assert!(!stop.in_progress());
    }
    let invalid = || Some("session_invalid".to_owned());
    let expected: Vec<_> = ROWS
        .into_iter()
        .flat_map(|path| {
            [
                (path, "live", StatusCode::SERVICE_UNAVAILABLE, None),
                (path, "expired", StatusCode::UNAUTHORIZED, invalid()),
                (path, "unknown", StatusCode::UNAUTHORIZED, invalid()),
                (path, "", StatusCode::UNAUTHORIZED, invalid()),
            ]
        })
        .collect();
    assert_eq!(observed, expected);
}

/// A session lookup that cannot be made refuses every row with the front door's 503, never
/// an admission.
#[test]
fn verifier_down_503() {
    let runtime = runtime();
    let _entered = runtime.enter();
    let pool = Pool::build(
        "postgresql://gobby_test:gobby_test@127.0.0.1:1/gobby_test",
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-admin-auth-binding-down".into(),
            acquire_timeout: Duration::from_millis(200),
        },
    )
    .unwrap();
    let verifier = Arc::new(SessionCookieVerifier::new(Arc::new(pool)));
    let home = tempfile::tempdir().unwrap();
    let script = unreachable_script();
    let (stop, _requests) = StopControl::new();
    let ports = admin_ports(Arc::clone(&script), stop.clone(), &verifier);
    let mut state = state(peer(), context(home.path(), RunnerMode::Rust, Some(ports)));
    state.client = client_for(StartForm::NoWorker);
    let door = native_door(state.with_session_cookies(verifier), FAMILIES);
    let observed = ROWS.map(|path| {
        let response = runtime.block_on(door.handle(post(path, "live"), peer(), false));
        let status = response.status();
        let body = runtime.block_on(response_json(response));
        (status, body["code"].as_str().map(str::to_owned))
    });
    let refused = (
        StatusCode::SERVICE_UNAVAILABLE,
        Some("key_resolver_unavailable".to_owned()),
    );
    assert_eq!(observed, [refused.clone(), refused.clone(), refused]);
    assert_eq!(script.protected_calls.load(Ordering::SeqCst), 0);
    assert!(!stop.in_progress());
}

/// A request that reaches the claim with no attached admission is refused with the typed 503,
/// never read as unauthenticated.
#[test]
fn missing_admission_typed_503() {
    let runtime = runtime();
    let home = tempfile::tempdir().unwrap();
    let script = Arc::new(Script::default());
    let (stop, _requests) = StopControl::new();
    let ports = ports(Arc::clone(&script), stop.clone());
    let state: FrontDoorState = state(peer(), context(home.path(), RunnerMode::Rust, None));
    let observed = ROWS.map(|path| {
        let (parts, body) = post(path, "live").into_parts();
        let response = runtime
            .block_on(admit(&state, &ports, &parts, body))
            .unwrap_err();
        let status = response.status();
        let body = runtime.block_on(response_json(response));
        (status, body["status"].as_str().map(str::to_owned))
    });
    let refused = (
        StatusCode::SERVICE_UNAVAILABLE,
        Some("unavailable".to_owned()),
    );
    assert_eq!(observed, [refused.clone(), refused.clone(), refused]);
    assert!(script.managed_requests.lock().unwrap().is_empty());
    assert!(!stop.in_progress());
}

/// A credentialed cross-origin call from an allowed origin carries Starlette's simple CORS
/// headers on each row's native answer.
#[test]
fn credentialed_cross_origin_post_cors_headers() {
    let Some(rig) = Rig::new() else { return };
    let home = tempfile::tempdir().unwrap();
    let (stop, _requests) = StopControl::new();
    let door = rig.no_worker_door(home.path(), unreachable_script(), stop.clone());
    let observed = ROWS.map(|path| {
        let mut request = post(path, "live");
        request
            .headers_mut()
            .insert("origin", ORIGIN.parse().unwrap());
        let response = rig.send(&door, request);
        (
            response.status(),
            header(&response, "access-control-allow-origin"),
            header(&response, "access-control-allow-credentials"),
            header(&response, "vary").is_some_and(|vary| vary.contains("Origin")),
        )
    });
    let decorated = (
        StatusCode::SERVICE_UNAVAILABLE,
        Some(ORIGIN.to_owned()),
        Some("true".to_owned()),
        true,
    );
    assert_eq!(observed, [decorated.clone(), decorated.clone(), decorated]);
    assert!(!stop.in_progress());
}

/// A preflight for each row is answered natively in the worker form: nothing reaches the
/// worker and no session is looked up, whatever cookie it carries.
#[test]
fn preflight_native_zero_worker_zero_db() {
    let Some(rig) = Rig::new() else { return };
    let home = tempfile::tempdir().unwrap();
    let (stop, _requests) = StopControl::new();
    let (backend, dialed) = {
        let _entered = rig.runtime.enter();
        rig.runtime
            .block_on(common::recording_listener("127.0.0.1:0".parse().unwrap()))
    };
    let door = rig.door(
        home.path(),
        unreachable_script(),
        stop.clone(),
        StartForm::Worker,
        backend,
    );
    let observed = ROWS.map(|path| {
        let request = Request::builder()
            .method(Method::OPTIONS)
            .uri(path)
            .header("origin", ORIGIN)
            .header("access-control-request-method", "POST")
            .header(COOKIE, "gobby_session=live")
            .body(Body::empty())
            .unwrap();
        let response = rig.send(&door, request);
        (
            response.status(),
            header(&response, "access-control-allow-origin"),
        )
    });
    let answered = (StatusCode::OK, Some(ORIGIN.to_owned()));
    assert_eq!(observed, [answered.clone(), answered.clone(), answered]);
    assert_eq!(dialed.load(Ordering::SeqCst), 0);
    assert_eq!(rig.clock_reads.load(Ordering::SeqCst), 0);
    assert!(!stop.in_progress());
}
