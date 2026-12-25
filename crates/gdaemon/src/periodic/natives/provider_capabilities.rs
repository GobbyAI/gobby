//! The lease owns provider capability preparation and the periodic refresh.

use std::{io, sync::Arc};

use gobby_ai::providers::capabilities::CapabilityCoordinator;
use gobby_core::family::FamilyContext;
use gobby_core::postgres_pool::FenceCapture;
use tokio::sync::OnceCell;

use super::{AttemptContext, NativeContext, NativeFuture, NativeOutcome, NativeStep, NativeStop};

#[cfg(test)]
mod tests;

pub(super) const STEP: &str = "provider-capability-refresh";
pub(super) const CUT: &str = "CP-WAVE1-CUT";
const REFRESH_ENABLED: &str = "provider_capabilities.refresh_enabled";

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
    let capture = context
        .fence
        .and_then(|fence| pool.capture_fence_for(fence))
        .ok_or_else(|| io::Error::other("Capability maintenance requires the serve pool lease"))?;
    let coordinator = family
        .extension::<CapabilityCoordinator>()
        .ok_or_else(|| io::Error::other("Capability maintenance requires its coordinator"))?;
    Ok(Arc::new(Refresh {
        coordinator,
        family: family.clone(),
        capture,
        prepared: Arc::new(OnceCell::new()),
    }))
}

struct Refresh {
    coordinator: Arc<CapabilityCoordinator>,
    family: FamilyContext,
    capture: FenceCapture,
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
        let capture = self.capture.with_own_flag();
        let coordinator = Arc::clone(&self.coordinator);
        let prepared = Arc::clone(&self.prepared);
        Box::pin(async move {
            let mut stop = stop;
            let mut error = None;
            if !*stop.0.borrow() {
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
                tokio::select! {
                    biased;
                    _ = stop.stopped() => {}
                    result = maintenance => error = result.err(),
                }
            }
            if capture.refused() {
                error = Some("Provider capability lease was lost");
            }
            NativeOutcome {
                ok: error.is_none(),
                error: error.map(str::to_owned),
                next_delay: None,
                count: None,
            }
        })
    }
}
