//! Dormant collector contract; the concrete provider collectors are registered separately.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use gobby_core::route_family::BoxFut;
use serde::Serialize;

pub mod agy;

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
    pub context_length: Option<i32>,
    pub efforts: Option<Vec<String>>,
    pub default_effort: Option<String>,
    pub provenance: Option<BTreeMap<String, FactProvenance>>,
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
            context_length: None,
            efforts: None,
            default_effort: None,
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

pub trait CapabilityCollector: Send + Sync {
    fn sources(&self) -> Vec<SourceSpec>;
    fn collect(&self) -> BoxFut<'_, Result<Vec<CapabilityModel>, CollectorFailure>>;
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
