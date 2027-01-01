//! Who answers the communications routes: Python until the native owner's routes are bound
//! and the family's backend is Native, and the native owner alone from then on.

use std::sync::atomic::{AtomicUsize, Ordering};

use axum::routing::{get, post, put};
use gobby_comms::family::{CommsFamily, CommsRoutes};

use super::*;

const WEBHOOK: &str = "/api/comms/webhooks/team-chat";
const ATTACHMENT: &str = "/api/comms/attachment";
/// Not UTF-8, so a body that passes through text would arrive changed.
const PAYLOAD: &[u8] = b"{\"event\": \"\xff\x00 signed\"}\r\n";

/// A family whose bound routes echo each request, and the count of their runs.
fn bound() -> (&'static CommsFamily, &'static AtomicUsize) {
    let runs: &'static AtomicUsize = Box::leak(Box::new(AtomicUsize::new(0)));
    let echo = move |request: Request<Body>| async move {
        runs.fetch_add(1, Ordering::SeqCst);
        let (parts, body) = request.into_parts();
        let body = body.collect().await.expect("request body").to_bytes();
        let mut answer = format!("native {} {} ", parts.method, parts.uri).into_bytes();
        answer.extend_from_slice(&body);
        answer
    };
    let routes = Router::new()
        .route("/api/comms/channels", get(echo).post(echo))
        .route("/api/comms/channels/{id}", put(echo).delete(echo))
        .route("/api/comms/channels/{id}/status", get(echo))
        .route("/api/comms/send", post(echo))
        .route(ATTACHMENT, post(echo))
        .route("/api/comms/webhooks/{name}", get(echo).post(echo));
    let family = Box::leak(Box::new(CommsFamily::with_routes(CommsRoutes(routes))));
    (family, runs)
}

fn unbound() -> &'static CommsFamily {
    Box::leak(Box::new(CommsFamily::default()))
}

/// A door whose communications family has `backend`, or its compiled default.
fn comms_door(
    upstream: SocketAddr,
    family: &'static CommsFamily,
    backend: Option<RouteBackend>,
) -> FrontDoor {
    let state = FrontDoorState::new(upstream, BackendState::Down, auth(Some(Arc::new(FixedKey))));
    let routes = backend
        .map(|backend| BTreeMap::from([("communications".to_owned(), backend)]))
        .unwrap_or_default();
    door(state, &[family], &routes)
}

fn key() -> String {
    format!("Bearer {}", gobby_core::api_key_format::encode(&[0x2c; 32]))
}

fn request(
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &'static [u8],
) -> Request<Body> {
    let mut request = Request::builder().method(method).uri(path);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    request.body(Body::from(body)).expect("a request")
}

/// The live path before the switch: attachments and webhooks reach Python as they arrived.
#[tokio::test]
async fn without_native_routes_attachments_and_webhooks_reach_python_unchanged() {
    let (upstream, mut seen) = capturing_backend().await;
    let key = key();
    for backend in [None, Some(RouteBackend::Native)] {
        let door = comms_door(upstream, unbound(), backend);
        let target = format!("{WEBHOOK}?tenant=a%20b&x=1");
        for (case, headers) in [
            ("no credential", vec![("x-signature", "v0=abc")]),
            (
                "the platform's own bearer",
                vec![("authorization", "Bearer platform.issued.token")],
            ),
        ] {
            let label = format!("webhook, {case}, {backend:?}");
            let response = send(
                &door,
                request("POST", &target, &headers, PAYLOAD),
                loopback_peer(),
            );
            assert_eq!(body_text(response.await).await, "backend", "{label}");
            let got = only_forwarded(&mut seen, &label);
            assert_eq!(
                (got.method, got.uri),
                (Method::POST, target.clone()),
                "{label}"
            );
            assert_eq!(got.body, PAYLOAD, "{label}");
            for (name, value) in headers {
                assert_eq!(header_text(&got.headers, name), Some(value), "{label}");
            }
        }

        let label = format!("attachment, {backend:?}");
        let headers = [("authorization", key.as_str())];
        let response = send(
            &door,
            request("POST", ATTACHMENT, &headers, PAYLOAD),
            loopback_peer(),
        );
        assert_eq!(body_text(response.await).await, "backend", "{label}");
        let got = only_forwarded(&mut seen, &label);
        assert_eq!(
            (got.method, got.uri.as_str()),
            (Method::POST, ATTACHMENT),
            "{label}"
        );
        assert_eq!(got.body, PAYLOAD, "{label}");
    }
}

/// The one difference a Native family makes before its routes are bound: a webhook path whose
/// escape decodes to `/` is refused, as it is for the family's other prefixes.
#[tokio::test]
async fn a_native_family_refuses_an_ambiguous_webhook_path() {
    let (upstream, mut seen) = capturing_backend().await;
    let path = "/api/comms/webhooks/team%2Fchat";
    let response = send(
        &comms_door(upstream, unbound(), None),
        request("POST", path, &[], PAYLOAD),
        loopback_peer(),
    )
    .await;
    assert_eq!(body_text(response).await, "backend");
    assert_eq!(only_forwarded(&mut seen, "compiled default").uri, path);

    for family in [unbound(), bound().0] {
        let door = comms_door(upstream, family, Some(RouteBackend::Native));
        let response = send(&door, request("POST", path, &[], PAYLOAD), loopback_peer()).await;
        assert!(response.status().is_client_error(), "{}", response.status());
        assert!(seen.try_recv().is_err(), "nothing reached Python");
    }
}

/// With the routes bound and the backend Native, no communications request reaches Python, also
/// not one that names no route.
#[tokio::test]
async fn bound_native_routes_answer_every_communications_request() {
    let (upstream, mut seen) = capturing_backend().await;
    let (family, runs) = bound();
    let door = comms_door(upstream, family, Some(RouteBackend::Native));
    let key = key();
    let keyed = [("authorization", key.as_str())];

    for (method, path) in [
        ("GET", "/api/comms/channels"),
        ("POST", "/api/comms/channels"),
        ("PUT", "/api/comms/channels/one"),
        ("DELETE", "/api/comms/channels/one"),
        ("GET", "/api/comms/channels/one/status"),
        ("POST", "/api/comms/send"),
        ("POST", ATTACHMENT),
    ] {
        let label = format!("{method} {path}");
        let before = runs.load(Ordering::SeqCst);
        let response = send(
            &door,
            request(method, path, &keyed, b"body"),
            loopback_peer(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK, "{label}");
        assert_eq!(
            body_text(response).await,
            format!("native {label} body"),
            "{label}"
        );
        assert_eq!(runs.load(Ordering::SeqCst), before + 1, "{label}");

        let response = send(&door, request(method, path, &[], b"body"), loopback_peer()).await;
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "{label}: no credential"
        );
        assert_eq!(
            runs.load(Ordering::SeqCst),
            before + 1,
            "{label}: no credential"
        );
    }

    for (method, path, status) in [
        (
            "PATCH",
            "/api/comms/channels",
            StatusCode::METHOD_NOT_ALLOWED,
        ),
        ("GET", "/api/comms/send", StatusCode::METHOD_NOT_ALLOWED),
        (
            "GET",
            "/api/comms/channels/one/two/three",
            StatusCode::NOT_FOUND,
        ),
        ("POST", "/api/comms/webhooks", StatusCode::NOT_FOUND),
        ("POST", "/api/comms/webhooks/one/two", StatusCode::NOT_FOUND),
    ] {
        let response = send(&door, request(method, path, &keyed, b""), loopback_peer()).await;
        assert_eq!(response.status(), status, "{method} {path}");
    }

    // The family's own message list keeps answering beside the bound routes.
    let (hub_status, _) = gobby_core::domain_error::http::python::hub_unavailable();
    let response = send(
        &door,
        request("GET", "/api/comms/messages", &keyed, b""),
        loopback_peer(),
    )
    .await;
    assert_eq!(response.status(), hub_status);
    assert!(seen.try_recv().is_err(), "nothing reached Python");
}

/// A webhook is public: the front door hands the ingress the exact body and headers, and reads
/// no Gobby credential out of them.
#[tokio::test]
async fn a_bound_webhook_is_answered_whatever_credential_it_carries() {
    let (upstream, mut seen) = capturing_backend().await;
    let (family, runs) = bound();
    let door = comms_door(upstream, family, Some(RouteBackend::Native));
    let key = key();
    let mut expected = format!("native POST {WEBHOOK} ").into_bytes();
    expected.extend_from_slice(PAYLOAD);

    for (case, headers) in [
        ("none", vec![]),
        (
            "a platform bearer",
            vec![("authorization", "Bearer platform.issued.token")],
        ),
        ("a Gobby key", vec![("authorization", key.as_str())]),
        (
            "an agent bearer",
            vec![("authorization", "Bearer gobby-agent-v1.e30.c2ln")],
        ),
        (
            "an ordinary cookie",
            vec![("cookie", "gobby_session=unknown")],
        ),
        ("a session selector", vec![("x-gobby-session-id", "one")]),
    ] {
        let before = runs.load(Ordering::SeqCst);
        let response = send(
            &door,
            request("POST", WEBHOOK, &headers, PAYLOAD),
            loopback_peer(),
        );
        let response = response.await;
        assert_eq!(response.status(), StatusCode::OK, "{case}");
        let body = response
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes();
        assert_eq!(body, expected, "{case}");
        assert_eq!(runs.load(Ordering::SeqCst), before + 1, "{case}");
    }

    // HEAD is answered as GET without its body, where Python's router has no HEAD and says 405.
    let response = send(&door, request("HEAD", WEBHOOK, &[], b""), loopback_peer()).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body_text(response).await, "");
    assert!(seen.try_recv().is_err(), "nothing reached Python");
}

/// The family answers the CORS preflight of its bound routes, and leaves it to Python before.
#[tokio::test]
async fn bound_routes_own_their_preflight() {
    let (upstream, mut seen) = capturing_backend().await;
    let preflight = |path: &str, method: &str| {
        let headers = [
            ("origin", "http://localhost:60889"),
            ("access-control-request-method", method),
        ];
        request("OPTIONS", path, &headers, b"")
    };
    for (method, path) in [
        ("POST", "/api/comms/channels"),
        ("DELETE", "/api/comms/channels/one"),
        ("POST", "/api/comms/send"),
        ("POST", ATTACHMENT),
        ("POST", WEBHOOK),
    ] {
        let label = format!("{method} {path}");
        let door = comms_door(upstream, unbound(), Some(RouteBackend::Native));
        send(&door, preflight(path, method), loopback_peer()).await;
        assert_eq!(
            only_forwarded(&mut seen, &label).method,
            Method::OPTIONS,
            "{label}"
        );

        let door = comms_door(upstream, bound().0, Some(RouteBackend::Native));
        let answer = send(&door, preflight(path, method), loopback_peer()).await;
        assert!(seen.try_recv().is_err(), "{label}: answered here");
        assert_eq!(answer.status(), StatusCode::OK, "{label}");
        for (name, value) in [
            ("access-control-allow-origin", "http://localhost:60889"),
            ("access-control-allow-credentials", "true"),
            (
                "access-control-allow-methods",
                "DELETE, GET, HEAD, OPTIONS, PATCH, POST, PUT, QUERY",
            ),
        ] {
            assert_eq!(
                header_text(answer.headers(), name),
                Some(value),
                "{label}: {name}"
            );
        }
    }
}

/// Bound routes serve nothing until the backend is Native: Python takes each request once.
#[tokio::test]
async fn bound_routes_stay_silent_under_proxy_and_compare() {
    let (upstream, mut seen) = capturing_backend().await;
    let (family, runs) = bound();
    let key = key();
    let keyed = [("authorization", key.as_str())];
    for backend in [None, Some(RouteBackend::Proxy), Some(RouteBackend::Compare)] {
        let door = comms_door(upstream, family, backend);
        for path in ["/api/comms/send", ATTACHMENT, WEBHOOK] {
            let label = format!("{path}, {backend:?}");
            let response = send(
                &door,
                request("POST", path, &keyed, PAYLOAD),
                loopback_peer(),
            );
            assert_eq!(body_text(response.await).await, "backend", "{label}");
            assert_eq!(only_forwarded(&mut seen, &label).body, PAYLOAD, "{label}");
        }
    }
    assert_eq!(runs.load(Ordering::SeqCst), 0);
}
