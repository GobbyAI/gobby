//! Typed catalog facts for the dormant spawn resolver.

use gobby_ai::providers::capabilities::{
    CatalogMatchKind, ProviderCatalogReadError, ReasoningSupport,
};
use gobby_core::postgres_pool::Pool;

use crate::spawn_model_compatibility::TargetCatalogMatch;

#[derive(Debug)]
pub struct SpawnCatalogModel {
    pub kind: CatalogMatchKind,
    pub canonical_model: String,
    pub available: bool,
    pub reasoning: ReasoningSupport,
    pub supported_efforts: Option<Vec<String>>,
    pub default_effort: Option<String>,
}

#[derive(Debug)]
pub struct SpawnCatalogFacts<'a> {
    pub target: TargetCatalogMatch,
    pub matched_model: Option<SpawnCatalogModel>,
    pub serving_providers: Vec<&'a str>,
}

pub async fn read_spawn_catalog_facts<'a>(
    _pool: &Pool,
    _provider: &str,
    _selector: &str,
    _spawn_providers: &[&'a str],
) -> Result<SpawnCatalogFacts<'a>, ProviderCatalogReadError> {
    Ok(SpawnCatalogFacts {
        target: TargetCatalogMatch::Unknown,
        matched_model: None,
        serving_providers: Vec::new(),
    })
}
