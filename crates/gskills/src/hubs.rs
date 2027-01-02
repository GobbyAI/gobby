//! Dormant search aggregation for caller-supplied skill hubs.

pub mod claude_plugins;
pub mod clawdhub;
#[cfg(test)]
mod client_parity;
pub mod github_collection;
pub mod github_topic;
pub mod skillsmp;
mod support;

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    future::Future,
    num::NonZeroUsize,
    path::{Path, PathBuf},
    time::Duration,
};

use axum::http::Uri;
use gobby_core::domain_error::DomainError;
use gobby_core::route_family::BoxFut;
use serde_json::{Value, json};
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

/// One configured hub with its credential already resolved from the secret store.
/// It has no `Debug`, so the credential cannot reach a log line through formatting.
pub struct HubConfig {
    pub name: String,
    pub base_url: Option<String>,
    pub repo: Option<String>,
    pub branch: Option<String>,
    pub path: Option<String>,
    pub topic: String,
    pub cache_ttl: Duration,
    pub auth_token: Option<String>,
}

/// A skill that a hub wrote below the directory its caller supplied.
#[derive(Debug, PartialEq, Eq)]
pub struct HubDownload {
    pub slug: String,
    /// The directory that holds the skill's `SKILL.md`.
    pub path: PathBuf,
    pub version: Option<String>,
    /// The pinned origin of a discovered skill, which the installer stores.
    pub provenance: Option<BTreeMap<String, String>>,
}

/// The client of one configured hub.
///
/// An error's message is the text shown to the caller, so it never holds the credential.
pub trait HubProvider: Send + Sync {
    fn search<'a>(
        &'a self,
        query: &'a str,
        limit: i64,
    ) -> BoxFut<'a, Result<Vec<HubSkill>, DomainError>>;

    /// Write the skill below `target`, an existing empty directory that the caller owns
    /// and removes on every outcome, including a dropped download.
    fn download<'a>(
        &'a self,
        slug: &'a str,
        version: Option<&'a str>,
        target: &'a Path,
    ) -> BoxFut<'a, Result<HubDownload, DomainError>>;
}

/// Hub reads supplied by an explicitly selected composition.
pub struct HubReads {
    hubs: Vec<HubSummary>,
    concurrency: NonZeroUsize,
    search: Box<ProviderSearch>,
}

type ProviderSearch = dyn Fn(String, String, i64) -> BoxFut<'static, Result<Vec<HubSkill>, DomainError>>
    + Send
    + Sync;

impl HubReads {
    pub fn new<Search, SearchFuture>(
        hubs: Vec<HubSummary>,
        concurrency: NonZeroUsize,
        search: Search,
    ) -> Self
    where
        Search: Fn(String, String, i64) -> SearchFuture + Send + Sync + 'static,
        SearchFuture: Future<Output = Result<Vec<HubSkill>, DomainError>> + Send + 'static,
    {
        Self {
            hubs,
            concurrency,
            search: Box::new(move |hub, query, limit| Box::pin(search(hub, query, limit))),
        }
    }

    pub(crate) fn list(&self, include_repo: bool) -> Vec<Value> {
        self.hubs
            .iter()
            .map(|hub| {
                let auth_required = hub.auth_key_name.is_some();
                let mut entry = json!({
                    "name": hub.name,
                    "type": hub.kind,
                    "base_url": hub.base_url.as_deref().filter(|url| public_base_url(url)),
                    "auth_required": auth_required,
                    "auth_configured": !auth_required || hub.auth_configured,
                });
                if let Some(key_name) = &hub.auth_key_name {
                    entry["auth_key_name"] = json!(key_name);
                }
                if include_repo {
                    entry["repo"] = json!(hub.repo);
                }
                entry
            })
            .collect()
    }

    pub(crate) async fn search(&self, query: &str, hub: Option<String>, limit: i64) -> Value {
        let names: Vec<_> = self.hubs.iter().map(|hub| hub.name.clone()).collect();
        let selected = hub.filter(|name| !name.is_empty()).map(|name| [name]);
        let selection = selected.as_ref().map(|names| names.as_slice());
        let matches = search_hubs(
            &names,
            selection,
            query,
            limit,
            self.concurrency,
            &self.search,
        )
        .await;
        let results: Vec<_> = matches
            .results
            .into_iter()
            .map(|(hub, skill)| {
                json!({
                    "slug": skill.slug,
                    "display_name": skill.display_name,
                    "description": skill.description,
                    "hub_name": hub,
                    "version": skill.version,
                    "score": skill.score,
                })
            })
            .collect();
        let errors: BTreeMap<_, _> = matches
            .errors
            .into_iter()
            .map(|(hub, error)| {
                let message = match error {
                    HubSearchError::UnknownHub => format!("Unknown hub: {hub}"),
                    HubSearchError::SearchFailed => "Hub search failed".to_owned(),
                };
                (hub, message)
            })
            .collect();
        json!({"results": results, "count": results.len(), "hub_errors": errors})
    }
}

fn public_base_url(url: &str) -> bool {
    if url.contains(['?', '#']) {
        return false;
    }
    let Ok(uri) = url.parse::<Uri>() else {
        return false;
    };
    matches!(uri.scheme_str(), Some("http" | "https"))
        && uri
            .authority()
            .is_some_and(|authority| !authority.as_str().contains('@'))
}

/// Search the configured hubs through an injected provider operation.
///
/// Runs at most `concurrency` searches at once and returns results in selection
/// order. Dropping the search aborts the outstanding provider tasks.
pub async fn search_hubs<T, Search, SearchFuture>(
    configured: &[String],
    selected: Option<&[String]>,
    query: &str,
    limit: i64,
    concurrency: NonZeroUsize,
    search: Search,
) -> HubSearchResults<T>
where
    T: Send + 'static,
    Search: Fn(String, String, i64) -> SearchFuture,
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
