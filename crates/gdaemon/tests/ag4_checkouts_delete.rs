//! Native checkout DELETE ownership and behavior.

mod behavior;

use axum::http::Method;
use gobby_agents::{CHECKOUTS, CheckoutsFamily};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::route_family::RouteFamily;
use serde_json::Value;

const WORKTREE: &str = "d1000000-0000-4000-8000-000000000005";
const CLONE: &str = "d1000000-0000-4000-8000-000000000006";

fn assert_delete_claim(shard: &str, placeholder: &str, id: &str) {
    let shard: Value = serde_json::from_str(shard).expect("recorded checkout shard");
    let identity = shard["identity"].as_str().expect("recorded HTTP identity");
    let path = identity
        .strip_prefix("HTTP DELETE ")
        .expect("DELETE identity");
    let path = path.replace(placeholder, id);
    assert_eq!(
        <CheckoutsFamily as RouteFamily<()>>::default_backend(&CHECKOUTS),
        RouteBackend::Proxy,
        "native implementation must remain dormant"
    );
    let claims = <CheckoutsFamily as RouteFamily<()>>::route_claims(&CHECKOUTS);
    assert!(
        claims
            .iter()
            .any(|claim| claim.matches(&Method::DELETE, &path, false)),
        "native checkouts family must claim recorded DELETE {path}"
    );
}

#[test]
fn recorded_worktree_delete_is_owned_by_checkouts() {
    assert_delete_claim(
        include_str!(
            "../../../tests/fixtures/port/ag4-checkouts/cases/http-delete-api-source-control-worktrees-worktree-id.json"
        ),
        "{worktree_id}",
        WORKTREE,
    );
}

#[test]
fn recorded_clone_delete_is_owned_by_checkouts() {
    assert_delete_claim(
        include_str!(
            "../../../tests/fixtures/port/ag4-checkouts/cases/http-delete-api-source-control-clones-clone-id.json"
        ),
        "{clone_id}",
        CLONE,
    );
}
