//! Provider catalogs with synthetic collectors for the spawn compatibility rows.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::Utc;
use gobby_ai::providers::capabilities::CapabilityCoordinator;
use gobby_ai::providers::capabilities::collectors::{
    CapabilityCollector, CapabilityModel, CollectorFailure, CollectorRegistry, SourceSpec,
};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;

/// Lists the models a row gives it and counts how often it was asked.
pub(crate) struct ListedModels {
    models: Mutex<Vec<&'static str>>,
    collections: AtomicUsize,
}

impl ListedModels {
    fn new(models: &[&'static str]) -> Arc<Self> {
        Arc::new(Self {
            models: Mutex::new(models.to_vec()),
            collections: AtomicUsize::new(0),
        })
    }

    /// Change what the next collection publishes.
    pub(crate) fn list(&self, models: &[&'static str]) {
        *self.models.lock().expect("listed models") = models.to_vec();
    }

    /// Collections since the catalogs were first published.
    pub(crate) fn refreshes(&self) -> usize {
        self.collections.load(Ordering::SeqCst)
    }
}

impl CapabilityCollector for ListedModels {
    fn sources(&self) -> Vec<SourceSpec> {
        vec![SourceSpec {
            key: "synthetic-catalog".into(),
            url: None,
            required: true,
        }]
    }

    fn collect(&self) -> BoxFut<'_, Result<Vec<CapabilityModel>, CollectorFailure>> {
        self.collections.fetch_add(1, Ordering::SeqCst);
        let models = self
            .models
            .lock()
            .expect("listed models")
            .iter()
            .map(|id| {
                let mut model = CapabilityModel::new((*id).into(), (*id).into());
                model.efforts = Some(vec!["medium".into()]);
                model
            })
            .collect();
        Box::pin(async move { Ok(models) })
    }
}

/// Publish two authoritative provider catalogs and return the first one's list. The
/// coordinator's clock stands still, so each provider can be refreshed on demand once.
pub(crate) async fn published(
    pool: &Arc<Pool>,
    (provider, models): (&str, &[&'static str]),
    (other, other_models): (&str, &[&'static str]),
) -> (CapabilityCoordinator, Arc<ListedModels>) {
    let listed = ListedModels::new(models);
    let collector: Arc<dyn CapabilityCollector> = listed.clone();
    let other_collector: Arc<dyn CapabilityCollector> = ListedModels::new(other_models);
    let coordinator = CapabilityCoordinator::new(
        Arc::clone(pool),
        CollectorRegistry::from([
            (provider.into(), collector),
            (other.into(), other_collector),
        ]),
        Arc::new(Utc::now),
        Arc::new(|| Duration::ZERO),
        None,
    );
    coordinator.refresh_all().await;
    let catalogs: i64 = pool
        .get()
        .await
        .expect("catalog connection")
        .query_one(
            "SELECT count(*) FROM provider_capability_refresh_state WHERE state = 'ok'",
            &[],
        )
        .await
        .expect("read published catalogs")
        .get(0);
    assert_eq!(catalogs, 2, "both synthetic catalogs must be authoritative");
    listed.collections.store(0, Ordering::SeqCst);
    (coordinator, listed)
}
