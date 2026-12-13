//! Codex catalog facts from an injected model list and optional context cache.

use std::collections::BTreeMap;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use gobby_core::route_family::BoxFut;
use serde_json::Value;

use super::{
    CapabilityCollector, CapabilityModel, CollectedModels, CollectorFailure, FactProvenance,
    ReasoningSupport, SourceSpec, valid_models,
};
use crate::host::TransportError;

const LIST: &str = "app-server-model-list";
const CACHE: &str = "models-cache";

type ListModels =
    Arc<dyn Fn(usize, bool) -> BoxFut<'static, Result<Vec<Value>, TransportError>> + Send + Sync>;
type ReadCache =
    Arc<dyn Fn() -> BoxFut<'static, Result<BTreeMap<String, i32>, TransportError>> + Send + Sync>;
type Clock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

pub struct CodexCollector {
    list: ListModels,
    cache: ReadCache,
    clock: Clock,
}

impl CodexCollector {
    pub fn new(list: ListModels, cache: ReadCache, clock: Clock) -> Self {
        Self { list, cache, clock }
    }
}

impl CapabilityCollector for CodexCollector {
    fn sources(&self) -> Vec<SourceSpec> {
        vec![
            SourceSpec {
                key: LIST.into(),
                url: None,
                required: true,
            },
            SourceSpec {
                key: CACHE.into(),
                url: None,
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
            let raw_models = (self.list)(100, true).await.map_err(|_| list_failure())?;
            if raw_models.is_empty() {
                return Err(list_failure());
            }
            let (cache, failed_optional_sources) = match (self.cache)().await {
                Ok(cache) => (cache, Vec::new()),
                Err(_) => (BTreeMap::new(), vec![CACHE]),
            };
            let provenance_time = observed_at.to_rfc3339();
            let models = raw_models
                .iter()
                .map(|raw| parse_model(raw, &cache, &provenance_time))
                .collect::<Result<Vec<_>, _>>()?;
            if !valid_models(&models) {
                return Err(list_failure());
            }
            Ok(CollectedModels {
                models,
                failed_optional_sources,
                observed_at: Some(observed_at),
            })
        })
    }
}

fn list_failure() -> CollectorFailure {
    CollectorFailure {
        source_key: Some(LIST.into()),
    }
}

fn parse_model(
    raw: &Value,
    cache: &BTreeMap<String, i32>,
    observed_at: &str,
) -> Result<CapabilityModel, CollectorFailure> {
    let id = first(raw, &["model", "id", "slug"])
        .ok_or_else(list_failure)
        .and_then(normalized)?;
    let label = first(raw, &["displayName", "display_name"])
        .ok_or_else(list_failure)
        .and_then(normalized)?;
    let mut model = CapabilityModel::new(id.into(), label.into());
    for key in ["id", "slug"] {
        if let Some(alias) = first(raw, &[key]).map(normalized).transpose()?
            && alias != id
            && !model.aliases.iter().any(|existing| existing == alias)
        {
            model.aliases.push(alias.into());
        }
    }
    model.hidden = flag(raw, &["hidden"])?;
    model.is_default = flag(raw, &["isDefault", "is_default"])?;

    let context = first(
        raw,
        &[
            "contextWindow",
            "context_window",
            "contextLength",
            "context_length",
        ],
    )
    .or_else(|| first(raw, &["maxContextWindow", "max_context_window"]));
    let context_source = if let Some(value) = context {
        model.context_length = Some(
            value
                .as_i64()
                .and_then(|value| i32::try_from(value).ok())
                .filter(|value| *value > 0)
                .ok_or_else(list_failure)?,
        );
        LIST
    } else {
        model.context_length = cache.get(id).copied();
        CACHE
    };

    model.efforts = efforts(raw)?;
    model.default_effort = first(
        raw,
        &[
            "defaultReasoningEffort",
            "defaultReasoningMode",
            "default_reasoning_level",
        ],
    )
    .map(normalized)
    .transpose()?
    .map(str::to_owned);
    model.reasoning = Some(match (model.efforts.as_deref(), &model.default_effort) {
        (_, Some(_)) => ReasoningSupport::Known,
        (Some([]), None) => ReasoningSupport::Unsupported,
        (Some(_), None) => ReasoningSupport::Known,
        (None, None) => ReasoningSupport::Unknown,
    });
    model.input_modalities = first(raw, &["inputModalities", "input_modalities"])
        .map(|value| {
            value
                .as_array()
                .ok_or_else(list_failure)?
                .iter()
                .map(|item| normalized(item).map(str::to_owned))
                .collect::<Result<Vec<_>, _>>()
        })
        .transpose()?;

    let mut facts = [
        "canonical_model",
        "display_name",
        "aliases",
        "available",
        "hidden",
        "is_default",
        "reasoning",
    ]
    .into_iter()
    .map(|field| (field.into(), provenance(LIST, observed_at)))
    .collect::<BTreeMap<_, _>>();
    for (field, present) in [
        ("supported_efforts", model.efforts.is_some()),
        ("default_effort", model.default_effort.is_some()),
        ("input_modalities", model.input_modalities.is_some()),
    ] {
        if present {
            facts.insert(field.into(), provenance(LIST, observed_at));
        }
    }
    if model.context_length.is_some() {
        facts.insert(
            "context_length".into(),
            provenance(context_source, observed_at),
        );
    }
    model.provenance = Some(facts);
    Ok(model)
}

fn efforts(raw: &Value) -> Result<Option<Vec<String>>, CollectorFailure> {
    let Some(value) = first(
        raw,
        &[
            "supportedReasoningEfforts",
            "supported_reasoning_levels",
            "reasoningEfforts",
        ],
    ) else {
        return Ok(None);
    };
    let mut efforts = Vec::new();
    for item in value.as_array().ok_or_else(list_failure)? {
        let value = if item.is_object() {
            first(item, &["reasoningEffort", "reasoning_effort", "effort"])
                .ok_or_else(list_failure)?
        } else {
            item
        };
        let effort = normalized(value)?;
        if !efforts.iter().any(|existing| existing == effort) {
            efforts.push(effort.into());
        }
    }
    Ok(Some(efforts))
}

fn first<'a>(raw: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    keys.iter()
        .find_map(|key| raw.get(*key))
        .filter(|value| !value.is_null())
}

fn normalized(value: &Value) -> Result<&str, CollectorFailure> {
    value
        .as_str()
        .filter(|value| !value.is_empty() && value.trim() == *value)
        .ok_or_else(list_failure)
}

fn flag(raw: &Value, keys: &[&str]) -> Result<bool, CollectorFailure> {
    first(raw, keys).map_or(Ok(false), |value| value.as_bool().ok_or_else(list_failure))
}

fn provenance(source: &str, observed_at: &str) -> FactProvenance {
    FactProvenance {
        source_key: source.into(),
        source_url: None,
        observed_at: observed_at.into(),
    }
}
