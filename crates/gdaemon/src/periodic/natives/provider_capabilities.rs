//! The lease owns provider capability preparation and the periodic refresh.

use std::{io, sync::Arc};

use gobby_ai::providers::capabilities::CapabilityCoordinator;
use gobby_core::family::FamilyContext;
use gobby_core::write_fence::WriteFence;
use tokio::sync::OnceCell;

use super::{AttemptContext, NativeContext, NativeFuture, NativeOutcome, NativeStep, NativeStop};

#[cfg(test)]
pub(super) mod tests;

pub(super) const STEP: &str = "provider-capability-refresh";
pub(super) const CUT: &str = "CP-WAVE1-CUT";
const REFRESH_ENABLED: &str = "provider_capabilities.refresh_enabled";
const LEASE_LOST: &str = "Provider capability lease was lost";

pub(super) fn cut_active(id: &str, _: &NativeContext<'_>) -> bool {
    id == CUT
}

pub(super) fn step(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    let family = context
        .family
        .ok_or_else(|| io::Error::other("Capability maintenance requires a family context"))?;
    let pool = family
        .serve_pool()
        .ok_or_else(|| io::Error::other("Capability maintenance requires the serve pool"))?;
    let fence = context
        .fence
        .filter(|fence| pool.capture_fence_for(fence).is_some())
        .ok_or_else(|| io::Error::other("Capability maintenance requires the serve pool lease"))?;
    let coordinator = family
        .extension::<CapabilityCoordinator>()
        .ok_or_else(|| io::Error::other("Capability maintenance requires its coordinator"))?;
    Ok(Arc::new(Refresh {
        coordinator,
        family: family.clone(),
        fence: fence.clone(),
        prepared: Arc::new(OnceCell::new()),
    }))
}

struct Refresh {
    coordinator: Arc<CapabilityCoordinator>,
    family: FamilyContext,
    /// The lease the step was built under. Each attempt is admitted under it anew, so one that
    /// starts after the pool was revoked or rebound writes nothing.
    fence: WriteFence,
    prepared: Arc<OnceCell<()>>,
}

impl NativeStep for Refresh {
    fn run(&self, stop: NativeStop) -> NativeFuture {
        self.run_attempt(stop, None)
    }

    fn run_attempt(&self, stop: NativeStop, attempt: Option<&AttemptContext>) -> NativeFuture {
        let epoch = attempt.map_or_else(
            || self.family.config_epoch(),
            |attempt| attempt.epoch.clone(),
        );
        let refresh_enabled = epoch
            .active_values
            .get(REFRESH_ENABLED)
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(true);
        let capture = self
            .family
            .serve_pool()
            .and_then(|pool| pool.capture_fence_for(&self.fence));
        let coordinator = Arc::clone(&self.coordinator);
        let prepared = Arc::clone(&self.prepared);
        Box::pin(async move {
            let mut stop = stop;
            let error = match capture {
                _ if *stop.0.borrow() => None,
                None => Some(LEASE_LOST),
                Some(capture) => {
                    let maintenance = capture.clone().scope(async {
                        prepared
                            .get_or_try_init(|| async {
                                coordinator
                                    .prepare()
                                    .await
                                    .then_some(())
                                    .ok_or("Provider capability preparation failed")
                            })
                            .await?;
                        if refresh_enabled {
                            coordinator.refresh_all().await;
                        }
                        Ok(())
                    });
                    let error = tokio::select! {
                        biased;
                        _ = stop.stopped() => None,
                        result = maintenance => result.err(),
                    };
                    if capture.refused() {
                        Some(LEASE_LOST)
                    } else {
                        error
                    }
                }
            };
            NativeOutcome {
                ok: error.is_none(),
                error: error.map(str::to_owned),
                next_delay: None,
                count: None,
            }
        })
    }
}
