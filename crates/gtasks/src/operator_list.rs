//! Dormant operator task reads.

use axum::http::StatusCode;
use gobby_core::admission::{Admission, Refusal};
use serde_json::Value;
use tokio_postgres::{Client, Error};

use crate::query::ListFilters;

pub fn authorize(_admission: &Admission) -> Result<(), Refusal> {
    Err(Refusal::new(StatusCode::UNAUTHORIZED, Some("missing_auth")))
}

pub struct Listing {
    pub rows: Vec<Value>,
    pub ancestors: Vec<Value>,
}

pub async fn list(
    _client: &mut Client,
    _filters: &ListFilters<'_>,
    _limit: usize,
    _include_ancestors: bool,
) -> Result<Listing, Error> {
    Ok(Listing {
        rows: Vec::new(),
        ancestors: Vec::new(),
    })
}

pub struct PrefixMatches {
    pub count: i64,
    pub matches: Vec<Value>,
}

pub async fn resolve_prefix(_client: &Client, _prefix: &str) -> Result<PrefixMatches, Error> {
    Ok(PrefixMatches {
        count: 0,
        matches: Vec::new(),
    })
}
