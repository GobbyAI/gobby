use std::fmt;

use gobby_core::postgres_pool::Pool;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use super::collectors::ReasoningSupport;

// The model and source rows must come from the same publication snapshot.
const READ: &str = "
    WITH models AS (
        SELECT canonical_model, display_name, aliases, available, hidden, is_default,
               max_output_tokens, reasoning, supported_efforts,
               default_effort, latency_class, input_modalities, supports_tools,
               generation, provenance
        FROM provider_model_capabilities WHERE provider = $1
    ), sources AS (
        SELECT source_key, source_url, required, state, attempts,
               last_attempt_at, last_success_at, generation,
               CASE WHEN last_error IS NOT NULL THEN 'Provider capability refresh failed' END
                   AS last_error
        FROM provider_capability_refresh_state WHERE provider = $1
    )
    SELECT GREATEST((SELECT MAX(generation) FROM models),
                    (SELECT MAX(generation) FROM sources)),
           COALESCE((SELECT jsonb_agg(to_jsonb(models) - 'generation'
                            ORDER BY is_default DESC, display_name, canonical_model)
                     FROM models WHERE $2 OR NOT hidden), '[]'::jsonb)::text,
           COALESCE((SELECT jsonb_agg(to_jsonb(sources) - 'generation' ORDER BY source_key)
                     FROM sources), '[]'::jsonb)::text";

/// Whether this inventory can establish that a model is absent.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CatalogAuthority {
    Authoritative,
    NonAuthoritative,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CatalogMatchKind {
    Canonical,
    Alias,
}

/// The persisted facts for one model. Availability is independent of a match.
#[derive(Debug, Deserialize)]
pub struct CatalogModel {
    pub canonical_model: String,
    pub available: bool,
    pub reasoning: ReasoningSupport,
    pub supported_efforts: Option<Vec<String>>,
    pub default_effort: Option<String>,
    aliases: Vec<String>,
}

#[derive(Debug)]
pub struct CatalogModelMatch<'a> {
    pub kind: CatalogMatchKind,
    pub model: &'a CatalogModel,
}

/// An inventory from one provider catalog generation.
#[derive(Debug)]
pub struct ProviderCatalog {
    pub generation: i64,
    pub authority: CatalogAuthority,
    models: Vec<CatalogModel>,
}

impl ProviderCatalog {
    /// Return the first exact canonical or alias match in persisted catalog order.
    pub fn find_model(&self, selector: &str) -> Option<CatalogModelMatch<'_>> {
        self.models.iter().find_map(|model| {
            let kind = if model.canonical_model == selector {
                CatalogMatchKind::Canonical
            } else if model.aliases.iter().any(|alias| alias == selector) {
                CatalogMatchKind::Alias
            } else {
                return None;
            };
            Some(CatalogModelMatch { kind, model })
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProviderCatalogReadError {
    Unavailable,
    InvalidSnapshot,
}

impl fmt::Display for ProviderCatalogReadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Unavailable => "provider catalog could not be read",
            Self::InvalidSnapshot => "provider catalog data is invalid",
        })
    }
}

impl std::error::Error for ProviderCatalogReadError {}

/// Read a fresh catalog. A provider without a snapshot has no inventory.
pub async fn read_provider_catalog(
    pool: &Pool,
    provider: &str,
) -> Result<Option<ProviderCatalog>, ProviderCatalogReadError> {
    let Some(snapshot) = read_catalog_snapshot(pool, provider, true).await? else {
        return Ok(None);
    };
    let sources = snapshot.sources;
    let authority = if sources.is_empty() || sources.iter().any(|source| source["state"] == "ok") {
        CatalogAuthority::Authoritative
    } else {
        CatalogAuthority::NonAuthoritative
    };
    Ok(Some(ProviderCatalog {
        generation: snapshot.generation,
        authority,
        models: snapshot.models,
    }))
}

pub(in crate::providers) struct CatalogSnapshot<Model> {
    pub generation: i64,
    pub models: Vec<Model>,
    pub sources: Vec<Value>,
}

// Visibility limits the projected rows. The generation still describes the full snapshot.
pub(in crate::providers) async fn read_catalog_snapshot<Model: DeserializeOwned>(
    pool: &Pool,
    provider: &str,
    include_hidden: bool,
) -> Result<Option<CatalogSnapshot<Model>>, ProviderCatalogReadError> {
    use ProviderCatalogReadError::{InvalidSnapshot, Unavailable};

    let client = pool.get().await.map_err(|_| Unavailable)?;
    let row = client
        .query_one(READ, &[&provider, &include_hidden])
        .await
        .map_err(|_| Unavailable)?;
    drop(client);
    let Some(generation) = row.try_get(0).map_err(|_| InvalidSnapshot)? else {
        return Ok(None);
    };
    let models = serde_json::from_str(row.try_get(1).map_err(|_| InvalidSnapshot)?)
        .map_err(|_| InvalidSnapshot)?;
    let sources = serde_json::from_str(row.try_get(2).map_err(|_| InvalidSnapshot)?)
        .map_err(|_| InvalidSnapshot)?;
    Ok(Some(CatalogSnapshot {
        generation,
        models,
        sources,
    }))
}
