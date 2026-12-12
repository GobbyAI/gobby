//! The UI's browser scope for a confined class B caller.

use gobby_core::admission::ObjectScope;
use gobby_core::route_family::RouteFamily;
use gobby_daemon::front_door::FrontDoorState;
use gobby_daemon::ui_serving::UI;

const METHODS: [&str; 7] = ["GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"];
const DAEMON_OWNED: [&str; 3] = ["/api/fixture", "/mcp/x", "/ws"];
const SPA_PAGE: &str = "/fixture-spa/page";

/// Python's UI serves GET and HEAD (`src/gobby/servers/_app_ui.py:274-285,313-316`) and no
/// OPTIONS in any mode, so the UI's scope grants a confined caller those two methods alone,
/// on every path. The UI's claim never matches a daemon-owned first segment, so its scope is
/// never read there; the daemon-owned paths are walked only to pin that the scope grants
/// nothing beyond reads.
#[test]
fn ui_scopes_reads_and_daemon_owned_paths_alone() {
    let scope = |method: &str, path: &str| {
        RouteFamily::<FrontDoorState>::browser_scope(&UI).and_then(|scope| {
            let method = method.parse().expect("a method");
            scope.object_scope(&method, path)
        })
    };
    let scoped: Vec<(&str, &str, ObjectScope)> = std::iter::once(SPA_PAGE)
        .chain(DAEMON_OWNED)
        .flat_map(|path| METHODS.map(|method| (method, path)))
        .filter_map(|(method, path)| Some((method, path, scope(method, path)?)))
        .collect();
    let expected: Vec<_> = std::iter::once(SPA_PAGE)
        .chain(DAEMON_OWNED)
        .flat_map(|path| [("GET", path), ("HEAD", path)])
        .map(|(method, path)| (method, path, ObjectScope::ProjectSelector))
        .collect();
    assert_eq!(scoped, expected);
}

/// No claim row of the UI matches a daemon-owned path, for any method, plain or as an
/// upgrade, so the front door never hands such a request to the UI.
#[test]
fn ui_claim_rows_match_no_daemon_owned_path() {
    let mut matched = Vec::new();
    for claim in RouteFamily::<FrontDoorState>::route_claims(&UI) {
        for path in DAEMON_OWNED {
            for method in METHODS {
                let parsed = method.parse().expect("a method");
                for upgrade in [false, true] {
                    if claim.matches(&parsed, path, upgrade) {
                        matched.push((claim.path, method, path, upgrade));
                    }
                }
            }
        }
    }
    assert_eq!(matched, Vec::new());
}
