//! The front door's credential check on Python's public paths. Python's auth middleware
//! lets its public paths through before it examines any credential, so a provider's own
//! bearer reaches the route. The public lists are read from the Python source here.

use super::*;

use axum::http::HeaderValue;

const PYTHON_AUTH: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../src/gobby/servers/middleware/auth.py"
);

/// A JWT-shaped bearer that is neither an agent token nor a gobby API key.
const FOREIGN_BEARER: &str = "Bearer eyJhbGciOiJSUzI1NiIsInR5cCI6IkpXVCJ9.\
     eyJpc3MiOiJodHRwczovL3N5bnRoZXRpYy5pbnZhbGlkIn0.c3ludGhldGljLXNpZ25hdHVyZQ";

const IDENTITY_AND_PROOF: [&str; 4] = [
    "x-gobby-user-id",
    "x-gobby-machine-id",
    "x-gobby-key-id",
    "x-gobby-front-door",
];

/// The string literals of the Python assignment `name = <opener> ... \n)`.
fn python_literals(source: &str, assignment: &str) -> Vec<String> {
    let start = source
        .find(assignment)
        .unwrap_or_else(|| panic!("{assignment} in auth.py"));
    let body = &source[start + assignment.len()..];
    let end = body.find("\n)").expect("closing parenthesis");
    let literals: Vec<String> = body[..end]
        .split('"')
        .skip(1)
        .step_by(2)
        .map(str::to_owned)
        .collect();
    assert!(!literals.is_empty(), "{assignment} has literals");
    for literal in &literals {
        assert!(literal.starts_with('/'), "{assignment}: {literal}");
    }
    literals
}

/// Python's public prefixes and public exact paths, in source order.
fn python_public_lists() -> (Vec<String>, Vec<String>) {
    let source = std::fs::read_to_string(PYTHON_AUTH).expect("auth.py");
    (
        python_literals(&source, "_PUBLIC_PREFIXES = ("),
        python_literals(&source, "_PUBLIC_PATHS = frozenset("),
    )
}

/// Every request path Python treats as public: each exact path, each prefix, and a
/// path below each prefix.
fn python_public_requests() -> Vec<String> {
    let (prefixes, paths) = python_public_lists();
    let mut requests = paths;
    for prefix in prefixes {
        requests.push(format!("{prefix}/synthetic-channel"));
        requests.push(prefix);
    }
    requests
}

/// A door whose native public rows forward to the backend, so each public request
/// reaches it.
fn proxied_public_door(target: SocketAddr, resolver: Arc<dyn KeyResolver>) -> FrontDoor {
    let state = FrontDoorState::new(
        target,
        BackendState::Down,
        Arc::new(
            AuthState::new("boot-secret".into(), Some(resolver), Default::default())
                .expect("auth state"),
        ),
    );
    let routes = BTreeMap::from([
        ("health".to_owned(), RouteBackend::Proxy),
        ("startup_progress".to_owned(), RouteBackend::Proxy),
    ]);
    let table = RouteTable::new(FAMILIES, &routes, &state);
    FrontDoor::new(state, table)
}

fn counting_resolver(identity: Option<KeyIdentity>) -> Arc<FixedResolver> {
    Arc::new(FixedResolver {
        calls: Mutex::new(Vec::new()),
        identity,
    })
}

fn operator_identity() -> Option<KeyIdentity> {
    Some(KeyIdentity {
        user_id: "operator-user".into(),
        machine_id: "node-machine".into(),
        key_id: "operator-key".into(),
    })
}

fn request(
    method: &str,
    path: &str,
    headers: &[(&str, HeaderValue)],
    forged_identity: bool,
) -> Request<Body> {
    let mut builder = Request::builder().method(method).uri(path);
    for (name, value) in headers {
        builder = builder.header(*name, value.clone());
    }
    if forged_identity {
        for name in IDENTITY_AND_PROOF {
            builder = builder.header(name, "forged");
        }
    }
    builder.body(Body::empty()).expect("request")
}

fn value(text: &str) -> HeaderValue {
    HeaderValue::from_str(text).expect("header value")
}

/// Sends the request and returns the headers the backend saw, or the front door's own
/// status and body when it answered instead.
async fn forward(
    door: &FrontDoor,
    seen: &mut mpsc::UnboundedReceiver<(String, hyper::HeaderMap)>,
    request: Request<Body>,
) -> Result<hyper::HeaderMap, String> {
    let path = request.uri().path().to_owned();
    let response = door
        .handle(request, "127.0.0.1:1234".parse().expect("peer"), false)
        .await;
    let status = response.status();
    if status != StatusCode::OK {
        let body = response
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes();
        return Err(format!("{status} {}", String::from_utf8_lossy(&body)));
    }
    let (seen_path, headers) = tokio::time::timeout(TIMEOUT, seen.recv())
        .await
        .expect("backend request")
        .expect("headers");
    assert_eq!(seen_path, path);
    Ok(headers)
}

fn assert_anonymous(headers: &hyper::HeaderMap, case: &str) {
    for name in IDENTITY_AND_PROOF {
        assert!(!headers.contains_key(name), "{case}: {name} forwarded");
    }
}

/// The headers a case sends and expects the backend to see unchanged.
type Passed = Vec<(&'static str, HeaderValue)>;

/// One case: its name, its request, and the headers that must pass unchanged.
type Case = (String, Request<Body>, Passed);

/// Runs each case and fails once with every case that was refused, so the whole list
/// shows in one run.
async fn assert_all_forward_anonymous(
    door: &FrontDoor,
    seen: &mut mpsc::UnboundedReceiver<(String, hyper::HeaderMap)>,
    cases: Vec<Case>,
) {
    let mut refused = Vec::new();
    for (case, request, expected) in cases {
        match forward(door, seen, request).await {
            Ok(headers) => {
                assert_anonymous(&headers, &case);
                for (name, value) in expected {
                    assert_eq!(headers.get(name), Some(&value), "{case}: {name}");
                }
            }
            Err(answer) => refused.push(format!("{case} -> {answer}")),
        }
    }
    assert!(
        refused.is_empty(),
        "refused on public paths:\n{}",
        refused.join("\n")
    );
}

#[test]
fn rust_public_lists_equal_python_lists() {
    use gobby_daemon::front_door::auth::{PUBLIC_PATHS, PUBLIC_PREFIXES, is_public_path};
    use std::collections::BTreeSet;

    let (prefixes, paths) = python_public_lists();
    let set = |items: &[&str]| items.iter().map(|item| item.to_string()).collect();
    let rust_prefixes: BTreeSet<String> = set(&PUBLIC_PREFIXES);
    let rust_paths: BTreeSet<String> = set(&PUBLIC_PATHS);
    assert_eq!(rust_prefixes, prefixes.into_iter().collect());
    assert_eq!(rust_paths, paths.into_iter().collect());
    assert_eq!(rust_prefixes.len(), PUBLIC_PREFIXES.len());
    assert_eq!(rust_paths.len(), PUBLIC_PATHS.len());
    for public in ["/api/auth", "/api/auth/", "/api/auth/x", "/assets/a/b", "/"] {
        assert!(is_public_path(public), "{public}");
    }
    for private in [
        "/api/authx",
        "/assetsx",
        "/favicon.ico/x",
        "/api/healthz",
        "//",
        "",
    ] {
        assert!(!is_public_path(private), "{private}");
    }
}

#[test]
fn python_prefix_match_is_a_segment_boundary_and_paths_are_exact() {
    let source = std::fs::read_to_string(PYTHON_AUTH).expect("auth.py");
    assert!(source.contains(
        "def _matches_path_prefix(path: str, prefix: str) -> bool:\n    \
         return path == prefix or path.startswith(f\"{prefix}/\")"
    ));
    assert!(source.contains("path in _PUBLIC_PATHS\n"));
    assert!(
        source.contains("any(_matches_path_prefix(path, prefix) for prefix in _PUBLIC_PREFIXES)")
    );
}

#[tokio::test]
async fn foreign_bearer_on_every_python_public_path_forwards_anonymous() {
    let (backend, mut seen) = header_backend().await;
    let resolver = counting_resolver(operator_identity());
    let door = proxied_public_door(backend, resolver.clone());
    let mut cases = Vec::new();
    for path in python_public_requests() {
        for method in ["GET", "POST"] {
            if method == "POST" && path == "/api/runtime/handshake/challenge" {
                continue; // answered natively; covered below
            }
            let headers = vec![("authorization", value(FOREIGN_BEARER))];
            cases.push((
                format!("{method} {path}"),
                request(method, &path, &headers, true),
                headers,
            ));
        }
    }
    assert_all_forward_anonymous(&door, &mut seen, cases).await;
    assert!(resolver.calls.lock().expect("calls").is_empty());

    let challenge = request(
        "POST",
        "/api/runtime/handshake/challenge",
        &[("authorization", value(FOREIGN_BEARER))],
        false,
    );
    let response = door
        .handle(challenge, "127.0.0.1:1234".parse().expect("peer"), false)
        .await;
    // The route itself refuses any credential before proof, as Python's route does.
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        response_json(response).await["code"],
        "credential_before_proof"
    );
    assert!(seen.try_recv().is_err(), "native challenge reached Python");
}

/// Off the public paths the front door judges a credential as on any route: a bearer it cannot
/// parse goes on to Python with no identity (0.9.0 c2a1d5fd36), and a value with no scheme
/// separator is refused `missing_auth`, where a public path forwards it.
#[tokio::test]
async fn off_the_public_paths_an_unparsed_bearer_goes_to_python_and_a_schemeless_value_is_refused()
{
    let (backend, mut seen) = header_backend().await;
    let resolver = counting_resolver(operator_identity());
    let door = proxied_public_door(backend, resolver.clone());
    let (prefixes, paths) = python_public_lists();
    let mut off_public = vec![
        "/api/non-public-probe".to_owned(),
        "/api/comms".to_owned(),
        "/mcp".to_owned(),
    ];
    for prefix in &prefixes {
        off_public.push(format!("{prefix}x"));
        off_public.push(format!("{prefix}-synthetic/x"));
    }
    for path in paths.iter().filter(|path| path.as_str() != "/") {
        off_public.push(format!("{path}/x"));
        off_public.push(format!("{path}x"));
    }
    for path in &off_public {
        for authorization in [FOREIGN_BEARER, "Bearer gobby_invalid"] {
            let request = request(
                "POST",
                path,
                &[("authorization", value(authorization))],
                true,
            );
            let case = format!("{path} {authorization}");
            let headers = forward(&door, &mut seen, request)
                .await
                .unwrap_or_else(|answer| panic!("{case}: {answer}"));
            assert_anonymous(&headers, &case);
            assert_eq!(headers.get("authorization"), Some(&value(authorization)));
        }
        let request = request(
            "POST",
            path,
            &[("authorization", value("no-scheme-token"))],
            true,
        );
        let answer = forward(&door, &mut seen, request).await;
        let answer = answer.expect_err(&format!("{path} no-scheme-token forwarded"));
        assert!(
            answer.starts_with("401 ") && answer.contains("\"missing_auth\""),
            "{path} no-scheme-token: {answer}"
        );
    }
    // Python's middleware sees no WebSocket scope, so an upgrade is never public.
    let upgrade = request(
        "GET",
        "/",
        &[
            ("authorization", value("no-scheme-token")),
            ("connection", value("upgrade")),
            ("upgrade", value("websocket")),
            ("sec-websocket-version", value("13")),
            ("sec-websocket-key", value("dGhlIHNhbXBsZSBub25jZQ==")),
        ],
        true,
    );
    let response = door
        .handle(upgrade, "127.0.0.1:1234".parse().expect("peer"), false)
        .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(response_json(response).await["code"], "missing_auth");
    assert!(seen.try_recv().is_err(), "refused upgrade reached Python");
    assert!(resolver.calls.lock().expect("calls").is_empty());
}

#[tokio::test]
async fn unresolved_credentials_on_public_paths_forward_anonymous() {
    let non_utf8 = HeaderValue::from_bytes(b"Bearer \xffsynthetic").expect("opaque value");
    let authorizations = [
        ("unknown key", value(&format!("Bearer {TEST_API_KEY}"))),
        ("gobby-shaped malformed key", value("Bearer gobby_invalid")),
        ("no scheme separator", value("no-scheme-token")),
        ("non-UTF-8 value", non_utf8),
    ];
    let (backend, mut seen) = header_backend().await;
    let door = proxied_public_door(backend, counting_resolver(None));
    let mut cases = Vec::new();
    for path in [
        "/api/health",
        "/api/auth/status",
        "/api/comms/webhooks/synthetic-channel",
    ] {
        for (name, authorization) in &authorizations {
            let headers = vec![("authorization", authorization.clone())];
            cases.push((
                format!("{name} on {path}"),
                request("POST", path, &headers, true),
                headers,
            ));
        }
    }
    assert_all_forward_anonymous(&door, &mut seen, cases).await;
}

#[tokio::test]
async fn resolver_failure_on_a_public_path_forwards_anonymous() {
    let (backend, mut seen) = header_backend().await;
    let door = proxied_public_door(backend, Arc::new(FailedResolver));
    let headers = vec![("authorization", value(&format!("Bearer {TEST_API_KEY}")))];
    let cases = vec![(
        "resolver failure on /api/health".to_owned(),
        request("GET", "/api/health", &headers, true),
        headers,
    )];
    assert_all_forward_anonymous(&door, &mut seen, cases).await;
}

/// A cookie that is not browser-prefixed: a browser-prefixed one makes the request a class B
/// candidate, whose bearer the front door does not resolve.
#[tokio::test]
async fn valid_key_on_public_paths_still_writes_identity() {
    let (backend, mut seen) = header_backend().await;
    let door = proxied_public_door(backend, counting_resolver(operator_identity()));
    for path in ["/api/auth/status", "/api/auth/sign-in-link", "/api/health"] {
        let request = request(
            "POST",
            path,
            &[
                ("authorization", value(&format!("Bearer {TEST_API_KEY}"))),
                ("cookie", value("gobby_session=synthetic-session")),
            ],
            true,
        );
        let headers = forward(&door, &mut seen, request)
            .await
            .unwrap_or_else(|answer| panic!("{path}: {answer}"));
        assert_eq!(headers["x-gobby-user-id"], "operator-user", "{path}");
        assert_eq!(headers["x-gobby-machine-id"], "node-machine", "{path}");
        assert_eq!(headers["x-gobby-key-id"], "operator-key", "{path}");
        assert_eq!(headers["x-gobby-front-door"], "boot-secret", "{path}");
        assert_eq!(
            headers["cookie"], "gobby_session=synthetic-session",
            "{path}"
        );
    }
}

#[tokio::test]
async fn cookies_on_public_paths_forward_unchanged_for_python_to_judge() {
    let cookies = [
        "gobby_session=browser-testing.synthetic-session",
        "gobby_session=synthetic-foreign-session",
        "synthetic_cookie=1",
    ];
    let (backend, mut seen) = header_backend().await;
    let door = proxied_public_door(backend, counting_resolver(operator_identity()));
    let mut cases = Vec::new();
    for path in [
        "/",
        "/api/health",
        "/api/auth/status",
        "/api/comms/webhooks/synthetic-channel",
    ] {
        for cookie in cookies {
            let bare = vec![("cookie", value(cookie))];
            cases.push((
                format!("{cookie} on {path}"),
                request("POST", path, &bare, true),
                bare,
            ));
            let with_bearer = vec![
                ("cookie", value(cookie)),
                ("authorization", value(FOREIGN_BEARER)),
            ];
            cases.push((
                format!("{cookie} with a foreign bearer on {path}"),
                request("POST", path, &with_bearer, true),
                with_bearer,
            ));
        }
    }
    assert_all_forward_anonymous(&door, &mut seen, cases).await;
}
