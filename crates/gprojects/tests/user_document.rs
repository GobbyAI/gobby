//! Native USER.md parity at the Projects request boundary.

use std::convert::Infallible;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::body::{Body, Bytes, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
#[cfg(unix)]
use futures_util::StreamExt;
use futures_util::stream;
use gobby_core::admission::{Admission, Caller, Confinement, ObjectScope, Refusal};
use gobby_core::family::{
    ConfigEpoch, ContextParts, DegradedServices, Extensions, FamilyContext, FramePublisher,
    PublishRefused, config_channel,
};
#[cfg(unix)]
use gobby_core::route_family::ProxiedCheck;
use gobby_core::route_family::RouteFamily;
use gobby_projects::ProjectsFamily;
#[cfg(unix)]
use gobby_projects::user_document::read_user_profile;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::TcpListener;
#[cfg(unix)]
use tokio::sync::Notify;

const USER_PATH: &str = "/api/files/user-md";
const PROFILE: &str = "USER.md";
#[cfg(unix)]
const DECODED_LIMIT: usize = 1_048_576;
const WIRE_LIMIT: usize = 6_291_470;

fn create_files_root(path: &Path) {
    fs::create_dir(path).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
}

struct NoFrames;

impl FramePublisher for NoFrames {
    fn publish_frames(&self, _: &Value, _: Vec<String>) -> Result<(), PublishRefused> {
        Err(PublishRefused)
    }
}

struct Fixture {
    _directory: TempDir,
    home: PathBuf,
    files: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().canonicalize().unwrap();
        let files = home.join("files");
        create_files_root(&files);
        Self {
            _directory: directory,
            home,
            files,
        }
    }

    async fn local(&self) -> ProjectsFamily {
        self.local_at(&self.files).await
    }

    async fn local_at(&self, files: &Path) -> ProjectsFamily {
        let path = serde_json::to_string(files.to_str().unwrap()).unwrap();
        self.start(&format!("datastore_mode: local\nfiles_home: {path}\n"))
            .await
    }

    async fn start(&self, bootstrap: &str) -> ProjectsFamily {
        fs::write(self.home.join("bootstrap.yaml"), bootstrap).unwrap();
        let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
        let context = FamilyContext::new(ContextParts {
            publisher: Arc::new(NoFrames),
            backend: None,
            lease: None,
            budget: None,
            serve_pool: None,
            config,
            home: self.home.clone(),
            degraded: DegradedServices::default(),
            config_publisher,
            startup: None,
            extensions: Extensions::new(),
        });
        let family = ProjectsFamily::new();
        let route_family: &dyn RouteFamily<()> = &family;
        route_family.start(&context).await.unwrap();
        family
    }
}

fn request(method: Method, body: Body) -> Request<Body> {
    let mut request = Request::builder()
        .method(method)
        .uri(USER_PATH)
        .header(header::CONTENT_TYPE, "application/json")
        .body(body)
        .unwrap();
    request
        .extensions_mut()
        .insert(Admission::Admitted(Caller::BreakGlass));
    request
}

fn confine(request: &mut Request<Body>) {
    request
        .extensions_mut()
        .insert(Admission::Admitted(Caller::BrowserConfined(Confinement {
            user_id: "profile-reader".into(),
            project_id: "3377bd53-f889-40d4-8ca0-fa24f20e8325".into(),
            session_id: None,
            run_id: None,
            expires_at: i64::MAX,
        })));
}

async fn reply(family: &dyn RouteFamily<()>, request: Request<Body>) -> (StatusCode, Value) {
    let claimed = family
        .route_claims()
        .iter()
        .any(|claim| claim.matches(request.method(), request.uri().path(), false));
    let peer = SocketAddr::from(([127, 0, 0, 1], 0));
    let response = family
        .serve_claim(&(), peer, request)
        .await
        .expect_err("Projects must answer the native USER.md claim");
    let (parts, body) = response.into_parts();
    let bytes = to_bytes(body, WIRE_LIMIT).await.unwrap();
    if parts.status.is_success() {
        assert!(
            claimed,
            "successful native USER.md response must own the route"
        );
    }
    (parts.status, serde_json::from_slice(&bytes).unwrap())
}

fn profile_body(content: &str) -> Body {
    Body::from(json!({ "content": content }).to_string())
}

#[tokio::test]
#[cfg(unix)]
async fn get_matches_python() {
    let fixture = Fixture::new();
    let family = fixture.local().await;
    fs::write(fixture.files.join(PROFILE), " \r\nhello\r\n地球\r\n ").unwrap();
    assert_eq!(
        reply(&family, request(Method::GET, Body::empty())).await,
        (StatusCode::OK, json!({ "content": "hello\n地球" }))
    );
    fs::remove_file(fixture.files.join(PROFILE)).unwrap();
    assert_eq!(
        reply(&family, request(Method::GET, Body::empty())).await,
        (StatusCode::OK, json!({ "content": "" }))
    );
    fs::remove_dir(&fixture.files).unwrap();
    assert_eq!(
        reply(&family, request(Method::GET, Body::empty())).await,
        (
            StatusCode::NOT_FOUND,
            json!({ "detail": "files_home is missing" })
        )
    );
}

/// A session start reads the document as `GET` does: stripped, and empty when absent. A daemon
/// that is not the files owner reads nothing.
#[tokio::test]
#[cfg(unix)]
async fn a_session_start_reads_the_profile_as_get_does() {
    let fixture = Fixture::new();
    let path = serde_json::to_string(fixture.files.to_str().unwrap()).unwrap();
    let bootstrap = fixture.home.join("bootstrap.yaml");
    fs::write(
        &bootstrap,
        format!("datastore_mode: local\nfiles_home: {path}\n"),
    )
    .unwrap();
    fs::write(fixture.files.join(PROFILE), " \r\nhello\r\n地球\r\n ").unwrap();
    assert_eq!(
        read_user_profile(&fixture.home).await,
        Ok("hello\n地球".to_owned())
    );
    fs::remove_file(fixture.files.join(PROFILE)).unwrap();
    assert_eq!(read_user_profile(&fixture.home).await, Ok(String::new()));
    let remote = "datastore_mode: remote\nhub_daemon_url: https://hub.example\n";
    fs::write(&bootstrap, remote).unwrap();
    assert_eq!(
        read_user_profile(&fixture.home).await,
        Err("this daemon is not the files owner".to_owned())
    );
}

/// A document that is not UTF-8 answers Python's generic 500. So does a symlink or a hard
/// link, which Python reads and the held root refuses.
#[tokio::test]
#[cfg(unix)]
async fn unreadable_documents_answer_the_generic_error() {
    let fixture = Fixture::new();
    let family = fixture.local().await;
    let profile = fixture.files.join(PROFILE);
    let other = fixture.home.join("linked.md");
    fs::write(&other, "linked profile").unwrap();
    let generic = (
        StatusCode::INTERNAL_SERVER_ERROR,
        json!({
            "status": "error",
            "message": "Internal server error",
            "error_logged": true,
        }),
    );

    fs::write(&profile, b"profile \xff\xfe").unwrap();
    assert_eq!(
        reply(&family, request(Method::GET, Body::empty())).await,
        generic
    );
    fs::remove_file(&profile).unwrap();
    std::os::unix::fs::symlink(&other, &profile).unwrap();
    assert_eq!(
        reply(&family, request(Method::GET, Body::empty())).await,
        generic
    );
    fs::remove_file(&profile).unwrap();
    fs::hard_link(&other, &profile).unwrap();
    assert_eq!(
        reply(&family, request(Method::GET, Body::empty())).await,
        generic
    );
}

/// The held root must be private to its owner. Python serves a root others can read.
#[tokio::test]
#[cfg(unix)]
async fn a_root_open_to_others_is_refused() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = Fixture::new();
    let family = fixture.local().await;
    let profile = fixture.files.join(PROFILE);
    fs::write(&profile, "saved profile").unwrap();
    fs::set_permissions(&fixture.files, fs::Permissions::from_mode(0o755)).unwrap();
    let detail = json!({ "detail": "files_home is missing" });
    assert_eq!(
        reply(&family, request(Method::GET, Body::empty())).await,
        (StatusCode::NOT_FOUND, detail.clone())
    );
    assert_eq!(
        reply(&family, request(Method::PUT, profile_body("replacement"))).await,
        (StatusCode::CONFLICT, detail)
    );
    assert_eq!(fs::read_to_string(&profile).unwrap(), "saved profile");
}

#[tokio::test]
#[cfg(unix)]
async fn compare_verifies_user_document_put_from_disk_without_replaying() {
    use std::os::unix::fs::MetadataExt;

    let fixture = Fixture::new();
    let family = fixture.local().await;
    let family: &dyn RouteFamily<()> = &family;
    let profile = fixture.files.join(PROFILE);
    let payload = br#"{"content":"expected profile"}"#;
    let mut put = request(Method::PUT, Body::empty());
    *put.uri_mut() = "/api/hub/user".parse().unwrap();
    let (parts, _) = put.into_parts();

    fs::write(&profile, "expected profile").unwrap();
    let inode = fs::metadata(&profile).unwrap().ino();
    assert!(matches!(
        family
            .check_proxied(&parts, payload, StatusCode::OK, payload)
            .await,
        ProxiedCheck::Verified
    ));
    assert_eq!(fs::metadata(&profile).unwrap().ino(), inode);

    fs::write(&profile, "different profile").unwrap();
    assert!(matches!(
        family
            .check_proxied(&parts, payload, StatusCode::OK, payload)
            .await,
        ProxiedCheck::Mismatch(_)
    ));
    assert_eq!(fs::read_to_string(&profile).unwrap(), "different profile");
    assert_eq!(fs::metadata(&profile).unwrap().ino(), inode);
}

#[tokio::test]
#[cfg(unix)]
async fn put_matches_python() {
    let fixture = Fixture::new();
    let family = fixture.local().await;
    let profile = fixture.files.join(PROFILE);
    let content = "é".repeat(DECODED_LIMIT / 2);
    let (status, body) = reply(&family, request(Method::PUT, profile_body(&content))).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body == json!({ "content": content }),
        "PUT must echo the exact content"
    );
    assert!(
        fs::read(&profile).unwrap() == content.as_bytes(),
        "PUT must store the exact bytes"
    );

    let over_decoded = profile_body(&format!("{content}é"));
    let cases = [
        (
            request(Method::PUT, over_decoded),
            StatusCode::PAYLOAD_TOO_LARGE,
            "USER.md content exceeds decoded limit",
        ),
        (
            request(Method::PUT, Body::from(vec![b' '; WIRE_LIMIT + 1])),
            StatusCode::PAYLOAD_TOO_LARGE,
            "USER.md body exceeds wire limit",
        ),
        (
            request(Method::PUT, Body::from("{")),
            StatusCode::BAD_REQUEST,
            "USER.md body must be JSON",
        ),
        (
            request(Method::PUT, Body::from(r#"{"content":7}"#)),
            StatusCode::BAD_REQUEST,
            "body must be {content: string}",
        ),
    ];
    for (request, status, detail) in cases {
        assert_eq!(
            reply(&family, request).await,
            (status, json!({ "detail": detail }))
        );
        assert!(
            fs::read(&profile).unwrap() == content.as_bytes(),
            "refused PUT changed the profile"
        );
    }

    let mut invalid_length = request(Method::PUT, profile_body("replacement"));
    invalid_length
        .headers_mut()
        .insert(header::CONTENT_LENGTH, "invalid".parse().unwrap());
    assert_eq!(
        reply(&family, invalid_length).await,
        (
            StatusCode::BAD_REQUEST,
            json!({ "detail": "invalid Content-Length" })
        )
    );
    assert!(
        fs::read(&profile).unwrap() == content.as_bytes(),
        "refused PUT changed the profile"
    );
}

/// Python decodes an unpaired surrogate escape and then fails with its generic 500.
#[tokio::test]
#[cfg(unix)]
async fn an_unpaired_surrogate_is_not_json() {
    refuses_as_not_json(&[r#"{"content":"\ud800"}"#, r#"{"content":"\udc00"}"#]).await;
}

/// Python accepts these constants in a key it ignores.
#[tokio::test]
#[cfg(unix)]
async fn non_finite_numbers_are_not_json() {
    refuses_as_not_json(&[
        r#"{"content":"replacement","ignored":NaN}"#,
        r#"{"content":"replacement","ignored":Infinity}"#,
        r#"{"content":"replacement","ignored":-Infinity}"#,
    ])
    .await;
}

#[cfg(unix)]
async fn refuses_as_not_json(bodies: &[&'static str]) {
    let fixture = Fixture::new();
    let family = fixture.local().await;
    let profile = fixture.files.join(PROFILE);
    fs::write(&profile, "saved profile").unwrap();
    for body in bodies {
        assert_eq!(
            reply(&family, request(Method::PUT, Body::from(*body))).await,
            (
                StatusCode::BAD_REQUEST,
                json!({ "detail": "USER.md body must be JSON" })
            ),
            "{body}"
        );
        assert_eq!(fs::read_to_string(&profile).unwrap(), "saved profile");
    }
}

#[tokio::test]
async fn user_remote_refuses_before_body() {
    let fixture = Fixture::new();
    let downstream = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = downstream.local_addr().unwrap();
    let family = fixture
        .start(&format!(
            "datastore_mode: remote\nhub_daemon_url: http://{address}\n"
        ))
        .await;
    let polls = Arc::new(AtomicUsize::new(0));
    for (method, hop) in [
        (Method::GET, false),
        (Method::PUT, false),
        (Method::PUT, true),
    ] {
        let body_polls = Arc::clone(&polls);
        let body = Body::from_stream(stream::once(async move {
            body_polls.fetch_add(1, Ordering::Relaxed);
            Ok::<_, Infallible>(Bytes::from_static(b"malformed"))
        }));
        let mut request = request(method, body);
        if hop {
            request
                .headers_mut()
                .insert("x-gobby-files-proxy-hop", "1".parse().unwrap());
        }
        let response = tokio::select! {
            biased;
            _ = downstream.accept() => panic!("USER.md tried to reach the remote files owner"),
            response = reply(&family, request) => response,
        };
        assert_eq!(polls.load(Ordering::Relaxed), 0);
        assert_eq!(
            response,
            (
                StatusCode::CONFLICT,
                json!({
                    "detail": {
                        "error": "remote_target",
                        "message": "this daemon is not the files owner",
                    },
                })
            )
        );
    }
    assert!(!fixture.files.join(PROFILE).exists());
}

#[tokio::test]
#[cfg(unix)]
async fn storage_refusals_preserve_bytes() {
    let fixture = Fixture::new();
    let family = fixture.local().await;
    let profile = fixture.files.join(PROFILE);
    fs::write(&profile, "saved profile").unwrap();

    let waiting = Arc::new(Notify::new());
    let body_waiting = Arc::clone(&waiting);
    let body = Body::from_stream(
        stream::iter([Ok::<_, Infallible>(Bytes::from_static(b"{\"content\":"))]).chain(
            stream::once(async move {
                body_waiting.notify_one();
                std::future::pending::<Result<Bytes, Infallible>>().await
            }),
        ),
    );
    tokio::select! {
        biased;
        _ = waiting.notified() => {},
        response = reply(&family, request(Method::PUT, body)) => {
            panic!("partial upload finished before the body was cancelled: {response:?}");
        },
    }
    assert_eq!(fs::read_to_string(&profile).unwrap(), "saved profile");

    fs::remove_file(&profile).unwrap();
    fs::create_dir(&profile).unwrap();
    let sentinel = profile.join("sentinel");
    fs::write(&sentinel, "keep me").unwrap();
    assert_eq!(
        reply(&family, request(Method::PUT, profile_body("replacement")))
            .await
            .0,
        StatusCode::CONFLICT
    );
    assert_eq!(fs::read_to_string(&sentinel).unwrap(), "keep me");

    #[cfg(unix)]
    {
        let other = fixture.home.join("other-files");
        create_files_root(&other);
        let protected = other.join(PROFILE);
        fs::write(&protected, "outside the configured root").unwrap();
        let alias = fixture.home.join("files-alias");
        std::os::unix::fs::symlink(&other, &alias).unwrap();
        let alias_family = fixture.local_at(&alias).await;
        assert_eq!(
            reply(
                &alias_family,
                request(Method::PUT, profile_body("replacement"))
            )
            .await
            .0,
            StatusCode::CONFLICT
        );
        assert_eq!(
            fs::read_to_string(protected).unwrap(),
            "outside the configured root"
        );
    }
}

#[tokio::test]
#[cfg(windows)]
async fn storage_refusals_preserve_bytes() {
    let fixture = Fixture::new();
    let family = fixture.local().await;
    let profile = fixture.files.join(PROFILE);
    fs::write(&profile, "saved profile").unwrap();
    assert_eq!(
        reply(&family, request(Method::GET, Body::empty())).await.0,
        StatusCode::NOT_IMPLEMENTED
    );
    assert_eq!(
        reply(&family, request(Method::PUT, profile_body("replacement")))
            .await
            .0,
        StatusCode::NOT_IMPLEMENTED
    );
    assert_eq!(fs::read_to_string(profile).unwrap(), "saved profile");
}

#[tokio::test]
#[cfg(unix)]
async fn confined_user_document_get_is_served() {
    let fixture = Fixture::new();
    let family = fixture.local().await;
    let routes: &dyn RouteFamily<()> = &family;
    let profile = "visible to the confined browser";
    fs::write(fixture.files.join(PROFILE), profile).unwrap();
    for path in [USER_PATH, "/api/hub/user"] {
        assert_eq!(
            routes
                .browser_scope()
                .unwrap()
                .object_scope(&Method::GET, path),
            Some(ObjectScope::ProjectSelector),
            "confined GET {path} must retain the project selector"
        );
        let mut get = request(Method::GET, Body::empty());
        *get.uri_mut() = path.parse().unwrap();
        confine(&mut get);
        assert_eq!(
            reply(routes, get).await,
            (StatusCode::OK, json!({ "content": profile })),
            "confined GET {path} must serve the same document"
        );
    }
}

#[tokio::test]
async fn confined_non_get_refuses_before_mutation() {
    let fixture = Fixture::new();
    let family = fixture.local().await;
    let routes: &dyn RouteFamily<()> = &family;
    let profile = fixture.files.join(PROFILE);
    fs::write(&profile, "saved profile").unwrap();
    let polls = Arc::new(AtomicUsize::new(0));
    let body_polls = Arc::clone(&polls);
    let mut request = request(
        Method::PUT,
        Body::from_stream(stream::once(async move {
            body_polls.fetch_add(1, Ordering::Relaxed);
            Ok::<_, Infallible>(Bytes::from_static(br#"{"content":"replacement"}"#))
        })),
    );
    confine(&mut request);
    // Apply the same family scope decision the front door uses before dispatch.
    let scope = routes
        .browser_scope()
        .unwrap()
        .object_scope(request.method(), request.uri().path());
    let response = if scope == Some(ObjectScope::Refuse) {
        let response =
            Refusal::new(StatusCode::FORBIDDEN, Some("browser_route_forbidden")).into_response();
        let bytes = to_bytes(response.into_body(), WIRE_LIMIT).await.unwrap();
        (
            StatusCode::FORBIDDEN,
            serde_json::from_slice(&bytes).unwrap(),
        )
    } else {
        reply(routes, request).await
    };
    assert_eq!(
        response,
        (
            StatusCode::FORBIDDEN,
            json!({
                "code": "browser_route_forbidden", "error": "Request rejected",
            })
        )
    );
    assert_eq!(polls.load(Ordering::Relaxed), 0);
    assert_eq!(fs::read_to_string(profile).unwrap(), "saved profile");
}
