//! Dormant collector contract; the concrete provider collectors are registered separately.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use gobby_core::route_family::BoxFut;
use serde::{Deserialize, Serialize};

pub mod agy;
pub mod claude;
pub mod codex;
pub mod droid;
pub mod grok;

/// A declared source of model facts.
#[derive(Clone, Debug)]
pub struct SourceSpec {
    pub key: String,
    pub url: Option<String>,
    pub required: bool,
}

/// Model data published by a collector.
#[derive(Clone, Debug)]
pub struct CapabilityModel {
    pub id: String,
    pub display_name: String,
    pub aliases: Vec<String>,
    pub hidden: bool,
    pub is_default: bool,
    pub context_length: Option<i32>,
    pub max_output_tokens: Option<i32>,
    pub reasoning_known: bool,
    pub reasoning: Option<ReasoningSupport>,
    pub efforts: Option<Vec<String>>,
    pub default_effort: Option<String>,
    pub latency_class: Option<String>,
    pub input_modalities: Option<Vec<String>>,
    pub provenance: Option<BTreeMap<String, FactProvenance>>,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningSupport {
    Unknown,
    Unsupported,
    Known,
}

/// The source of one observed model fact.
#[derive(Clone, Debug, Serialize)]
pub struct FactProvenance {
    pub source_key: String,
    pub source_url: Option<String>,
    pub observed_at: String,
}

impl CapabilityModel {
    pub fn new(id: String, display_name: String) -> Self {
        Self {
            id,
            display_name,
            aliases: Vec::new(),
            hidden: false,
            is_default: false,
            context_length: None,
            max_output_tokens: None,
            reasoning_known: false,
            reasoning: None,
            efforts: None,
            default_effort: None,
            latency_class: None,
            input_modalities: None,
            provenance: None,
        }
    }
}

/// Typed source failure. The coordinator persists its fixed diagnostic, never an
/// arbitrary upstream message.
#[derive(Clone, Debug)]
pub struct CollectorFailure {
    pub source_key: Option<String>,
}

/// Model data and optional source failures from a successful collection.
pub struct CollectedModels {
    pub models: Vec<CapabilityModel>,
    pub failed_optional_sources: Vec<&'static str>,
    pub observed_at: Option<DateTime<Utc>>,
}

pub trait CapabilityCollector: Send + Sync {
    fn sources(&self) -> Vec<SourceSpec>;
    fn collect(&self) -> BoxFut<'_, Result<Vec<CapabilityModel>, CollectorFailure>>;

    fn collect_with_status(&self) -> BoxFut<'_, Result<CollectedModels, CollectorFailure>> {
        Box::pin(async {
            Ok(CollectedModels {
                models: self.collect().await?,
                failed_optional_sources: Vec::new(),
                observed_at: None,
            })
        })
    }
}

pub type CollectorRegistry = BTreeMap<String, Arc<dyn CapabilityCollector>>;

pub(super) fn valid_models(models: &[CapabilityModel]) -> bool {
    let mut ids = HashSet::new();
    !models.is_empty()
        && models.iter().all(|model| {
            !model.id.trim().is_empty()
                && !model.display_name.trim().is_empty()
                && ids.insert(&model.id)
                && model.context_length.is_none_or(|length| length > 0)
        })
}

pub(super) fn failed_sources<'a>(
    sources: &'a [SourceSpec],
    failure: &CollectorFailure,
) -> Vec<&'a SourceSpec> {
    if let Some(source) = sources
        .iter()
        .find(|source| failure.source_key.as_ref() == Some(&source.key))
    {
        return vec![source];
    }
    let required: Vec<_> = sources.iter().filter(|source| source.required).collect();
    if required.is_empty() {
        sources.iter().collect()
    } else {
        required
    }
}
