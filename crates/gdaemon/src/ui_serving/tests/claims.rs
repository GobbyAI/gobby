use axum::http::Method;
use gobby_core::route_family::{Credential, Gate, Kind, PathMatch, RouteFamily};

use crate::ui_serving::UI;

#[test]
fn ui_rows_use_the_final_claim_phase() {
    let claims = UI.route_claims();
    assert_eq!(claims.len(), 3);
    for claim in claims {
        assert_eq!(claim.method, None);
        assert_eq!(claim.gate, Gate::AfterRefusal);
        assert_eq!(claim.credential, Credential::AfterAuthenticate);
    }
    // Spelled through `Debug`, so the expectation names the row's exact exclusions.
    assert_eq!(
        format!("{:?}", catch_all().path),
        format!("AnyExcept({DAEMON_OWNED:?})")
    );
}

/// The first path segments the daemon serves itself, which the web UI never claims.
const DAEMON_OWNED: [&str; 10] = [
    "__gobby__",
    "admin",
    "api",
    "health",
    "mcp",
    "memories",
    "sessions",
    "skills",
    "tasks",
    "ws",
];

/// The UI's catch-all row: the one of any kind that takes an SPA route.
fn catch_all() -> &'static gobby_core::route_family::RouteClaim {
    UI.route_claims()
        .iter()
        .find(|claim| claim.kind == Kind::Any && claim.matches(&Method::GET, "/spa/page", false))
        .expect("UI catch-all claim")
}

/// The catch-all row skips a path whose first non-empty segment is daemon-owned, however
/// many leading slashes precede it, and takes every other path.
#[test]
fn catch_all_row_skips_only_daemon_owned_first_segments() {
    let claim = catch_all();
    let claimed: Vec<String> = DAEMON_OWNED
        .iter()
        .flat_map(|segment| {
            [
                format!("/{segment}"),
                format!("/{segment}/x"),
                format!("//{segment}/x"),
            ]
        })
        .filter(|path| claim.matches(&Method::GET, path, false))
        .collect();
    assert_eq!(claimed, Vec::<String>::new());
    for path in [
        "/",
        "/some/spa/route",
        "/apiary",
        "/memory/x",
        "/_gobby/ws/bridge",
    ] {
        assert!(claim.matches(&Method::GET, path, false), "{path}");
    }
}

#[test]
fn hmr_segment_accepts_only_upgrades() {
    let hmr = UI
        .route_claims()
        .iter()
        .find(|claim| claim.path == PathMatch::Segment("/__vite_hmr"))
        .expect("UI HMR claim");
    assert_eq!(hmr.kind, Kind::UpgradeOnly);
    assert!(hmr.matches(&Method::GET, "/__vite_hmr/socket", true));
    assert!(!hmr.matches(&Method::GET, "/__vite_hmr/socket", false));
    assert!(!hmr.matches(&Method::GET, "/__vite_hmr_extra", true));
}

#[test]
fn assets_row_requires_the_slash_after_the_mount() {
    let assets = UI
        .route_claims()
        .iter()
        .find(|claim| claim.path == PathMatch::RawPrefix("/assets/"))
        .expect("UI assets claim");
    assert!(assets.matches(&Method::GET, "/assets/app.js", false));
    assert!(!assets.matches(&Method::GET, "/assets", false));
    assert!(!assets.matches(&Method::GET, "/assetsx/app.js", false));
}
