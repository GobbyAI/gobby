//! The provider catalog must serve the launch model before spawn writes anything.

use std::time::Duration;

use gobby_agents::spawn_capability_facts::{SpawnCatalogFacts, read_spawn_catalog_facts};
use serde_json::{Value, json};
use tokio::time::{Instant, timeout};

use super::preflight::Selection;
use super::{SpawnError, SpawnHost};
use crate::agent_spawn_preview::{
    ModelCatalog, SPAWN_PROVIDERS, incompatibility_detail, incompatibility_message,
};
use crate::nodes::agents::commands::PREPARE_TIMEOUT;

impl SpawnHost {
    /// Refuse a model its provider does not serve, after one new collection of that
    /// provider's catalog. Returns the time the collection took from the launch limit.
    pub(super) async fn check_model(
        &self,
        selection: &Selection,
    ) -> Result<Result<Duration, Value>, SpawnError> {
        let Some(model) = selection.model.as_deref() else {
            return Ok(Ok(Duration::ZERO));
        };
        let provider = selection.provider.as_str();
        let mut catalog = ModelCatalog {
            initial: self.model_facts(provider, model).await?,
            refreshed: None,
        };
        let mut spent = Duration::ZERO;
        if catalog.check(provider, model).is_err() {
            let started = Instant::now();
            let collected = timeout(PREPARE_TIMEOUT, self.io.recollect_capabilities(provider))
                .await
                .unwrap_or(false);
            if collected {
                catalog.refreshed = Some(self.model_facts(provider, model).await?);
            }
            spent = started.elapsed();
        }
        Ok(match catalog.check(provider, model) {
            Ok(()) => Ok(spent),
            Err(failure) => {
                let mut refusal = incompatibility_detail(&failure);
                refusal["success"] = json!(false);
                refusal["error"] = json!(incompatibility_message(&failure));
                Err(refusal)
            }
        })
    }

    async fn model_facts(
        &self,
        provider: &str,
        model: &str,
    ) -> Result<SpawnCatalogFacts<'static>, SpawnError> {
        read_spawn_catalog_facts(&self.pool, provider, model, SPAWN_PROVIDERS)
            .await
            .map_err(|_| SpawnError::Failed)
    }
}
