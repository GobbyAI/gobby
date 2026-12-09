use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::http::{HeaderMap, Method, Request, StatusCode, header::DATE};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::route_family::RouteFamily;
use gobby_daemon::front_door::auth::AuthState;
use gobby_daemon::front_door::compare::{CompareLog, log_path};
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::proxy::client_for;
use gobby_daemon::front_door::registry::FAMILIES;
use gobby_daemon::front_door::routes::RouteTable;
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_daemon::startup::StartForm;
use tokio::net::TcpListener;

use crate::common;

const OBS_PATHS: &[&str] = &[
    "/api/admin/status",
    "/api/admin/config",
    "/api/admin/stats",
    "/api/admin/usage",
    "/api/admin/usage/ledger",
    "/api/metrics/current",
    "/api/metrics/snapshots",
    "/api/traces",
    "/api/feedback/status",
    "/api/observations/unmodeled",
];

async fn answer(door: &FrontDoor, uri: &str) -> (StatusCode, HeaderMap, Bytes) {
    let request = Request::get(uri).body(Body::empty()).expect("OBS request");
    let peer = SocketAddr::from((Ipv4Addr::LOCALHOST, 41000));
    let (mut parts, body) = door.handle(request, peer, false).await.into_parts();
    parts.headers.remove(DATE);
    let body = to_bytes(body, 4096).await.expect("OBS response body");
    (parts.status, parts.headers, body)
}

#[tokio::test]
async fn obs_dormant_has_exact_inventory_and_single_health_owner() {
    let mut obs_families = FAMILIES.iter().filter(|family| family.name() == "obs");
    let obs = obs_families.next().expect("OBS family is registered");
    assert!(obs_families.next().is_none(), "OBS registration is unique");
    assert_eq!(obs.default_backend(), RouteBackend::Proxy);
    assert!(obs.prefixes().is_empty());
    assert!(obs.route_claims().is_empty());
    assert!(!obs.router().has_routes());
    assert!(obs.browser_scope().is_none());

    let health_owners: Vec<_> = FAMILIES
        .iter()
        .filter(|family| {
            family.prefixes().contains(&"/api/health")
                || family
                    .route_claims()
                    .iter()
                    .any(|claim| claim.matches(&Method::GET, "/api/health", false))
        })
        .map(|family| family.name())
        .collect();
    assert_eq!(health_owners, ["health"]);

    let without_obs: Vec<&dyn RouteFamily<FrontDoorState>> = FAMILIES
        .iter()
        .copied()
        .filter(|family| family.name() != "obs")
        .collect();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind OBS test worker");
    let upstream = listener.local_addr().expect("OBS test worker address");
    let worker = tokio::spawn(async move {
        let app = Router::new().fallback(|request: Request<Body>| async move {
            format!("{} {}", request.method(), request.uri())
        });
        axum::serve(listener, app)
            .await
            .expect("serve OBS test worker");
    });

    let home = tempfile::tempdir().expect("isolated compare home");
    let auth = Arc::new(
        AuthState::new("synthetic-obs-auth".into(), None, Default::default()).expect("OBS auth"),
    );
    for (forwards, target, expected_status) in [
        (true, upstream, StatusCode::OK),
        (false, common::refused_addr().await, StatusCode::NOT_FOUND),
    ] {
        let mut state = FrontDoorState::new(target, BackendState::Down, Arc::clone(&auth));
        if !forwards {
            state.client = client_for(StartForm::NoWorker);
        }
        state.compare_log = Some(Arc::new(
            CompareLog::open(home.path()).expect("compare log"),
        ));
        let defaults = BTreeMap::new();
        let baseline = FrontDoor::new(
            state.clone(),
            RouteTable::new(&without_obs, &defaults, &state),
        );
        for routes in [
            defaults,
            BTreeMap::from([("obs".to_owned(), RouteBackend::Compare)]),
        ] {
            let door = FrontDoor::new(state.clone(), RouteTable::new(FAMILIES, &routes, &state));
            for path in OBS_PATHS {
                let uri = format!("{path}?limit=1&tag=%20");
                let expected = answer(&baseline, &uri).await;
                assert_eq!(expected.0, expected_status, "baseline GET {uri}");
                if forwards {
                    assert_eq!(expected.2, Bytes::from(format!("GET {uri}")));
                }
                assert_eq!(answer(&door, &uri).await, expected, "GET {uri}, {routes:?}");
            }
        }
    }
    assert!(
        std::fs::read(log_path(home.path()))
            .expect("read compare log")
            .is_empty(),
        "dormant OBS requests never enter compare dispatch"
    );
    worker.abort();
}
