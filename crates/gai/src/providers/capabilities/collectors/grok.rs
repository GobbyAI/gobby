//! Grok catalog facts from an injected ACP session and optional model cache.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use gobby_core::route_family::BoxFut;
use serde_json::Value;

use super::{
    CapabilityCollector, CapabilityModel, CollectedModels, CollectorFailure, FactProvenance,
    ReasoningSupport, SourceSpec, valid_models,
};
use crate::host::TransportError;

const DISCOVERY: &str = "local-model-discovery";
const CACHE: &str = "models-cache";
const EFFORT_DOCS: &str = "xai-reasoning-docs";
const EFFORT_URL: &str = "https://docs.x.ai/developers/model-capabilities/text/reasoning";

type Fetch<T> = Arc<dyn Fn() -> BoxFut<'static, Result<T, TransportError>> + Send + Sync>;
type Stop = Arc<dyn Fn() -> BoxFut<'static, ()> + Send + Sync>;
type Clock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

/// Collects one session's model list per refresh and merges optional cached facts.
pub struct GrokCollector {
    create_session: Fetch<Value>,
    stop: Stop,
    cache: Fetch<Vec<Value>>,
    clock: Clock,
}

impl GrokCollector {
    pub fn new(
        create_session: Fetch<Value>,
        stop: Stop,
        cache: Fetch<Vec<Value>>,
        clock: Clock,
    ) -> Self {
        Self {
            create_session,
            stop,
            cache,
            clock,
        }
    }
}

impl CapabilityCollector for GrokCollector {
    fn sources(&self) -> Vec<SourceSpec> {
        vec![
            SourceSpec {
                key: DISCOVERY.into(),
                url: None,
                required: true,
            },
            SourceSpec {
                key: CACHE.into(),
                url: None,
                required: false,
            },
            SourceSpec {
                key: EFFORT_DOCS.into(),
                url: Some(EFFORT_URL.into()),
                required: false,
            },
        ]
    }

    fn collect(&self) -> BoxFut<'_, Result<Vec<CapabilityModel>, CollectorFailure>> {
        Box::pin(async { Ok(self.collect_with_status().await?.models) })
    }

    fn collect_with_status(&self) -> BoxFut<'_, Result<CollectedModels, CollectorFailure>> {
        Box::pin(async {
            let observed_at = (self.clock)();
            let session = (self.create_session)().await;
            (self.stop)().await;
            let session = session.map_err(|_| discovery_failure())?;
            let mut models = session_models(&session);
            if models.is_empty() {
                return Err(discovery_failure());
            }
            let (cache, failed_optional_sources) = match (self.cache)().await {
                Ok(entries) => (entries, Vec::new()),
                Err(_) => (Vec::new(), vec![CACHE]),
            };
            let cache_windows = merge_cache(&mut models, &cache);
            let provenance_time = observed_at.to_rfc3339();
            for model in &mut models {
                let cached_context = cache_windows.get(model.id.as_str()).copied();
                annotate(model, cached_context, &provenance_time);
            }
            if !valid_models(&models) {
                return Err(discovery_failure());
            }
            Ok(CollectedModels {
                models,
                failed_optional_sources,
                observed_at: Some(observed_at),
            })
        })
    }
}

fn discovery_failure() -> CollectorFailure {
    CollectorFailure {
        source_key: Some(DISCOVERY.into()),
    }
}

fn session_models(session: &Value) -> Vec<CapabilityModel> {
    let entries = session
        .pointer("/models/availableModels")
        .filter(|value| is_truthy(value))
        .or_else(|| session.pointer("/_meta/modelState/availableModels"))
        .and_then(Value::as_array);
    entries
        .into_iter()
        .flatten()
        .filter_map(|raw| {
            let id = model_id(raw)?;
            let id = id.trim();
            if id.is_empty() {
                return None;
            }
            let label = present_string(raw, &["name", "label"]).unwrap_or(id);
            let mut model = CapabilityModel::new(id.into(), label.into());
            let meta = &raw["_meta"];
            model.context_length = positive_length(&meta["totalContextTokens"])
                .or_else(|| positive_length(&meta["context_length"]));
            Some(model)
        })
        .collect()
}

fn model_id(raw: &Value) -> Option<Cow<'_, str>> {
    let value = ["modelId", "id", "model"]
        .into_iter()
        .filter_map(|key| raw.get(key))
        .find(|value| is_truthy(value))?;
    match value {
        Value::String(id) => Some(Cow::Borrowed(id)),
        Value::Number(id) => Some(Cow::Owned(id.to_string())),
        Value::Bool(true) => Some(Cow::Borrowed("True")),
        _ => None,
    }
}

fn is_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64() != Some(0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
    }
}

fn merge_cache<'a>(
    models: &mut Vec<CapabilityModel>,
    entries: &'a [Value],
) -> BTreeMap<&'a str, i32> {
    let mut seen: HashSet<_> = models.iter().map(|model| model.id.clone()).collect();
    let mut windows = BTreeMap::new();
    for entry in entries {
        let Some(id) = present_string(entry, &["value"]) else {
            continue;
        };
        if let Some(length) = positive_length(&entry["context_length"]) {
            windows.insert(id, length);
        }
        if seen.insert(id.to_owned()) {
            let label = present_string(entry, &["label"]).unwrap_or(id);
            models.push(CapabilityModel::new(id.into(), label.into()));
        }
    }
    windows
}

fn present_string<'a>(raw: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .filter_map(|key| raw.get(*key).and_then(Value::as_str))
        .find(|value| !value.is_empty())
}

fn positive_length(value: &Value) -> Option<i32> {
    value
        .as_i64()
        .and_then(|length| i32::try_from(length).ok())
        .filter(|length| *length > 0)
}

fn annotate(model: &mut CapabilityModel, cached_context: Option<i32>, observed_at: &str) {
    let mut facts: BTreeMap<_, _> = [
        "canonical_model",
        "display_name",
        "aliases",
        "available",
        "hidden",
        "is_default",
        "reasoning",
    ]
    .into_iter()
    .map(|field| (field.into(), provenance(DISCOVERY, None, observed_at)))
    .collect();
    if model.context_length.is_some() {
        facts.insert(
            "context_length".into(),
            provenance(DISCOVERY, None, observed_at),
        );
    } else if let Some(length) = cached_context {
        model.context_length = Some(length);
        facts.insert(
            "context_length".into(),
            provenance(CACHE, None, observed_at),
        );
    }
    model.reasoning = Some(ReasoningSupport::Unknown);
    if let Some(efforts) = documented_efforts(&model.id) {
        model.reasoning = Some(ReasoningSupport::Known);
        model.efforts = Some(efforts.iter().map(|effort| (*effort).into()).collect());
        model.default_effort = Some("high".into());
        for field in ["reasoning", "supported_efforts", "default_effort"] {
            facts.insert(
                field.into(),
                provenance(EFFORT_DOCS, Some(EFFORT_URL), observed_at),
            );
        }
    }
    model.provenance = Some(facts);
}

fn documented_efforts(id: &str) -> Option<&'static [&'static str]> {
    // Python uses the xAI reasoning docs when the ACP model list omits effort.
    const EFFORTS: &[(&str, &[&str])] = &[
        ("grok-4.7", &["low", "medium", "high", "xhigh"]),
        ("grok-4.6", &["low", "medium", "high", "xhigh"]),
        ("grok-4.5", &["low", "medium", "high"]),
    ];
    EFFORTS.iter().find_map(|&(prefix, efforts)| {
        let matches = id
            .strip_prefix(prefix)
            .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with('-'));
        matches.then_some(efforts)
    })
}

fn provenance(source: &str, url: Option<&str>, observed_at: &str) -> FactProvenance {
    FactProvenance {
        source_key: source.into(),
        source_url: url.map(str::to_owned),
        observed_at: observed_at.into(),
    }
}
