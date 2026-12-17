use gobby_core::bootstrap::RouteBackend;
use gobby_terminals::family::WsRoutes;

use super::*;

#[test]
fn proxy_and_compare_leave_handoff_effects_with_python() -> anyhow::Result<()> {
    for backend in [RouteBackend::Proxy, RouteBackend::Compare] {
        let terminals = RouteLatch::new(backend, WsRoutes::Registered)?;
        assert!(Owner::bind(&terminals).is_none());
    }
    let native = RouteLatch::new(RouteBackend::Native, WsRoutes::Registered)?;
    assert!(
        Owner::bind(&native).is_some(),
        "native mode binds one handoff owner"
    );
    Ok(())
}
