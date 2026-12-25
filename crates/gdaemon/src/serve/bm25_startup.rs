//! Startup verification for the hub's code-index BM25 indexes.

use std::{
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use gobby_codeindex::jobs::{DEFAULT_LOCK_POLL, RepairOptions, native::FAMILY, repair_bm25_while};
use gobby_core::bootstrap::{HubDatabaseBootstrap, RouteBackend, RunMode};
use gobby_core::family::{Extensions, FamilyContext};
use gobby_core::write_fence::WriteFence;
use gobby_obs::status::CodeIndexVerification;
use serde_json::{Value, json};
use tokio::task::JoinHandle;

const SERVICE: &str = "code_index_bm25";
const TARGET: &str = "gobby.code_index";

#[derive(Default)]
pub(crate) struct StartupRepair(Mutex<Option<Value>>);

pub(super) fn install(extensions: &mut Extensions, bootstrap: &HubDatabaseBootstrap) {
    if bootstrap.mode != RunMode::Hub
        || !super::FAMILIES.iter().any(|family| {
            family.name() == FAMILY
                && bootstrap
                    .front_door
                    .routes
                    .get(FAMILY)
                    .copied()
                    .unwrap_or_else(|| family.default_backend())
                    == RouteBackend::Native
        })
    {
        return;
    }
    let repair = Arc::new(StartupRepair::default());
    extensions.insert_shared(Arc::clone(&repair));
    extensions.insert(repair as Arc<dyn CodeIndexVerification>);
}

/// Spawn one repair for the lease. Its PostgreSQL writes are guarded by the captured fence.
pub(crate) fn start(
    ctx: &FamilyContext,
    url: Option<&str>,
    fence: Option<&WriteFence>,
) -> Option<JoinHandle<()>> {
    ctx.extension::<StartupRepair>()?.start(ctx, url?, fence?)
}

impl StartupRepair {
    fn start(
        self: Arc<Self>,
        ctx: &FamilyContext,
        url: &str,
        fence: &WriteFence,
    ) -> Option<JoinHandle<()>> {
        let values = ctx.config_epoch().active_values;
        ctx.degraded().clear(SERVICE);
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = None;
        if values.get("code_index.enabled").and_then(Value::as_bool) == Some(false) {
            return None;
        }
        let timeout = values
            .get("code_index.maintenance_index_timeout_seconds")
            .and_then(Value::as_f64)
            .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
            .unwrap_or(Duration::from_secs(900));
        Some(self.launch(ctx, url.to_owned(), timeout, fence.clone()))
    }

    fn launch(
        self: Arc<Self>,
        ctx: &FamilyContext,
        url: String,
        timeout: Duration,
        fence: WriteFence,
    ) -> JoinHandle<()> {
        let ctx = ctx.clone();
        tokio::spawn(async move {
            let (complete, pending) = tokio::sync::oneshot::channel();
            // Tokio joins started blocking work on ordinary shutdown. Keep the synchronous
            // connection on a dedicated thread so its statement timeout cannot hold shutdown.
            // Each REINDEX still requires the captured fence, even after the receiver is gone.
            let worker = std::thread::Builder::new()
                .name("bm25-startup-repair".to_owned())
                .spawn(move || {
                    let result = repair_bm25_while(
                        &url,
                        &RepairOptions {
                            timeout,
                            lock_poll: DEFAULT_LOCK_POLL,
                            fence: Some(&fence),
                        },
                        &|| !complete.is_closed(),
                    );
                    let _ = complete.send(result);
                });
            let result = match worker {
                Ok(_) => pending.await.map_err(anyhow::Error::from),
                Err(error) => Err(error.into()),
            };
            let healthy = match result {
                Ok(Ok(status)) if status.healthy => {
                    let repaired: Vec<_> = status
                        .indexes
                        .iter()
                        .filter(|i| i.repaired)
                        .map(|i| i.name.as_str())
                        .collect();
                    if repaired.is_empty() {
                        tracing::info!(target: TARGET, "Code-index BM25 indexes verified healthy");
                    } else {
                        tracing::warn!(target: TARGET, "Repaired damaged code-index BM25 indexes: {}", repaired.join(", "));
                    }
                    true
                }
                Ok(Ok(status)) => {
                    let failures: Vec<_> = status
                        .indexes
                        .iter()
                        .filter(|i| i.state != "healthy")
                        .map(|i| format!("{}: {}", i.name, i.error.as_deref().unwrap_or(&i.state)))
                        .collect();
                    tracing::error!(target: TARGET, detail = %failures.join("; "), "Code-index BM25 recovery failed. Run `gobby postgres repair-code-index`, then restart Gobby.");
                    false
                }
                Ok(Err(error)) => {
                    tracing::warn!(target: TARGET, %error, "Code-index BM25 repair lost its write authority");
                    return;
                }
                Err(error) => {
                    tracing::error!(target: TARGET, %error, "Code-index BM25 recovery failed. Run `gobby postgres repair-code-index`, then restart Gobby.");
                    false
                }
            };
            if !healthy {
                ctx.degraded().mark(SERVICE);
            }
            *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(json!({
                "verified_at": chrono::Utc::now().to_rfc3339(),
                "healthy": healthy,
            }));
        })
    }
}

impl CodeIndexVerification for StartupRepair {
    fn verification(&self) -> Option<Value> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[cfg(test)]
#[tokio::test]
async fn failed_repair_publishes_unhealthy_verification() -> anyhow::Result<()> {
    let repair = Arc::new(StartupRepair::default());
    let context = FamilyContext::unconfigured();
    assert!(repair.verification().is_none());

    repair
        .clone()
        .launch(
            &context,
            "postgresql://127.0.0.1:1/unused?connect_timeout=1".to_owned(),
            Duration::from_secs(1),
            WriteFence::new("bm25-startup-test", 1),
        )
        .await?;

    let observation = repair.verification().expect("BM25 startup verification");
    assert_eq!(observation["healthy"], false);
    assert!(context.degraded().contains(SERVICE));
    let recorded_at = observation["verified_at"]
        .as_str()
        .expect("verification time");
    chrono::DateTime::parse_from_rfc3339(recorded_at)?;
    Ok(())
}

#[cfg(test)]
#[path = "bm25_startup/tests.rs"]
mod tests;
