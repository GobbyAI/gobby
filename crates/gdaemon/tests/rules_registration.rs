use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use axum::body::Body;
use axum::http::Method;
use bytes::Bytes;
use gobby_core::api_key_format;
use gobby_core::bootstrap::RouteBackend;
use gobby_daemon::front_door::admission::browser::BrowserTestingOwner;
use gobby_daemon::front_door::auth::authenticated_headers;
use gobby_daemon::front_door::registry::{activation_plan, selectable};

use super::{
    AUTHORITY_REFUSED, AnyKey, Forwarded, HOST, Liveness, Relayed, USER, claims, door_with,
    native_registry, outcome, recording_backend, request,
};

const FAMILY: &str = "rules";
const PREFIXES: [&str; 2] = ["/api/rules", "/api/variables"];
const VARIABLES: &str = "/api/variables";

#[tokio::test]
async fn rules_family_default_relays_native() {
    assert_eq!(
        relay_for(None, RouteBackend::Native).await,
        ["backend", AUTHORITY_REFUSED]
    );
}

#[tokio::test]
async fn rules_family_proxy_override_relays() {
    assert_eq!(
        relay_for(Some(RouteBackend::Proxy), RouteBackend::Proxy).await,
        ["backend", "backend"]
    );
}

#[tokio::test]
async fn rules_family_native_override_relays() {
    assert_eq!(
        relay_for(Some(RouteBackend::Native), RouteBackend::Native).await,
        ["backend", AUTHORITY_REFUSED]
    );
}

#[tokio::test]
async fn rules_family_compare_override_relays() {
    assert_eq!(
        relay_for(Some(RouteBackend::Compare), RouteBackend::Compare).await,
        ["backend", AUTHORITY_REFUSED]
    );
}

async fn relay_for(
    override_backend: Option<RouteBackend>,
    expected_backend: RouteBackend,
) -> [String; 2] {
    let home = tempfile::tempdir().expect("isolated front-door home");
    let families = selectable(None, home.path());
    let routes: BTreeMap<_, _> = override_backend
        .into_iter()
        .map(|backend| (FAMILY.to_owned(), backend))
        .collect();
    let plan = activation_plan(&families, &routes);
    let installed: Vec<_> = plan
        .iter()
        .filter(|entry| entry.family.name() == FAMILY)
        .collect();
    assert_eq!(installed.len(), 1, "install exactly one rules route family");
    let entry = installed[0];
    assert_eq!(entry.family.prefixes(), PREFIXES);
    assert_eq!(entry.backend, expected_backend);
    assert!(entry.family.route_claims().is_empty());
    assert!(!entry.family.preflight_owned(&Method::POST, VARIABLES));

    let routes_claimed = expected_backend == RouteBackend::Proxy;
    let (plain_method, confined_method) = if routes_claimed {
        (Method::POST, Method::GET)
    } else {
        (Method::PATCH, Method::PATCH)
    };

    let (backend, seen) = recording_backend().await;
    let registry = native_registry();
    let liveness = Arc::new(Liveness::new(true));
    let door = door_with(
        backend,
        Some(Arc::new(AnyKey)),
        &families,
        &routes,
        // Let the shared seam decide the browser cookie before family dispatch.
        |state| {
            state.with_browser_testing(
                BrowserTestingOwner::Native,
                Arc::clone(&registry),
                liveness.clone(),
            )
        },
    );
    let bearer = format!("Bearer {}", api_key_format::generate());
    let confined = claims();
    let token = registry.mint(USER, &confined);
    let cookie = format!("gobby_session={token}");
    let plain_uri = format!("{VARIABLES}?view=all");
    let confined_uri = format!("{VARIABLES}?project_id={}", confined.project_id);
    let payload = Bytes::from_static(br#"{"name":"synthetic-rule"}"#);
    let mut plain_request = request(
        plain_method.clone(),
        &plain_uri,
        &[HOST, ("authorization", &bearer)],
    );
    *plain_request.body_mut() = Body::from(payload.clone());
    let (parts, body) = plain_request.into_parts();
    assert_eq!(entry.family.claims(&parts), routes_claimed);
    let plain_request = axum::http::Request::from_parts(parts, body);

    let confined_request = request(
        confined_method.clone(),
        &confined_uri,
        &[HOST, ("cookie", &cookie)],
    );
    let (parts, body) = confined_request.into_parts();
    assert_eq!(entry.family.claims(&parts), routes_claimed);
    let confined_request = axum::http::Request::from_parts(parts, body);

    let outcomes = [
        outcome(&door, plain_request).await,
        outcome(&door, confined_request).await,
    ];
    assert_eq!(liveness.calls.load(Ordering::SeqCst), 1);
    let mut expected_relays = vec![Relayed {
        forwarded: Forwarded {
            path: VARIABLES.to_owned(),
            cookie: None,
            authorization: Some(bearer),
            identity: authenticated_headers().collect(),
        },
        method: plain_method,
        uri: plain_uri.parse().expect("plain URI"),
        body: payload,
    }];
    if routes_claimed {
        expected_relays.push(Relayed {
            forwarded: Forwarded {
                path: VARIABLES.to_owned(),
                cookie: Some(cookie),
                authorization: None,
                identity: Vec::new(),
            },
            method: confined_method,
            uri: confined_uri.parse().expect("project-confined URI"),
            body: Bytes::new(),
        });
    }
    assert_eq!(*seen.lock().expect("backend record"), expected_relays);
    outcomes
}
