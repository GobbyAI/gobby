use std::collections::HashSet;

use icu_casemap::CaseMapper;

use super::keyword::{Stats, TableSpec};
use super::sanitize_pg_search_query;

/// In-memory fallback for a caller's fitted document subset.
#[derive(Default)]
pub struct FittedIndex {
    items: Option<Vec<(String, HashSet<String>)>>,
    needs_refit: bool,
}

impl FittedIndex {
    pub fn fit(&mut self, items: &[(&str, &str)]) {
        self.items = Some(
            items
                .iter()
                .map(|(id, text)| ((*id).into(), terms(text)))
                .collect(),
        );
        self.needs_refit = false;
    }

    pub fn search(&self, query: &str, limit: usize) -> Vec<(String, f64)> {
        let query = terms(query);
        if query.is_empty() {
            return Vec::new();
        }
        let mut results = self
            .items
            .as_deref()
            .unwrap_or_default()
            .iter()
            .filter_map(|(id, content)| {
                let matches = query.intersection(content).count();
                (matches > 0).then_some((id, matches))
            })
            .collect::<Vec<_>>();
        results.sort_by(|(left, a), (right, b)| b.cmp(a).then_with(|| left.cmp(right)));
        results
            .into_iter()
            .take(limit)
            .map(|(id, matches)| (id.clone(), matches as f64 / query.len() as f64))
            .collect()
    }

    pub fn mark_update(&mut self) {
        self.needs_refit = true;
    }

    pub fn needs_refit(&self) -> bool {
        self.needs_refit
    }

    pub fn len(&self) -> usize {
        self.items.as_ref().map_or(0, Vec::len)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn stats(&self, table: &TableSpec) -> Stats {
        Stats {
            backend_type: "pg_search_bm25",
            table: table.name,
            document_count: self.len() as i64,
            fitted: self.items.is_some(),
        }
    }

    #[cfg(feature = "postgres-pool")]
    pub async fn search_async(
        &self,
        client: &mut tokio_postgres::Client,
        table: &TableSpec,
        query: &str,
        limit: usize,
    ) -> Vec<(String, f64)> {
        let ids = self
            .items
            .as_deref()
            .unwrap_or_default()
            .iter()
            .map(|(id, _)| id.as_str())
            .collect::<Vec<_>>();
        let limit_sql = i64::try_from(limit).unwrap_or(i64::MAX);
        match super::keyword::search_async(client, table, query, limit_sql, &[], Some(&ids)).await {
            Ok(hits) => hits,
            Err(_) => self.search(query, limit),
        }
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }
}

fn terms(text: &str) -> HashSet<String> {
    sanitize_pg_search_query(&CaseMapper::new().fold_string(text))
        .split_whitespace()
        .map(str::to_owned)
        .collect()
}
