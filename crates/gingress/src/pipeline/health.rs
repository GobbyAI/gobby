//! Readiness checks for each routed hook delivery.

use std::time::Duration;

use gobby_core::route_family::BoxFut;
use gobby_workflows::event::{HookDecision, HookEventType, HookResponse};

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
    monitor: &dyn HealthMonitor,
    event_type: HookEventType,
) -> BoxFut<'_, Result<Option<HookResponse>, DispatchError>> {
    Box::pin(async move {
        if monitor.cached_status()?.ready {
            return Ok(None);
        }
        let critical = matches!(
            event_type,
            HookEventType::SessionStart
                | HookEventType::SessionEnd
                | HookEventType::PreCompact
                | HookEventType::AfterAgent
                | HookEventType::Stop
        );
        if critical {
            for delay in [500, 1000, 2000] {
                monitor.sleep(Duration::from_millis(delay)).await;
                if monitor.check_now().await? {
                    return Ok(None);
                }
            }
        } else if monitor.check_now().await? {
            return Ok(None);
        }
        let HealthStatus { status, reason, .. } = monitor.cached_status()?;
        if let Some(source) = monitor
            .restart_source(Duration::from_secs(120))?
            .filter(|s| !s.is_empty())
        {
            return Err(DispatchError::DaemonNotReady {
                status: format!("restarting ({source})"),
                reason,
            });
        }
        if matches!(event_type, HookEventType::Stop | HookEventType::AfterAgent) {
            return Ok(Some(HookResponse {
                decision: HookDecision::Block,
                reason: Some(format!(
                    "Daemon {status}: {}",
                    reason
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .unwrap_or("Unknown")
                )),
                ..Default::default()
            }));
        }
        Err(DispatchError::DaemonNotReady { status, reason })
    })
}
