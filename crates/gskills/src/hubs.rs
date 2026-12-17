//! Dormant search aggregation for caller-supplied skill hubs.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    future::Future,
    num::NonZeroUsize,
};

use gobby_core::domain_error::DomainError;
use tokio::task::JoinSet;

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

/// Public hub metadata and an auth-status projection without credential values.
pub struct HubSummary {
    pub name: String,
    pub kind: String,
    pub base_url: Option<String>,
    pub repo: Option<String>,
    pub auth_key_name: Option<String>,
    pub auth_configured: bool,
}

/// Public metadata returned by a hub search provider.
pub struct HubSkill {
    pub slug: String,
    pub display_name: String,
    pub description: String,
    pub version: Option<String>,
    pub score: Option<f64>,
}

/// Hub reads supplied by an explicitly selected composition.
pub struct HubReads;

impl HubReads {
    pub fn new<Search, SearchFuture>(
        _hubs: Vec<HubSummary>,
        _concurrency: NonZeroUsize,
        _search: Search,
    ) -> Self
    where
        Search: Fn(String, String, i64) -> SearchFuture + Send + Sync + 'static,
        SearchFuture: Future<Output = Result<Vec<HubSkill>, DomainError>> + Send + 'static,
    {
        Self
    }
}

/// Search the configured hubs through an injected provider operation.
///
/// Runs at most `concurrency` searches at once and returns results in selection
/// order. Dropping the search aborts the outstanding provider tasks.
pub async fn search_hubs<T, Search, SearchFuture>(
    configured: &[String],
    selected: Option<&[String]>,
    query: &str,
    limit: usize,
    concurrency: NonZeroUsize,
    search: Search,
) -> HubSearchResults<T>
where
    T: Send + 'static,
    Search: Fn(String, String, usize) -> SearchFuture,
    SearchFuture: Future<Output = Result<Vec<T>, DomainError>> + Send + 'static,
{
    let selected = selected
        .filter(|names| !names.is_empty())
        .unwrap_or(configured);
    let configured: HashSet<_> = configured.iter().collect();
    let mut pending = selected.iter().enumerate();
    let mut tasks = JoinSet::new();
    let mut positions = HashMap::new();
    let mut errors = BTreeMap::new();
    let mut successes = BTreeMap::new();

    loop {
        while tasks.len() < concurrency.get() {
            let Some((position, hub)) = pending.next() else {
                break;
            };
            if configured.contains(hub) {
                let task = tasks.spawn(search(hub.clone(), query.to_owned(), limit));
                positions.insert(task.id(), position);
            } else {
                errors.insert(hub.clone(), HubSearchError::UnknownHub);
            }
        }

        let Some(completed) = tasks.join_next_with_id().await else {
            break;
        };
        let (id, items) = match completed {
            Ok((id, result)) => (id, result.ok()),
            Err(error) => (error.id(), None),
        };
        let position = positions
            .remove(&id)
            .expect("every spawned hub search has a selection position");
        if let Some(items) = items {
            successes.insert(position, items);
        } else {
            errors.insert(selected[position].clone(), HubSearchError::SearchFailed);
        }
    }

    let results = successes
        .into_iter()
        .flat_map(|(position, items)| {
            let hub = &selected[position];
            items.into_iter().map(move |item| (hub.clone(), item))
        })
        .collect();
    HubSearchResults { results, errors }
}
