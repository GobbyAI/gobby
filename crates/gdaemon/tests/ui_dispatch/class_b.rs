use std::collections::BTreeMap;
use std::fs;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use axum::routing::get;
use gobby_core::admission::AgentClaims;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::route_family::{BoxFut, RouteFamily};
use gobby_daemon::front_door::admission::agent::AuthorityUnavailable;
use gobby_daemon::front_door::admission::browser::{
    BrowserTestingOwner, BrowserTestingRegistry, CapabilityLiveness,
};
use gobby_daemon::front_door::routes::RouteTable;
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_daemon::startup::StartForm;

use super::fixture::{Site, door, send};

const PROJECT: &str = "00000000-0000-4000-8000-000000000023";
const SPA: &str = "<main>class B SPA</main>";

struct LiveTestProject;

impl CapabilityLiveness for LiveTestProject {
    fn try_is_live<'a>(
        &'a self,
        claims: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        Box::pin(async { Ok(claims.project_id == PROJECT) })
    }
}

fn live_cookie() -> (Arc<BrowserTestingRegistry>, String) {
    let registry = Arc::new(BrowserTestingRegistry::new());
    let token = registry.mint(
        "webui-test-user",
        &AgentClaims {
            kind: "agent_run".into(),
            session_id: "ui-fixture-session".into(),
            project_id: PROJECT.into(),
            machine_id: "ui-fixture-machine".into(),
            agent_run_id: Some("ui-fixture-run".into()),
            managed_execution_id: None,
            iat: 0,
            exp: 0,
        },
    );
    (registry, format!("gobby_session={token}"))
}

fn native_owner(state: FrontDoorState, registry: Arc<BrowserTestingRegistry>) -> FrontDoorState {
    state.with_browser_testing(
        BrowserTestingOwner::Native,
        registry,
        Arc::new(LiveTestProject),
    )
}

fn request(method: Method, path: &str, cookie: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(path)
        .header("host", "localhost")
        .header("cookie", cookie)
        .body(Body::empty())
        .expect("class B request")
}

fn site() -> Site {
    let site = Site::new();
    let dist = site.web().join("dist");
    fs::create_dir_all(dist.join("assets")).expect("create assets directory");
    fs::write(dist.join("index.html"), SPA).expect("write SPA");
    fs::write(dist.join("assets/app.js"), "const fixture = true;").expect("write asset");
    site
}

#[tokio::test]
async fn class_b_spa_get_served_native() {
    let site = site();
    let (registry, cookie) = live_cookie();
    let (state, calls) = site.state("production", StartForm::Worker).await;
    let app = door(native_owner(state, registry), &[], RouteBackend::Native).await;
    let answer = send(&app, request(Method::GET, "/fixture-spa/page", &cookie)).await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(answer.body.as_ref(), SPA.as_bytes());
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn class_b_mounted_asset_served_native() {
    let site = site();
    let (registry, cookie) = live_cookie();
    let (state, calls) = site.state("production", StartForm::Worker).await;
    let app = door(native_owner(state, registry), &[], RouteBackend::Native).await;
    let answer = send(&app, request(Method::GET, "/assets/app.js", &cookie)).await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(answer.body.as_ref(), b"const fixture = true;");
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn class_b_post_ui_path_gets_the_native_production_405() {
    let site = site();
    let (registry, cookie) = live_cookie();
    let (state, calls) = site.state("production", StartForm::Worker).await;
    let app = door(native_owner(state, registry), &[], RouteBackend::Native).await;
    let answer = send(&app, request(Method::POST, "/fixture-spa/page", &cookie)).await;
    assert_eq!(answer.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(answer.headers["allow"], "GET");
    assert_eq!(answer.body.as_ref(), br#"{"detail":"Method Not Allowed"}"#);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn class_b_post_ui_path_passes_through_unauthenticated() {
    let site = site();
    let (vite, vite_calls) =
        crate::common::recording_listener("127.0.0.1:0".parse().expect("Vite address")).await;
    site.set_vite_port(vite.port());
    let (registry, cookie) = live_cookie();
    for mode in ["production", "dev"] {
        let (state, worker_calls) = site.state(mode, StartForm::Worker).await;
        let app = door(
            native_owner(state, Arc::clone(&registry)),
            &[],
            RouteBackend::Native,
        )
        .await;
        let path = "/fixture-spa/page";
        let mut anonymous = request(Method::POST, path, &cookie);
        anonymous.headers_mut().remove("cookie");
        let before_vite = vite_calls.load(Ordering::SeqCst);
        let baseline = send(&app, anonymous).await;
        let baseline_worker_calls = worker_calls.load(Ordering::SeqCst);
        let baseline_vite_calls = vite_calls.load(Ordering::SeqCst) - before_vite;

        let answer = send(&app, request(Method::POST, path, &cookie)).await;
        assert_eq!(answer.status, baseline.status, "{mode}");
        assert_eq!(
            answer.headers.get("allow"),
            baseline.headers.get("allow"),
            "{mode}"
        );
        assert_eq!(answer.body, baseline.body, "{mode}");
        assert_eq!(
            worker_calls.load(Ordering::SeqCst),
            2 * baseline_worker_calls,
            "{mode}"
        );
        assert_eq!(
            vite_calls.load(Ordering::SeqCst) - before_vite,
            2 * baseline_vite_calls,
            "{mode}"
        );
    }
}

struct ScopeNone;

impl RouteFamily<FrontDoorState> for ScopeNone {
    fn name(&self) -> &'static str {
        "ui-class-b-scope-fixture"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &["/api/fixture-ui-scope"]
    }

    fn default_backend(&self) -> RouteBackend {
        RouteBackend::Native
    }

    fn router(&self) -> Router<FrontDoorState> {
        Router::new().route("/api/fixture-ui-scope", get(|| async { "native fixture" }))
    }
}

#[tokio::test]
async fn class_b_declined_path_without_native_claimant_relays_to_python() {
    let site = site();
    let (registry, cookie) = live_cookie();
    let mut answers = Vec::new();
    for backend in [RouteBackend::Proxy, RouteBackend::Native] {
        let (state, calls) = site.state("production", StartForm::Worker).await;
        let app = door(native_owner(state, Arc::clone(&registry)), &[], backend).await;
        let answer = send(
            &app,
            request(Method::GET, "/api/fixture-ui-unclaimed", &cookie),
        )
        .await;
        assert_eq!(answer.status, StatusCode::OK);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        answers.push(answer.body);
    }
    assert_eq!(answers[0].as_ref(), b"recorded");
    assert_eq!(answers[0], answers[1]);
}

#[tokio::test]
async fn class_b_declined_path_scope_none_family_own_403() {
    let site = site();
    let (registry, cookie) = live_cookie();
    let mut answers = Vec::new();
    for backend in [RouteBackend::Proxy, RouteBackend::Native] {
        let (state, calls) = site.state("production", StartForm::Worker).await;
        let app = door(
            native_owner(state, Arc::clone(&registry)),
            &[&ScopeNone],
            backend,
        )
        .await;
        let answer = send(&app, request(Method::GET, "/api/fixture-ui-scope", &cookie)).await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        answers.push(answer.body);
    }
    assert_eq!(answers[0], answers[1]);
}

/// A door whose routing table has no family at all, so no UI is registered.
fn unregistered(state: FrontDoorState) -> FrontDoor {
    let table = RouteTable::new(&[], &BTreeMap::new(), &state);
    FrontDoor::new(state, table)
}

/// A confined class B caller on a daemon-owned path no family claims gets the same answer,
/// and reaches the worker as often, with the UI mounted as with no UI registered: on an
/// unclaimed path and on the voice grant routes no family binds.
#[tokio::test]
async fn class_b_daemon_owned_paths_answer_alike_with_the_ui_mounted_or_unregistered() {
    let site = site();
    let (registry, cookie) = live_cookie();
    let routes = [
        (Method::GET, "/api/fixture-ui-unclaimed"),
        (Method::GET, "/api/voice/status"),
        (Method::POST, "/api/voice/transcribe"),
    ];
    let mut answers = Vec::new();
    for mounted in [true, false] {
        let mut seen = Vec::new();
        for (method, path) in &routes {
            let (state, calls) = site.state("production", StartForm::Worker).await;
            let state = native_owner(state, Arc::clone(&registry));
            let app = if mounted {
                door(state, &[], RouteBackend::Native).await
            } else {
                unregistered(state)
            };
            let answer = send(&app, request(method.clone(), path, &cookie)).await;
            seen.push((
                method.clone(),
                *path,
                answer.status,
                answer.body,
                calls.load(Ordering::SeqCst),
            ));
        }
        answers.push(seen);
    }
    assert_eq!(answers[0], answers[1], "mounted, then unregistered");
}
