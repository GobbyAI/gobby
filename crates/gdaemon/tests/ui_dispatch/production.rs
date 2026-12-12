use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderValue, Method, Request, StatusCode};
use axum::routing::get;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::break_glass;
use gobby_core::route_family::RouteFamily;
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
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
        request.headers_mut().insert(
            break_glass::HEADER,
            fixture_credential(credential_home.path()),
        );
        state.with_credential_home(credential_home.path().to_owned())
    } else {
        state
    };
    let app = door(state, &[&RegisteredUiPath], RouteBackend::Native).await;
    let answer = send(&app, request).await;
    (answer, calls.load(Ordering::SeqCst))
}

fn fixture_credential(home: &std::path::Path) -> HeaderValue {
    break_glass::ensure_credential(home).expect("create fixture credential");
    break_glass::credential(&break_glass::path(home))
        .expect("read fixture credential")
        .parse()
        .expect("fixture credential header")
}

/// The answers to `method` on `path`, anonymous and then with the break-glass credential,
/// each as its status, its `allow` header and its body text.
async fn send_both(
    app: &FrontDoor,
    method: Method,
    path: &str,
    credential: &HeaderValue,
) -> [(StatusCode, Option<String>, String); 2] {
    let anonymous = send(app, request(method.clone(), path)).await;
    let mut admitted = request(method, path);
    admitted
        .headers_mut()
        .insert(break_glass::HEADER, credential.clone());
    let admitted = send(app, admitted).await;
    [anonymous, admitted].map(|answer| {
        let allow = answer
            .headers
            .get("allow")
            .map(|value| value.to_str().expect("an allow header").to_owned());
        let (status, body) = outcome(&answer);
        (status, allow, body)
    })
}

/// The no-worker form's answer to a request no route claims, as `health::not_found` gives.
fn unclaimed_not_found() -> (StatusCode, Option<String>, String) {
    (
        StatusCode::NOT_FOUND,
        None,
        r#"{"detail":"Not Found"}"#.to_owned(),
    )
}

/// A daemon-owned path answers as it does with the web UI family unregistered: the worker
/// form proxies it, anonymous or admitted.
#[tokio::test]
async fn owned_path_worker_on_proxied() {
    let site = production_site();
    let (state, calls) = site.state("production", StartForm::Worker).await;
    let home = tempfile::tempdir().expect("fixture credential home");
    let credential = fixture_credential(home.path());
    let app = door(
        state.with_credential_home(home.path().to_owned()),
        &[],
        RouteBackend::Native,
    )
    .await;
    let recorded = (StatusCode::OK, None, "recorded".to_owned());
    for path in [NO_ENTRY, "/%61pi/fixture-missing"] {
        let answers = send_both(&app, Method::GET, path, &credential).await;
        assert_eq!(answers, [recorded.clone(), recorded.clone()], "{path}");
    }
    assert_eq!(calls.load(Ordering::SeqCst), 4);
}

/// A daemon-owned path answers as it does with the web UI family unregistered: the
/// no-worker form gives a GET no route claims its 404, anonymous or admitted.
#[tokio::test]
async fn owned_path_worker_off_get_404() {
    let site = production_site();
    let (state, calls) = site.state("production", StartForm::NoWorker).await;
    let home = tempfile::tempdir().expect("fixture credential home");
    let credential = fixture_credential(home.path());
    let app = door(
        state.with_credential_home(home.path().to_owned()),
        &[],
        RouteBackend::Native,
    )
    .await;
    for path in [NO_ENTRY, "/%61pi/fixture-missing"] {
        let answers = send_both(&app, Method::GET, path, &credential).await;
        assert_eq!(
            answers,
            [unclaimed_not_found(), unclaimed_not_found()],
            "{path}"
        );
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

/// A daemon-owned path answers as it does with the web UI family unregistered: the
/// no-worker form gives a POST no route claims the same 404 as a GET, with no `allow`.
#[tokio::test]
async fn owned_path_worker_off_post_405() {
    let site = production_site();
    let (state, calls) = site.state("production", StartForm::NoWorker).await;
    let home = tempfile::tempdir().expect("fixture credential home");
    let credential = fixture_credential(home.path());
    let app = door(
        state.with_credential_home(home.path().to_owned()),
        &[],
        RouteBackend::Native,
    )
    .await;
    let answers = send_both(&app, Method::POST, NO_ENTRY, &credential).await;
    assert_eq!(answers, [unclaimed_not_found(), unclaimed_not_found()]);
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

#[cfg(unix)]
#[tokio::test]
async fn spa_fallback_index_must_resolve_inside_dist() {
    let site = production_site();
    let web = site.web();
    let dist = web.join("dist");
    fs::write(web.join("outside.html"), "outside fixture").expect("write outside fixture");
    fs::write(dist.join("inside.txt"), "inside fixture").expect("write inside fixture");
    fs::remove_file(dist.join("index.html")).expect("replace fixture index");
    std::os::unix::fs::symlink("../outside.html", dist.join("index.html"))
        .expect("link fallback index to outside fixture");
    let (state, calls) = site.state("production", StartForm::Worker).await;
    let app = door(state, &[], RouteBackend::Native).await;

    let inside = send(&app, request(Method::GET, "/inside.txt")).await;
    assert_eq!(inside.status, StatusCode::OK);
    assert_eq!(inside.body.as_ref(), b"inside fixture");

    let fallback = send(&app, request(Method::GET, "/fixture-spa/path")).await;
    assert_eq!(fallback.status, StatusCode::NOT_FOUND);
    assert_eq!(fallback.body.as_ref(), br#"{"detail":"Not Found"}"#);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

/// Python resolves an SPA path as `realpath` does: a `..` after a missing segment removes
/// that segment, and the symlink that follows is resolved before containment is checked, so
/// a link out of `dist` answers 404 (`src/gobby/servers/_app_ui.py`, `Path.resolve`).
#[cfg(unix)]
#[tokio::test]
async fn spa_dot_segments_cannot_reach_through_an_outside_link() {
    let site = production_site();
    let web = site.web();
    let dist = web.join("dist");
    let outside = web.join("outside");
    fs::create_dir(&outside).expect("create outside directory");
    fs::write(outside.join("secret"), "outside fixture").expect("write outside fixture");
    std::os::unix::fs::symlink("../outside", dist.join("link"))
        .expect("link dist/link to the outside directory");
    let (state, calls) = site.state("production", StartForm::Worker).await;
    let app = door(state, &[], RouteBackend::Native).await;

    for path in [
        "/link/secret",
        "/missing/../link/secret",
        "/missing/%2e%2e/link/secret",
    ] {
        let answer = send(&app, request(Method::GET, path)).await;
        assert_eq!(answer.status, StatusCode::NOT_FOUND, "{path}");
        assert_eq!(answer.body.as_ref(), br#"{"detail":"Not Found"}"#, "{path}");
    }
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
async fn assets_honor_validators_and_spa_files_keep_their_body() {
    let site = production_site();
    let assets = site.web().join("dist/assets");
    fs::create_dir(&assets).expect("create assets mount");
    fs::write(assets.join("cache.txt"), INDEX).expect("write cache fixture");
    let (state, calls) = site.state("production", StartForm::Worker).await;
    let app = door(state, &[], RouteBackend::Native).await;

    let first = send(&app, request(Method::GET, "/assets/cache.txt")).await;
    assert_eq!(first.status, StatusCode::OK);
    let spa_path = "/fixture-spa/path";
    let first_spa = send(&app, request(Method::GET, spa_path)).await;
    assert_eq!(first_spa.status, StatusCode::OK);
    for name in ["if-none-match", "if-modified-since"] {
        let source = if name == "if-none-match" {
            "etag"
        } else {
            "last-modified"
        };
        let mut conditional = request(Method::GET, "/assets/cache.txt");
        conditional
            .headers_mut()
            .insert(name, first.headers[source].clone());
        let cached = send(&app, conditional).await;
        assert_eq!(cached.status, StatusCode::NOT_MODIFIED, "{name}");
        assert_eq!(cached.headers["etag"], first.headers["etag"]);
        assert!(cached.body.is_empty());

        let mut conditional = request(Method::GET, spa_path);
        conditional
            .headers_mut()
            .insert(name, first_spa.headers[source].clone());
        let spa = send(&app, conditional).await;
        assert_eq!(spa.status, StatusCode::OK, "{name}");
        assert_eq!(spa.body.as_ref(), INDEX.as_bytes());
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn multiple_asset_ranges_use_multipart_only_when_if_range_matches() {
    let site = production_site();
    let assets = site.web().join("dist/assets");
    fs::create_dir(&assets).expect("create assets mount");
    fs::write(assets.join("range.txt"), "abcdefgh").expect("write range fixture");
    let (state, calls) = site.state("production", StartForm::Worker).await;
    let app = door(state, &[], RouteBackend::Native).await;
    let path = "/assets/range.txt";
    let first = send(&app, request(Method::GET, path)).await;
    assert_eq!(first.status, StatusCode::OK);

    let mut ranged = request(Method::GET, path);
    ranged
        .headers_mut()
        .insert("range", "bytes=0-1,5-6".parse().unwrap());
    ranged
        .headers_mut()
        .insert("if-range", first.headers["etag"].clone());
    let answer = send(&app, ranged).await;
    assert_eq!(answer.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        answer.headers["content-length"],
        answer.body.len().to_string()
    );
    let media_type = answer.headers["content-type"]
        .to_str()
        .expect("multipart media type");
    let boundary = media_type
        .strip_prefix("multipart/byteranges; boundary=")
        .expect("boundary");
    let expected = format!(
        "--{boundary}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Range: bytes 0-1/8\r\n\r\nab\r\n--{boundary}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Range: bytes 5-6/8\r\n\r\nfg\r\n--{boundary}--"
    );
    assert_eq!(answer.body.as_ref(), expected.as_bytes());

    let mut ranged = request(Method::GET, path);
    ranged
        .headers_mut()
        .insert("range", "bytes=0-1,5-6".parse().unwrap());
    ranged
        .headers_mut()
        .insert("if-range", "\"stale\"".parse().unwrap());
    let full = send(&app, ranged).await;
    assert_eq!(full.status, StatusCode::OK);
    assert_eq!(full.body.as_ref(), b"abcdefgh");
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

/// A doubled leading slash names a daemon-owned path by its first non-empty segment, so in
/// the dev mount it reaches Python, as with the web UI family unregistered, and never Vite.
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
    assert_eq!(answer.body.as_ref(), b"recorded");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

const VOICE_STATUS: &str = "/api/voice/status";
const VOICE_TRANSCRIBE: &str = "/api/voice/transcribe";

/// A break-glass request presenting a runtime grant, which Python's grant branch decides.
fn grant_bearing(method: Method, path: &str, credential: &HeaderValue) -> Request<Body> {
    let mut request = request(method, path);
    let headers = request.headers_mut();
    headers.insert(break_glass::HEADER, credential.clone());
    headers.insert(
        "x-gobby-runtime-grant",
        HeaderValue::from_static("fixture-grant"),
    );
    request
}

/// A door of `form` with the production UI mounted, whose credential home holds the
/// returned break-glass credential.
async fn mounted_with_credential(
    site: &Site,
    form: StartForm,
) -> (FrontDoor, Arc<AtomicUsize>, HeaderValue, tempfile::TempDir) {
    let (state, calls) = site.state("production", form).await;
    let home = tempfile::tempdir().expect("fixture credential home");
    let credential = fixture_credential(home.path());
    let app = door(
        state.with_credential_home(home.path().to_owned()),
        &[],
        RouteBackend::Native,
    )
    .await;
    (app, calls, credential, home)
}

/// An answer as its status and body text.
fn outcome(answer: &Answer) -> (StatusCode, String) {
    (
        answer.status,
        String::from_utf8_lossy(&answer.body).into_owned(),
    )
}

/// The recording worker's answer, so a request that reached Python.
fn forwarded() -> (StatusCode, String) {
    (StatusCode::OK, "recorded".to_owned())
}

/// No family binds the voice grant routes, so the mounted UI must not claim them: Python
/// decides the grant, and the request reaches it unrefused.
#[tokio::test]
async fn grant_bearing_voice_requests_reach_python_past_the_mounted_ui() {
    let site = production_site();
    let (app, calls, credential, _home) = mounted_with_credential(&site, StartForm::Worker).await;
    let mut answers = Vec::new();
    for (method, path) in [
        (Method::GET, VOICE_STATUS),
        (Method::POST, VOICE_TRANSCRIBE),
    ] {
        let answer = send(&app, grant_bearing(method.clone(), path, &credential)).await;
        answers.push((method, path, outcome(&answer)));
    }
    assert_eq!(
        answers,
        vec![
            (Method::GET, VOICE_STATUS, forwarded()),
            (Method::POST, VOICE_TRANSCRIBE, forwarded()),
        ]
    );
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

/// The UI claim reads the decoded path, so an encoded first segment and a trailing slash
/// still name a daemon-owned path, and the grant-bearing request reaches Python.
#[tokio::test]
async fn encoded_and_trailing_slash_voice_paths_pass_the_mounted_ui() {
    let site = production_site();
    let (app, calls, credential, _home) = mounted_with_credential(&site, StartForm::Worker).await;
    let mut answers = Vec::new();
    for path in ["/%61pi/voice/status", "/api/voice/status/"] {
        let answer = send(&app, grant_bearing(Method::GET, path, &credential)).await;
        answers.push((path, outcome(&answer)));
    }
    assert_eq!(
        answers,
        vec![
            ("/%61pi/voice/status", forwarded()),
            ("/api/voice/status/", forwarded()),
        ]
    );
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

/// A path is classified by its first non-empty segment, so a doubled leading slash still
/// names a daemon-owned path, and the grant-bearing request reaches Python.
#[tokio::test]
async fn a_doubled_leading_slash_voice_path_passes_the_mounted_ui() {
    let site = production_site();
    let (app, calls, credential, _home) = mounted_with_credential(&site, StartForm::Worker).await;
    let path = "//api/voice/status";
    let answer = send(&app, grant_bearing(Method::GET, path, &credential)).await;
    assert_eq!((path, outcome(&answer)), (path, forwarded()));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

/// Paths whose first non-empty segment is not daemon-owned stay the UI's: the root and an
/// SPA route serve the SPA, and neither reaches Python.
#[tokio::test]
async fn paths_that_are_not_daemon_owned_stay_with_the_mounted_ui() {
    let site = production_site();
    let (app, calls, credential, _home) = mounted_with_credential(&site, StartForm::Worker).await;
    let mut answers = Vec::new();
    for path in ["/", "/some/spa/route"] {
        let answer = send(&app, grant_bearing(Method::GET, path, &credential)).await;
        answers.push((path, outcome(&answer)));
    }
    let spa = (StatusCode::OK, INDEX.to_owned());
    assert_eq!(answers, vec![("/", spa.clone()), ("/some/spa/route", spa)]);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

/// A voice preflight is not the UI's to answer: the worker form forwards it to Python.
#[tokio::test]
async fn voice_preflights_are_not_owned_by_the_mounted_ui() {
    let site = production_site();
    let (state, calls) = site.state("production", StartForm::Worker).await;
    let app = door(state, &[], RouteBackend::Native).await;
    let mut answers = Vec::new();
    for requested in ["GET", "POST"] {
        let answer = send(&app, preflight(VOICE_STATUS, requested)).await;
        answers.push((requested, outcome(&answer)));
    }
    assert_eq!(answers, vec![("GET", forwarded()), ("POST", forwarded())]);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

/// With no worker, a refused bearer on a daemon-owned path is still refused with the UI
/// mounted, on an unclaimed path and on an unbound grant route alike.
#[tokio::test]
async fn no_worker_refuses_a_bad_bearer_on_daemon_owned_paths_with_the_ui_mounted() {
    let site = production_site();
    let (state, calls) = site.state("production", StartForm::NoWorker).await;
    let app = door(state, &[], RouteBackend::Native).await;
    let mut statuses = Vec::new();
    for path in [NO_ENTRY, VOICE_STATUS] {
        let mut refused = request(Method::GET, path);
        refused.headers_mut().insert(
            "authorization",
            HeaderValue::from_static("Bearer not-a-key"),
        );
        statuses.push((path, send(&app, refused).await.status));
    }
    assert_eq!(
        statuses,
        vec![
            (NO_ENTRY, StatusCode::UNAUTHORIZED),
            (VOICE_STATUS, StatusCode::UNAUTHORIZED),
        ]
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}
