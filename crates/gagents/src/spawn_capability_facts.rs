//! Typed catalog facts for the dormant spawn resolver.

use gobby_ai::providers::capabilities::{
    CatalogAuthority, CatalogMatchKind, ProviderCatalogReadError, ReasoningSupport,
    read_provider_catalog,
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

/// Read facts for an exact selector and consult the supplied peers only on a target miss.
pub async fn read_spawn_catalog_facts<'a>(
    pool: &Pool,
    provider: &str,
    selector: &str,
    spawn_providers: &[&'a str],
) -> Result<SpawnCatalogFacts<'a>, ProviderCatalogReadError> {
    let catalog = read_provider_catalog(pool, provider).await?;
    if let Some(found) = catalog
        .as_ref()
        .and_then(|catalog| catalog.find_model(selector))
    {
        let model = found.model;
        return Ok(SpawnCatalogFacts {
            target: TargetCatalogMatch::Served,
            matched_model: Some(SpawnCatalogModel {
                kind: found.kind,
                canonical_model: model.canonical_model.clone(),
                available: model.available,
                reasoning: model.reasoning,
                supported_efforts: model.supported_efforts.clone(),
                default_effort: model.default_effort.clone(),
            }),
            serving_providers: Vec::new(),
        });
    }

    let target = match catalog {
        Some(catalog) if catalog.authority == CatalogAuthority::Authoritative => {
            TargetCatalogMatch::AuthoritativeMiss
        }
        _ => TargetCatalogMatch::Unknown,
    };
    let mut serving_providers = Vec::new();
    for peer in spawn_providers
        .iter()
        .copied()
        .filter(|peer| *peer != provider)
    {
        if read_provider_catalog(pool, peer)
            .await?
            .is_some_and(|catalog| catalog.find_model(selector).is_some())
        {
            serving_providers.push(peer);
        }
    }

    Ok(SpawnCatalogFacts {
        target,
        matched_model: None,
        serving_providers,
    })
}
