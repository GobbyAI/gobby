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
    assert!(claims.iter().any(|claim| claim.path == PathMatch::Any));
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
