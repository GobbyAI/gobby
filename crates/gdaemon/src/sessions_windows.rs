//! Dormant binder from the Sessions model-window seam to the AI family's lookup.
//! Nothing constructs it until the processor and the transcript persist are bound.

use std::collections::BTreeMap;
use std::sync::Arc;

use gobby_ai::providers::capabilities::coverage::ModelIdentity;
use gobby_ai::providers::capabilities::resolve_context_window;
use gobby_core::casefold::casefold;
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
    /// is unset. As in Python, an unset key or a value that does not validate takes
    /// the contract's defaults, and an explicit null or empty list keeps no aliases.
    pub fn new(pool: Arc<Pool>, configured: Option<&Value>) -> Self {
        let parsed = match configured {
            None => None,
            Some(Value::Null) => Some(BTreeMap::new()),
            Some(value) => parse_aliases(value),
        };
        let aliases = parsed
            .or_else(|| gobby_core::config::exact_key_default(ALIASES_KEY).and_then(parse_aliases))
            .unwrap_or_default();
        Self { pool, aliases }
    }

    /// The parsed aliases, keyed by trimmed, casefolded provider and model.
    pub fn aliases(&self) -> &BTreeMap<ModelIdentity, String> {
        &self.aliases
    }
}

impl ModelWindows for AiModelWindows {
    fn context_window<'a>(&'a self, provider: &'a str, model: &'a str) -> BoxFut<'a, Option<i32>> {
        Box::pin(resolve_context_window(
            &self.pool,
            &self.aliases,
            provider,
            model,
        ))
    }
}

/// Python's `ModelMetadataAlias` list: each row holds exactly the three fields, the
/// source fields trimmed and casefolded and the target trimmed, none blank, and no
/// source repeated. Any other value is `None`.
fn parse_aliases(value: &Value) -> Option<BTreeMap<ModelIdentity, String>> {
    let mut aliases = BTreeMap::new();
    for row in value.as_array()? {
        let row = row.as_object()?;
        if row.len() != 3 {
            return None;
        }
        let field = |name: &str| {
            let text = row.get(name)?.as_str()?.trim();
            (!text.is_empty()).then_some(text)
        };
        let provider = casefold(field("provider")?);
        let model = casefold(field("provider_model_id")?);
        let target = field("openrouter_model_id")?.to_owned();
        if aliases.insert((provider, model), target).is_some() {
            return None;
        }
    }
    Some(aliases)
}
