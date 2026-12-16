//! Checkout write contracts at the Projects route-family boundary.

use std::convert::Infallible;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use futures_util::stream;
use gobby_core::admission::{Caller, ObjectScope, Refusal};
use gobby_core::route_family::{ProxiedCheck, RouteFamily};
use serde_json::json;

use super::attachment_upload::{PROJECT, confined_caller, json_response, request};
use super::checkout_reads::{Checkout, serve};

const WRITE: &str = "/api/files/write";

fn write_request(body: Body, caller: Caller) -> Request<Body> {
    let mut request = request(Method::POST, WRITE, body, caller);
    request.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/json"),
    );
    request
}

fn payload(path: &str, content: &str) -> String {
    json!({"project_id": PROJECT, "path": path, "content": content}).to_string()
}

#[tokio::test]
async fn write_matches_python() {
    let Some(checkout) = Checkout::new().await else {
        return;
    };
    let target = checkout.local.join("greeting.txt");
    fs::write(&target, "previous").unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o640)).unwrap();
    let content = "mañana 🦀\n";
    let response = serve(
        &checkout.family,
        write_request(
            Body::from(payload("greeting.txt", content)),
            Caller::BreakGlass,
        ),
    )
    .await;

    assert_eq!(
        json_response(response).await,
        (
            StatusCode::OK,
            json!({"success": true, "size": content.len(), "path": "greeting.txt"})
        )
    );
    assert_eq!(fs::read(&target).unwrap(), content.as_bytes());
    assert_eq!(
        fs::metadata(target).unwrap().permissions().mode() & 0o777,
        0o640
    );
}

#[tokio::test]
async fn compare_verifies_checkout_write_without_replaying() {
    let checkout = Checkout::new().await.expect("isolated test hub required");
    let path = "greeting.txt";
    let target = checkout.local.join(path);
    let content = "mañana 🦀\n";
    let body = payload(path, content);
    fs::write(&target, "previous").unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o640)).unwrap();
    let response = serve(
        &checkout.family,
        write_request(Body::from(body.clone()), Caller::BreakGlass),
    )
    .await;
    let (status, answer) = json_response(response).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        answer,
        json!({"success": true, "size": content.len(), "path": path})
    );
    assert_eq!(fs::read(&target).unwrap(), content.as_bytes());
    let published = fs::metadata(&target).unwrap();

    let (parts, _) = write_request(Body::empty(), Caller::BreakGlass).into_parts();
    let routes: &dyn RouteFamily<()> = &checkout.family;
    let answer = serde_json::to_vec(&answer).unwrap();
    let check = routes
        .check_proxied(&parts, body.as_bytes(), status, &answer)
        .await;
    assert!(
        matches!(check, ProxiedCheck::Verified),
        "POST {WRITE}: {check:?}"
    );
    let observed = fs::metadata(&target).unwrap();
    assert_eq!(observed.ino(), published.ino());
    assert_eq!(observed.mode(), published.mode());
    assert_eq!(fs::read(&target).unwrap(), content.as_bytes());

    let wrong = serde_json::to_vec(
        &json!({"success": true, "size": content.len(), "path": "different.txt"}),
    )
    .unwrap();
    let check = routes
        .check_proxied(&parts, body.as_bytes(), status, &wrong)
        .await;
    assert!(
        matches!(check, ProxiedCheck::Mismatch(_)),
        "wrong reply path: {check:?}"
    );

    let different = "wrong bytes!\n";
    assert_eq!(different.len(), content.len());
    fs::write(&target, different).unwrap();
    let check = routes
        .check_proxied(&parts, body.as_bytes(), status, &answer)
        .await;
    assert!(
        matches!(check, ProxiedCheck::Mismatch(_)),
        "different stored bytes: {check:?}"
    );
    let check = routes
        .check_proxied(
            &parts,
            body.as_bytes(),
            StatusCode::FORBIDDEN,
            br#"{"detail":"Cannot write to .git directory"}"#,
        )
        .await;
    assert!(
        matches!(check, ProxiedCheck::Skipped),
        "refused write: {check:?}"
    );
    assert_eq!(fs::read_to_string(&target).unwrap(), different);
    assert_eq!(fs::metadata(&target).unwrap().ino(), published.ino());
}

#[tokio::test]
async fn refusals_and_failures_preserve_bytes() {
    let Some(checkout) = Checkout::new().await else {
        return;
    };
    let protected = checkout.local.join(".git");
    fs::create_dir(&protected).unwrap();
    let sentinel = protected.join("sentinel");
    fs::write(&sentinel, b"protected bytes").unwrap();
    symlink(&protected, checkout.local.join("control")).unwrap();

    for (path, expected) in [
        (
            "control/sentinel",
            (StatusCode::FORBIDDEN, "Cannot write to .git directory"),
        ),
        (
            "missing/file.txt",
            (StatusCode::NOT_FOUND, "Parent directory does not exist"),
        ),
    ] {
        let response = serve(
            &checkout.family,
            write_request(Body::from(payload(path, "replacement")), Caller::BreakGlass),
        )
        .await;
        assert_eq!(
            json_response(response).await,
            (expected.0, json!({"detail": expected.1}))
        );
        assert_eq!(fs::read(&sentinel).unwrap(), b"protected bytes");
        assert!(!checkout.local.join("missing").exists());
    }
}

#[tokio::test]
async fn confined_non_get_refuses_before_mutation() {
    let Some(checkout) = Checkout::new().await else {
        return;
    };
    let path = checkout.local.join("preserved.txt");
    fs::write(&path, b"original").unwrap();
    let polls = Arc::new(AtomicUsize::new(0));
    let body_polls = Arc::clone(&polls);
    let body = Body::from_stream(stream::once(async move {
        body_polls.fetch_add(1, Ordering::Relaxed);
        Ok::<_, Infallible>(payload("preserved.txt", "replacement"))
    }));
    let request = write_request(body, confined_caller());
    let routes: &dyn RouteFamily<()> = &checkout.family;
    let scope = routes
        .browser_scope()
        .unwrap()
        .object_scope(request.method(), request.uri().path());
    let response = if scope == Some(ObjectScope::Refuse) {
        Refusal::new(StatusCode::FORBIDDEN, Some("browser_route_forbidden")).into_response()
    } else {
        serve(&checkout.family, request).await
    };

    assert_eq!(
        json_response(response).await,
        (
            StatusCode::FORBIDDEN,
            json!({"code": "browser_route_forbidden", "error": "Request rejected"})
        )
    );
    assert_eq!(polls.load(Ordering::Relaxed), 0);
    assert_eq!(fs::read(path).unwrap(), b"original");
}
