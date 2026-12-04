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
fn row_default_is_native_under_the_shipped_default() {
    assert_eq!(
        StartupProgressFamily.default_backend(),
        RouteBackend::Native,
        "the shipped runner default serves the row natively"
    );
}
