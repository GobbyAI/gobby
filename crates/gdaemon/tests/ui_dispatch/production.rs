use std::fs;
use std::sync::atomic::Ordering;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use axum::routing::get;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::break_glass;
use gobby_core::route_family::RouteFamily;
use gobby_daemon::front_door::FrontDoorState;
use gobby_daemon::startup::StartForm;

use super::fixture::{Answer, Site, door, send};

const INDEX: &str = "<main>SPA fixture</main>";
const NO_ENTRY: &str = "/api/fixture-missing";

fn production_site() -> Site {
    let site = Site::new();
    let dist = site.web().join("dist");
    fs::create_dir(&dist).expect("create dist");
    fs::write(dist.join("index.html"), INDEX).expect("write SPA index");
    site
}

fn request(method: Method, path: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(path)
        .body(Body::empty())
        .expect("UI request")
}

const TABLE_ENTRY: &str = "/fixture-spa/registered";
const OWNED_TABLE_ENTRY: &str = "/api/fixture-registered";

struct RegisteredUiPath;

impl RouteFamily<FrontDoorState> for RegisteredUiPath {
    fn name(&self) -> &'static str {
        "ui-path-fixture"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &[TABLE_ENTRY, OWNED_TABLE_ENTRY]
    }

    fn default_backend(&self) -> RouteBackend {
        RouteBackend::Native
    }

    fn router(&self) -> Router<FrontDoorState> {
        let native_entry = get(|| async { "native entry" });
        Router::new()
            .route(TABLE_ENTRY, native_entry.clone())
            .route(OWNED_TABLE_ENTRY, native_entry)
    }
}

#[tokio::test]
async fn native_table_entry_keeps_its_ui_path_with_worker_off() {
    let (answer, dials) = native_entry_with_worker_off(TABLE_ENTRY).await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(answer.body.as_ref(), b"native entry");
    assert_eq!(dials, 0);
}

#[tokio::test]
async fn native_table_entry_keeps_its_owned_path_with_worker_off() {
    let (answer, dials) = native_entry_with_worker_off(OWNED_TABLE_ENTRY).await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(answer.body.as_ref(), b"native entry");
    assert_eq!(dials, 0);
}

async fn native_entry_with_worker_off(path: &str) -> (Answer, usize) {
    let site = production_site();
    let (state, calls) = site.state("production", StartForm::NoWorker).await;
    let mut request = request(Method::GET, path);
    let credential_home = tempfile::tempdir().expect("fixture credential home");
    let state = if path == OWNED_TABLE_ENTRY {
        break_glass::ensure_credential(credential_home.path()).expect("create fixture credential");
        let credential = break_glass::credential(&break_glass::path(credential_home.path()))
            .expect("read fixture credential");
        request.headers_mut().insert(
            break_glass::HEADER,
            credential.parse().expect("fixture credential header"),
        );
        state.with_credential_home(credential_home.path().to_owned())
    } else {
        state
    };
    let app = door(state, &[&RegisteredUiPath], RouteBackend::Native).await;
    let answer = send(&app, request).await;
    (answer, calls.load(Ordering::SeqCst))
}

#[tokio::test]
async fn owned_path_worker_on_proxied() {
    let site = production_site();
    let (state, calls) = site.state("production", StartForm::Worker).await;
    let app = door(state, &[], RouteBackend::Native).await;
    for path in [NO_ENTRY, "/%61pi/fixture-missing"] {
        let answer = send(&app, request(Method::GET, path)).await;
        assert_eq!(answer.status, StatusCode::OK, "{path}");
        assert_eq!(answer.body.as_ref(), b"recorded", "{path}");
    }
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn owned_path_worker_off_get_404() {
    let site = production_site();
    let (state, calls) = site.state("production", StartForm::NoWorker).await;
    let app = door(state, &[], RouteBackend::Native).await;
    for path in [NO_ENTRY, "/%61pi/fixture-missing"] {
        let answer = send(&app, request(Method::GET, path)).await;
        assert_eq!(answer.status, StatusCode::NOT_FOUND, "{path}");
        assert_eq!(answer.body.as_ref(), br#"{"detail":"Not Found"}"#, "{path}");
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn owned_path_worker_off_post_405() {
    let site = production_site();
    let (state, calls) = site.state("production", StartForm::NoWorker).await;
    let app = door(state, &[], RouteBackend::Native).await;
    let answer = send(&app, request(Method::POST, NO_ENTRY)).await;
    assert_eq!(answer.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(answer.headers["allow"], "GET");
    assert_eq!(answer.body.as_ref(), br#"{"detail":"Method Not Allowed"}"#);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn bare_assets_and_lookalikes_use_the_spa() {
    let site = production_site();
    fs::create_dir(site.web().join("dist/assets")).expect("create assets mount");
    let (state, calls) = site.state("production", StartForm::Worker).await;
    let app = door(state, &[], RouteBackend::Native).await;
    for path in ["/assets", "/assetsx", "/api-docs"] {
        let answer = send(&app, request(Method::GET, path)).await;
        assert_eq!(answer.status, StatusCode::OK, "{path}");
        assert_eq!(answer.body.as_ref(), INDEX.as_bytes(), "{path}");
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn two_mounts_report_their_own_allowed_methods() {
    let site = production_site();
    fs::create_dir(site.web().join("dist/assets")).expect("create assets mount");
    let (state, calls) = site.state("production", StartForm::Worker).await;
    let app = door(state, &[], RouteBackend::Native).await;
    for (method, path, allow) in [
        (Method::HEAD, "/fixture-spa/path", "GET"),
        (Method::POST, "/fixture-spa/path", "GET"),
        (Method::POST, "/assets/app.js", "GET, HEAD"),
    ] {
        let answer = send(&app, request(method, path)).await;
        assert_eq!(answer.status, StatusCode::METHOD_NOT_ALLOWED, "{path}");
        assert_eq!(answer.headers["allow"], allow, "{path}");
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

fn preflight(path: &str, requested_method: &str) -> Request<Body> {
    Request::builder()
        .method(Method::OPTIONS)
        .uri(path)
        .header("origin", "http://localhost:3000")
        .header("access-control-request-method", requested_method)
        .body(Body::empty())
        .expect("preflight")
}

#[tokio::test]
async fn declined_preflights_follow_the_startup_form() {
    let site = production_site();
    for (form, body, count) in [
        (StartForm::Worker, b"recorded".as_slice(), 3),
        (StartForm::NoWorker, b"OK".as_slice(), 0),
    ] {
        let (state, calls) = site.state("production", form).await;
        let app = door(state, &[], RouteBackend::Native).await;
        for (path, method) in [
            (NO_ENTRY, "GET"),
            ("/fixture-spa/path", "POST"),
            ("/assets/missing-mount.js", "GET"),
        ] {
            let answer = send(&app, preflight(path, method)).await;
            assert_eq!(answer.status, StatusCode::OK, "{path}");
            assert_eq!(answer.body.as_ref(), body, "{path}");
        }
        assert_eq!(calls.load(Ordering::SeqCst), count);
    }
}

#[tokio::test]
async fn active_production_mounts_own_their_preflights() {
    let site = production_site();
    fs::create_dir(site.web().join("dist/assets")).expect("create assets mount");
    let (state, calls) = site.state("production", StartForm::Worker).await;
    let app = door(state, &[], RouteBackend::Native).await;
    for (path, method) in [
        ("/fixture-spa/path", "GET"),
        ("/assets/app.js", "GET"),
        ("/assets/app.js", "POST"),
    ] {
        let answer = send(&app, preflight(path, method)).await;
        assert_eq!(answer.status, StatusCode::OK, "{path} {method}");
        assert_eq!(answer.body.as_ref(), b"OK", "{path} {method}");
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn production_mount_gates_in_order() {
    let site = Site::new();
    let web = site.web();
    let dist = web.join("dist");
    fs::remove_dir_all(&web).expect("remove web directory");
    for (mount, enabled, expected, dials) in [
        ("missing web", true, b"recorded".as_slice(), 1),
        ("missing dist", true, b"recorded".as_slice(), 1),
        ("missing index", true, b"recorded".as_slice(), 1),
        ("disabled", false, b"recorded".as_slice(), 1),
        ("mounted", true, INDEX.as_bytes(), 0),
    ] {
        let (state, calls) = site
            .state_with_enabled("production", StartForm::Worker, enabled)
            .await;
        let app = door(state, &[], RouteBackend::Native).await;
        let answer = send(&app, request(Method::GET, "/fixture-spa/path")).await;
        assert_eq!(answer.status, StatusCode::OK, "{mount}");
        assert_eq!(answer.body.as_ref(), expected, "{mount}");
        assert_eq!(calls.load(Ordering::SeqCst), dials, "{mount}");
        match mount {
            "missing web" => {
                fs::create_dir(&web).expect("create web directory");
                fs::write(web.join("package.json"), "{}\n").expect("write manifest");
            }
            "missing dist" => fs::create_dir(&dist).expect("create dist directory"),
            "missing index" => fs::write(dist.join("index.html"), INDEX).expect("write index"),
            _ => {}
        }
    }
}

#[tokio::test]
async fn present_dist_without_assets_serves_the_spa() {
    let site = production_site();
    let (state, calls) = site.state("production", StartForm::Worker).await;
    let app = door(state, &[], RouteBackend::Native).await;
    let answer = send(&app, request(Method::GET, "/assets/missing-mount.js")).await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(answer.body.as_ref(), INDEX.as_bytes());
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn file_ranges_are_served_by_both_production_mounts() {
    let site = production_site();
    let assets = site.web().join("dist/assets");
    fs::create_dir(&assets).expect("create assets mount");
    fs::write(assets.join("range.txt"), INDEX).expect("write range fixture");
    let (state, calls) = site.state("production", StartForm::Worker).await;
    let app = door(state, &[], RouteBackend::Native).await;
    for path in ["/fixture-spa/path", "/assets/range.txt"] {
        let mut request = request(Method::GET, path);
        request
            .headers_mut()
            .insert("range", "bytes=1-4".parse().unwrap());
        let answer = send(&app, request).await;
        assert_eq!(answer.status, StatusCode::PARTIAL_CONTENT, "{path}");
        assert_eq!(answer.headers["accept-ranges"], "bytes");
        assert_eq!(
            answer.headers["content-range"],
            format!("bytes 1-4/{}", INDEX.len())
        );
        assert_eq!(answer.headers["content-length"], "4");
        assert_eq!(answer.body.as_ref(), &INDEX.as_bytes()[1..5]);
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn dev_claims_allow_six_methods() {
    let site = Site::new();
    let (state, calls) = site.state("dev", StartForm::Worker).await;
    let app = door(state, &[], RouteBackend::Native).await;
    let path = "/fixture-dev/module";
    for method in ["GET", "HEAD", "POST", "PUT", "PATCH", "DELETE"] {
        let answer = send(&app, preflight(path, method)).await;
        assert_eq!(answer.status, StatusCode::OK, "{method}");
        assert_eq!(answer.body.as_ref(), b"OK", "{method}");
    }
    let answer = send(&app, request(Method::TRACE, path)).await;
    assert_eq!(answer.status, StatusCode::METHOD_NOT_ALLOWED);
    let mut allow: Vec<_> = answer.headers["allow"]
        .to_str()
        .expect("dev methods")
        .split(',')
        .map(str::trim)
        .collect();
    allow.sort_unstable();
    assert_eq!(allow, ["DELETE", "GET", "HEAD", "PATCH", "POST", "PUT"]);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn leading_double_slash_dev_forwarded() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind Vite stub");
    let site = Site::new();
    site.set_vite_port(listener.local_addr().expect("Vite address").port());
    let vite =
        axum::Router::new().fallback(|uri: axum::http::Uri| async move { uri.path().to_owned() });
    let server = tokio::spawn(async move { axum::serve(listener, vite).await });
    let (state, calls) = site.state("dev", StartForm::Worker).await;
    let app = door(state, &[], RouteBackend::Native).await;
    let answer = send(&app, request(Method::GET, "//api/fixture-missing")).await;
    server.abort();
    let _ = server.await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(answer.body.as_ref(), b"//api/fixture-missing");
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}
