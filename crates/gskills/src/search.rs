//! Scoped skill search and optional embedding fallback.

use gobby_core::domain_error::DomainError;
use uuid::Uuid;

use crate::registry::Registry;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchMode {
    Keyword,
    EmbeddingPreferred,
}

#[derive(Debug)]
pub struct SearchQuery<'a> {
    pub query: &'a str,
    pub top_k: usize,
    pub mode: SearchMode,
    pub include_internal: bool,
    pub category: Option<&'a str>,
    pub tags_any: Option<&'a [&'a str]>,
    pub tags_all: Option<&'a [&'a str]>,
    pub allowed_names: Option<&'a [&'a str]>,
}

#[derive(Debug, PartialEq)]
pub struct SearchHit {
    pub skill_id: Uuid,
    pub skill_name: String,
    pub score: f64,
}

impl Registry {
    pub async fn search(
        &self,
        _project: Option<Uuid>,
        _query: SearchQuery<'_>,
    ) -> Result<Vec<SearchHit>, DomainError> {
        Ok(Vec::new())
    }
}
