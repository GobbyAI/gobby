//! Dormant search aggregation for caller-supplied skill hubs.

use std::{collections::BTreeMap, future::Future, num::NonZeroUsize};

use gobby_core::domain_error::DomainError;

#[derive(Debug, PartialEq, Eq)]
pub enum HubSearchError {
    UnknownHub,
    SearchFailed,
}

/// Ordered results with their source hub and independent per-hub failures.
#[derive(Debug, PartialEq, Eq)]
pub struct HubSearchResults<T> {
    pub results: Vec<(String, T)>,
    pub errors: BTreeMap<String, HubSearchError>,
}

/// Search the configured hubs through an injected provider operation.
pub async fn search_hubs<T, Search, SearchFuture>(
    _configured: &[String],
    _selected: Option<&[String]>,
    _query: &str,
    _limit: usize,
    _concurrency: NonZeroUsize,
    _search: Search,
) -> HubSearchResults<T>
where
    T: Send + 'static,
    Search: Fn(String, String, usize) -> SearchFuture,
    SearchFuture: Future<Output = Result<Vec<T>, DomainError>> + Send + 'static,
{
    HubSearchResults {
        results: Vec::new(),
        errors: BTreeMap::new(),
    }
}
