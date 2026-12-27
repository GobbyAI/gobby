//! Provider-capability maintenance. Construction performs no I/O and
//! does not schedule refreshes.

mod catalog;
pub mod collectors;
mod context_window;
pub mod coverage;
mod seed;
mod store;

pub(super) use catalog::read_catalog_snapshot;
pub use catalog::{
    CatalogAuthority, CatalogMatchKind, CatalogModel, CatalogModelMatch, ProviderCatalog,
    ProviderCatalogReadError, read_provider_catalog,
};
pub use collectors::ReasoningSupport;
pub use context_window::resolve_context_window;
pub(super) use context_window::{ContextWindow, resolve_context};

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use tokio::sync::Mutex;

use collectors::{
    CapabilityCollector, CollectorFailure, CollectorRegistry, failed_sources, valid_models,
};
use coverage::CoverageAudit;

const COOLDOWN: Duration = Duration::from_secs(60);
const SOURCE_TIMEOUT: Duration = Duration::from_secs(30);

type SeedClock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;
type RecollectClock = Arc<dyn Fn() -> Duration + Send + Sync>;

pub struct CapabilityCoordinator {
    pool: Arc<Pool>,
    collectors: CollectorRegistry,
    recollected: BTreeMap<String, Mutex<Option<Duration>>>,
    seed_clock: SeedClock,
    recollect_clock: RecollectClock,
    auditor: Option<Arc<dyn CoverageAudit>>,
}

impl CapabilityCoordinator {
    pub fn new(
        pool: Arc<Pool>,
        collectors: CollectorRegistry,
        seed_clock: SeedClock,
        recollect_clock: RecollectClock,
        auditor: Option<Arc<dyn CoverageAudit>>,
    ) -> Self {
        let recollected = collectors
            .keys()
            .map(|provider| (provider.clone(), Mutex::new(None)))
            .collect();
        Self {
            pool,
            collectors,
            recollected,
            seed_clock,
            recollect_clock,
            auditor,
        }
    }

    /// Prepare cold-start source state and approved fallback rows, then audit.
    pub async fn prepare(&self) -> bool {
        self.prepare_with_seed_hook(Box::pin(async {})).await
    }

    /// Injectable rendezvous after observing an absent Claude seed, before its
    /// transactional recheck. The ordinary preparation supplies no work here.
    #[doc(hidden)]
    pub async fn prepare_with_seed_hook(&self, before_publish: BoxFut<'_, ()>) -> bool {
        let at = (self.seed_clock)().to_rfc3339();
        let mut hook = Some(before_publish);
        for seed in seed::seeds() {
            match store::has_rows(&self.pool, seed.provider, seed.models.is_empty()).await {
                Some(true) => continue,
                Some(false) => {}
                None => return false,
            }
            if seed.provider == "claude"
                && let Some(hook) = hook.take()
            {
                hook.await;
            }
            if store::publish(
                &self.pool,
                seed.provider,
                &seed.models,
                &seed.sources,
                &[],
                &at,
                true,
            )
            .await
            .is_none()
            {
                return false;
            }
        }
        if let Some(auditor) = &self.auditor
            && auditor.audit().await.is_err()
        {
            tracing::error!("Provider model metadata coverage audit failed during startup");
        }
        true
    }

    /// Re-collect one registered provider outside the periodic cadence. Returns
    /// whether a collection ran, even if that collection failed.
    pub async fn refresh_provider(&self, provider: &str) -> bool {
        let Some(collector) = self.collectors.get(provider) else {
            return false;
        };
        let Some(lock) = self.recollected.get(provider) else {
            return false;
        };
        let mut last = lock.lock().await;
        let now = (self.recollect_clock)();
        if last.is_some_and(|previous| now.saturating_sub(previous) < COOLDOWN) {
            return false;
        }
        *last = Some(now);
        self.collect(provider, collector.as_ref()).await;
        true
    }

    /// Run the scheduled pass independently of the on-demand cooldown. Share
    /// the provider lock so an on-demand miss cannot collect concurrently.
    pub async fn refresh_all(&self) {
        for (provider, collector) in &self.collectors {
            let _provider = self.recollected[provider].lock().await;
            self.collect(provider, collector.as_ref()).await;
        }
    }

    async fn collect(&self, provider: &str, collector: &dyn CapabilityCollector) {
        let sources = collector.sources();
        let result = tokio::time::timeout(SOURCE_TIMEOUT, collector.collect_with_status()).await;
        let failure = match result {
            Ok(Ok(collected)) if valid_models(&collected.models) => {
                let at = collected.observed_at.unwrap_or_else(Utc::now).to_rfc3339();
                if store::publish(
                    &self.pool,
                    provider,
                    &collected.models,
                    &sources,
                    &collected.failed_optional_sources,
                    &at,
                    false,
                )
                .await
                .is_some()
                {
                    if let Some(auditor) = &self.auditor
                        && auditor.audit().await.is_err()
                    {
                        tracing::error!(
                            "Provider model metadata coverage audit failed after {provider} refresh"
                        );
                    }
                    return;
                }
                CollectorFailure { source_key: None }
            }
            Ok(Err(failure)) => failure,
            _ => CollectorFailure { source_key: None },
        };
        let failed = failed_sources(&sources, &failure);
        let _ = store::record_failure(&self.pool, provider, &failed).await;
        tracing::warn!(
            "Provider capability refresh failed for {provider}: Provider capability refresh failed"
        );
    }
}
