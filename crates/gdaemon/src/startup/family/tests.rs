use gobby_core::bootstrap::RouteBackend;
use gobby_core::route_family::RouteFamily;

use super::{StartupProgressFamily, row_backend};
use crate::lifecycle::worker_handshake::RunnerMode;

#[test]
fn row_backend_maps_each_mode() {
    assert_eq!(
        (
            row_backend(RunnerMode::Python),
            row_backend(RunnerMode::Rust)
        ),
        (RouteBackend::Proxy, RouteBackend::Native),
        "Python mode proxies the row and Rust mode serves it natively"
    );
}

#[test]
fn row_default_is_proxy_under_the_shipped_default() {
    assert_eq!(
        StartupProgressFamily.default_backend(),
        RouteBackend::Proxy,
        "the shipped runner default proxies the row to Python"
    );
}
