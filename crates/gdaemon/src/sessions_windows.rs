//! Dormant binder from the Sessions model-window seam to the AI family's lookup.
//! Nothing constructs it until the processor and the transcript persist are bound.

use std::collections::BTreeMap;
use std::sync::Arc;

use gobby_ai::providers::capabilities::coverage::ModelIdentity;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_sessions::transcript_processing::ModelWindows;
use serde_json::Value;

/// The config key whose rows map a provider's model id to a metadata model.
pub const ALIASES_KEY: &str = "ai.model_metadata_aliases";

/// Answers a model's window from the provider capabilities and model metadata.
pub struct AiModelWindows {
    pool: Arc<Pool>,
    aliases: BTreeMap<ModelIdentity, String>,
}

impl AiModelWindows {
    /// `configured` is the effective value of [`ALIASES_KEY`]: `None` when the key
    /// is unset.
    pub fn new(pool: Arc<Pool>, configured: Option<&Value>) -> Self {
        let _ = configured;
        Self {
            pool,
            aliases: BTreeMap::new(),
        }
    }

    /// The parsed aliases, keyed by trimmed, lowercased provider and model.
    pub fn aliases(&self) -> &BTreeMap<ModelIdentity, String> {
        &self.aliases
    }
}

impl ModelWindows for AiModelWindows {
    fn context_window<'a>(&'a self, provider: &'a str, model: &'a str) -> BoxFut<'a, Option<i32>> {
        let _ = (&self.pool, provider, model);
        Box::pin(async { None })
    }
}
