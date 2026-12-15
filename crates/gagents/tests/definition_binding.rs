use gobby_agents::CHECKOUTS;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::route_family::RouteFamily;

#[test]
fn checkout_family_defaults_to_proxy() {
    assert_eq!(
        RouteFamily::<()>::default_backend(&CHECKOUTS),
        RouteBackend::Proxy
    );
}
