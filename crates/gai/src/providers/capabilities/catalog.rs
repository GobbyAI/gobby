use std::fmt;

use gobby_core::postgres_pool::Pool;

use super::collectors::ReasoningSupport;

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
#[derive(Debug)]
pub struct CatalogModel {
    pub canonical_model: String,
    pub available: bool,
    pub reasoning: ReasoningSupport,
    pub supported_efforts: Option<Vec<String>>,
    pub default_effort: Option<String>,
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
}

impl ProviderCatalog {
    /// Return the first exact canonical or alias match in persisted catalog order.
    pub fn find_model(&self, _selector: &str) -> Option<CatalogModelMatch<'_>> {
        None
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
    _pool: &Pool,
    _provider: &str,
) -> Result<Option<ProviderCatalog>, ProviderCatalogReadError> {
    Ok(None)
}
