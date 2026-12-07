//! The UI's browser scope for a confined class B caller.

use gobby_core::admission::ObjectScope;
use gobby_core::route_family::RouteFamily;
use gobby_daemon::front_door::FrontDoorState;
use gobby_daemon::ui_serving::UI;

const METHODS: [&str; 7] = ["GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"];
const DAEMON_OWNED: [&str; 3] = ["/api/fixture", "/mcp/x", "/ws"];
const SPA_PAGE: &str = "/fixture-spa/page";

/// Python's UI serves GET and HEAD (`src/gobby/servers/_app_ui.py:274-285,313-316`) and no
/// OPTIONS in any mode, so a confined caller is scoped there alone. A daemon-owned path is
/// handed back to the relay unserved, so every method keeps the relay's outcome.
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
    let expected: Vec<_> = [("GET", SPA_PAGE), ("HEAD", SPA_PAGE)]
        .into_iter()
        .chain(
            DAEMON_OWNED
                .into_iter()
                .flat_map(|path| METHODS.map(|method| (method, path))),
        )
        .map(|(method, path)| (method, path, ObjectScope::ProjectSelector))
        .collect();
    assert_eq!(scoped, expected);
}
