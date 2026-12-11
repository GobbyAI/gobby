//! Readiness checks for each routed hook delivery.

use std::time::Duration;

use gobby_core::route_family::BoxFut;
use gobby_workflows::event::{HookEventType, HookResponse};

use super::DispatchError;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HealthStatus {
    pub ready: bool,
    pub status: String,
    pub reason: Option<String>,
}

/// The readiness and restart-intent owner, including an injectable async wait.
pub trait HealthMonitor: Send + Sync {
    fn cached_status(&self) -> Result<HealthStatus, DispatchError>;
    fn check_now(&self) -> BoxFut<'_, Result<bool, DispatchError>>;
    fn sleep(&self, duration: Duration) -> BoxFut<'_, ()>;
    fn restart_source(&self, max_age: Duration) -> Result<Option<String>, DispatchError>;
}

pub fn ensure_daemon_ready(
    _monitor: &dyn HealthMonitor,
    _event_type: HookEventType,
) -> BoxFut<'_, Result<Option<HookResponse>, DispatchError>> {
    Box::pin(async { Err(DispatchError::SeamUnavailable) })
}
