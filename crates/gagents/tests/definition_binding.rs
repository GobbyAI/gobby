use std::time::{SystemTime, UNIX_EPOCH};

use gobby_agents::CHECKOUTS;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::route_family::RouteFamily;

#[test]
fn dormant_definition_binding_has_no_effect() {
    let root = std::env::temp_dir().join(format!(
        "gobby-dormant-binding-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    assert!(!root.exists());

    assert!(RouteFamily::<()>::prefixes(&CHECKOUTS).is_empty());
    assert!(RouteFamily::<()>::route_claims(&CHECKOUTS).is_empty());
    assert_eq!(
        RouteFamily::<()>::default_backend(&CHECKOUTS),
        RouteBackend::Proxy
    );
    assert!(!root.exists());
}
