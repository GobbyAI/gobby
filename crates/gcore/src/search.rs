//! Generic search result and rank-fusion primitives.
//!
//! This module is available with the `search` feature. Domain-specific query
//! behavior stays with the consuming crate.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// RRF constant — matches Python RRF_K in code_index/searcher.py.
const RRF_K: f64 = 60.0;

pub mod keyword {
    #[derive(Clone, Copy)]
    pub struct TableSpec {
        pub name: &'static str,
        pub aliases: &'static [&'static str],
        pub columns: &'static [&'static str],
        pub tie_break: &'static [&'static str],
        pub active_column: Option<&'static str>,
    }

    pub enum Filter<'a> {
        Equals(&'static str, &'a str),
        IsTrue(&'static str),
        IsFalse(&'static str),
        Any(&'a [Filter<'a>]),
    }

    #[derive(Debug, PartialEq, Eq)]
    pub enum Bind {
        Text(String),
        Limit(i64),
    }

    #[derive(Debug, PartialEq, Eq)]
    pub struct Statement {
        pub sql: String,
        pub params: Vec<Bind>,
    }

    pub fn render(
        _table: &TableSpec,
        _query: &str,
        _limit: i64,
        _filters: &[Filter<'_>],
        _allowed_ids: Option<&[&str]>,
    ) -> Option<Statement> {
        None
    }

    pub fn table_for_alias<'a>(_specs: &'a [TableSpec], _alias: &str) -> Option<&'a TableSpec> {
        None
    }

    pub fn normalize_scores(_scores: &[f64]) -> Vec<f64> {
        Vec::new()
    }

    #[derive(Default)]
    pub struct FittedIndex;

    impl FittedIndex {
        pub fn fit(&mut self, _items: &[(&str, &str)]) {}

        pub fn search(&self, _query: &str, _limit: usize) -> Vec<(String, f64)> {
            Vec::new()
        }

        pub fn mark_update(&mut self) {}

        pub fn needs_refit(&self) -> bool {
            false
        }

        pub fn len(&self) -> usize {
            0
        }

        pub fn is_empty(&self) -> bool {
            true
        }
    }
}

/// BM25 score function installed by pg_search/PostgresML.
pub const BM25_SCORE_FUNCTION: &str = "pdb.score";

/// Regprocedure signature required by runtime schema validation.
pub const BM25_SCORE_REGPROCEDURE: &str = "pdb.score(anyelement)";

/// SQL row identifier trusted by the caller to be static query text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustedRowId(String);

impl TrustedRowId {
    /// Construct a trusted row identifier without validating SQL syntax.
    ///
    /// # Safety
    ///
    /// `row_id` is interpolated into SQL. Callers must pass static, trusted
    /// table aliases or schema-qualified columns, never user-controlled text.
    pub unsafe fn new_unchecked(row_id: &str) -> Self {
        Self(row_id.to_string())
    }

    fn as_str(&self) -> &str {
        &self.0
    }
}

/// Render a BM25 score expression for a table row identifier.
pub fn bm25_score_expr(row_id: &TrustedRowId) -> String {
    format!("{}({})", BM25_SCORE_FUNCTION, row_id.as_str())
}

/// A search result from any source, with opaque identity and metadata.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchResult {
    /// Opaque identifier (symbol UUID, doc UUID, chunk ID, etc.).
    pub id: String,
    /// Combined score after fusion.
    pub score: f64,
    /// Which sources contributed this result.
    pub sources: Vec<String>,
    /// Source-level explanations for debugging.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub explanations: Vec<SourceExplanation>,
}

/// Per-source contribution to a fused search result.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceExplanation {
    pub source: String,
    pub rank: usize,
    pub score: f64,
}

/// Metadata for a search that had unavailable sources.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchDegradation {
    pub unavailable_sources: Vec<String>,
    pub available_sources: Vec<String>,
}

/// Merge multiple ranked lists using Reciprocal Rank Fusion.
///
/// Each source is a `(name, ranked_ids)` pair where index 0 = most relevant.
/// Returns results sorted by combined RRF score descending.
pub fn rrf_merge(sources: Vec<(&str, Vec<String>)>) -> Vec<SearchResult> {
    let mut entries: HashMap<String, Vec<SourceExplanation>> = HashMap::new();

    for (source_name, ids) in &sources {
        let mut best_rank: HashMap<&String, usize> = HashMap::new();
        for (rank, id) in ids.iter().enumerate() {
            best_rank
                .entry(id)
                .and_modify(|best| *best = (*best).min(rank))
                .or_insert(rank);
        }

        for (id, rank) in best_rank {
            let score = 1.0 / (RRF_K + rank as f64);
            entries
                .entry(id.clone())
                .or_default()
                .push(SourceExplanation {
                    source: source_name.to_string(),
                    rank,
                    score,
                });
        }
    }

    let mut results: Vec<SearchResult> = entries
        .into_iter()
        .map(|(id, mut explanations)| {
            explanations.sort_by(|a, b| a.source.cmp(&b.source));
            let score = explanations
                .iter()
                .map(|explanation| explanation.score)
                .sum();
            let sources = explanations
                .iter()
                .map(|explanation| explanation.source.clone())
                .collect();

            SearchResult {
                id,
                score,
                sources,
                explanations,
            }
        })
        .collect();

    results.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.id.cmp(&b.id))
    });
    results
}

/// Sanitize user input for pg_search's BM25 query DSL.
fn push_plain_terms(terms: &mut Vec<String>, text: &str) {
    let mut token = String::new();
    let mut hyphen_pending = false;
    let flush = |terms: &mut Vec<String>, token: &mut String| {
        if token.is_empty() || token.chars().all(|ch| ch == '_') {
            token.clear();
            return;
        }
        if matches!(token.to_ascii_lowercase().as_str(), "and" | "or" | "not") {
            terms.push(token.to_ascii_lowercase());
        } else {
            terms.push(std::mem::take(token));
            return;
        }
        token.clear();
    };

    for ch in text.chars() {
        if ch.is_alphanumeric() || ch == '_' {
            if hyphen_pending {
                token.push('-');
            }
            hyphen_pending = false;
            token.push(ch);
        } else if ch == '-' && !token.is_empty() && !hyphen_pending {
            hyphen_pending = true;
        } else {
            hyphen_pending = false;
            flush(terms, &mut token);
        }
    }
    flush(terms, &mut token);
}

pub fn sanitize_pg_search_query(query: &str) -> String {
    let mut parts = Vec::new();
    let mut rest = query;
    while let Some(start) = rest.find('"') {
        push_plain_terms(&mut parts, &rest[..start]);
        let after = &rest[start + '"'.len_utf8()..];
        match after.find('"') {
            Some(end) => {
                let mut phrase = Vec::new();
                push_plain_terms(&mut phrase, &after[..end]);
                if !phrase.is_empty() {
                    parts.push(format!("\"{}\"", phrase.join(" ")));
                }
                rest = &after[end + '"'.len_utf8()..];
            }
            None => {
                push_plain_terms(&mut parts, after);
                rest = "";
            }
        }
    }
    push_plain_terms(&mut parts, rest);
    parts.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rrf_preserves_explanations_and_degradation() {
        let results = rrf_merge(vec![
            ("semantic", vec!["b".to_string(), "a".to_string()]),
            ("fts", vec!["a".to_string()]),
        ]);

        let a = results.iter().find(|result| result.id == "a").unwrap();
        assert_eq!(a.sources, vec!["fts".to_string(), "semantic".to_string()]);
        assert_eq!(a.explanations.len(), 2);
        assert_eq!(a.explanations[0].source, "fts");
        assert_eq!(a.explanations[0].rank, 0);
        assert_eq!(a.explanations[1].source, "semantic");
        assert_eq!(a.explanations[1].rank, 1);

        let degradation = SearchDegradation {
            unavailable_sources: vec!["fallback".to_string()],
            available_sources: vec!["fts".to_string(), "semantic".to_string()],
        };
        assert_eq!(degradation.unavailable_sources, vec!["fallback"]);
        assert_eq!(degradation.available_sources, vec!["fts", "semantic"]);
    }

    #[test]
    fn sanitize_pg_search_query_matches_gobby_rules() {
        assert_eq!(
            sanitize_pg_search_query("foo::bar baz-qux _id + \"drop\""),
            "foo bar baz-qux _id \"drop\""
        );
        assert_eq!(sanitize_pg_search_query("-draft stable"), "draft stable");
        assert_eq!(sanitize_pg_search_query(r"\-draft -stable"), "draft stable");
        assert_eq!(
            sanitize_pg_search_query("alpha\tbeta\u{0}gamma"),
            "alpha beta gamma"
        );
        assert_eq!(
            sanitize_pg_search_query(":: + compute (fence)"),
            "compute fence"
        );
        assert_eq!(
            sanitize_pg_search_query("_compute_fence_mask()"),
            "_compute_fence_mask"
        );
        assert_eq!(
            sanitize_pg_search_query(r"_compute_fence_mask\(\)"),
            "_compute_fence_mask"
        );
        assert_eq!(
            sanitize_pg_search_query(r#""_compute_fence_mask()""#),
            "\"_compute_fence_mask\""
        );
        assert_eq!(sanitize_pg_search_query("compute (fence"), "compute fence");
        assert_eq!(
            sanitize_pg_search_query("claude-opus-4-8[1m]"),
            "claude-opus-4-8 1m"
        );
        assert_eq!(
            sanitize_pg_search_query(r"claude-opus-4-8\[1m\]"),
            "claude-opus-4-8 1m"
        );
    }

    #[test]
    fn sanitize_pg_search_query_neutralizes_boolean_operators_outside_quotes() {
        assert_eq!(sanitize_pg_search_query("AND OR NOT"), "and or not");
        assert_eq!(
            sanitize_pg_search_query("salt AND pepper Or paprika nOt sugar"),
            "salt and pepper or paprika not sugar"
        );
        assert_eq!(
            sanitize_pg_search_query("(AND) OR-based _NOT_ CANDY ORACLE NOTICE"),
            "and OR-based _NOT_ CANDY ORACLE NOTICE"
        );
        assert_eq!(
            sanitize_pg_search_query(r#""salt AND pepper" OR "NOT""#),
            "\"salt and pepper\" or \"not\""
        );
    }

    #[test]
    fn sanitize_escapes_tantivy_metachars() {
        assert_eq!(sanitize_pg_search_query("? ' * : ^ ~ { } / !"), "");
        assert_eq!(
            sanitize_pg_search_query(r#""proxy's foo:bar!? / {x}""#),
            "\"proxy s foo bar x\""
        );
        assert_eq!(
            sanitize_pg_search_query(r#"title:"Draft? notes"#),
            "title Draft notes"
        );
        assert_eq!(
            sanitize_pg_search_query(
                "How does the MCP proxy's progressive tool discovery work and why does it exist?",
            ),
            "How does the MCP proxy s progressive tool discovery work and why does it exist"
        );
    }

    #[test]
    fn sanitize_pg_search_query_keeps_unicode_alphanumerics() {
        assert_eq!(sanitize_pg_search_query("Zoë"), "Zoë");
        assert_eq!(sanitize_pg_search_query("Zoë-x"), "Zoë-x");
        assert_eq!(sanitize_pg_search_query("naïve"), "naïve");
    }

    #[test]
    fn search_result_is_cli_independent() {
        let result = SearchResult {
            id: "symbol-1".to_string(),
            score: 0.25,
            sources: vec!["fts".to_string()],
            explanations: vec![SourceExplanation {
                source: "fts".to_string(),
                rank: 0,
                score: 1.0 / 60.0,
            }],
        };

        let json = serde_json::to_string(&result).unwrap();
        assert!(json.contains("\"id\":\"symbol-1\""));

        let round_trip: SearchResult = serde_json::from_str(&json).unwrap();
        assert_eq!(round_trip.id, result.id);
        assert_eq!(round_trip.sources, result.sources);
        assert_eq!(round_trip.explanations[0].source, "fts");
    }

    #[test]
    fn bm25_score_expression_uses_pdb_score() {
        let row_id = unsafe { TrustedRowId::new_unchecked("row.id") };

        assert_eq!(bm25_score_expr(&row_id), "pdb.score(row.id)");
    }

    #[test]
    fn bm25_score_regprocedure_matches_runtime_schema_contract() {
        assert_eq!(BM25_SCORE_REGPROCEDURE, "pdb.score(anyelement)");
    }

    #[test]
    fn search_core_has_no_domain_queries() {
        let source = include_str!("search.rs");
        for forbidden in forbidden_domain_fragments() {
            assert!(
                !source.contains(&forbidden),
                "search core should not contain domain-specific query fragment {forbidden:?}"
            );
        }
    }

    fn forbidden_domain_fragments() -> Vec<String> {
        [
            ["SEL", "ECT "],
            ["FR", "OM "],
            ["WHE", "RE "],
            ["qd", "rant"],
            ["pay", "load"],
            ["CA", "LLS"],
            ["gra", "ph"],
            ["Fal", "kor"],
            ["Gra", "ph"],
            ["code", "_symbols"],
            ["code", "_content_chunks"],
            ["gwiki", "_documents"],
            ["gwiki", "_chunks"],
            ["JOIN", " "],
        ]
        .into_iter()
        .map(|parts| parts.concat())
        .collect()
    }

    #[test]
    fn rrf_deduplicates_within_source() {
        let results = rrf_merge(vec![("fts", vec!["a".to_string(), "a".to_string()])]);

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].id, "a");
        assert_eq!(results[0].sources, vec!["fts".to_string()]);
        assert_eq!(results[0].explanations.len(), 1);
        assert_eq!(results[0].explanations[0].rank, 0);
        assert!((results[0].score - (1.0 / 60.0)).abs() < 1e-10);
    }

    #[test]
    fn rrf_sorts_sources_deterministically() {
        let results = rrf_merge(vec![
            ("semantic", vec!["b".to_string()]),
            ("fts", vec!["b".to_string()]),
        ]);

        assert_eq!(results[0].id, "b");
        assert_eq!(
            results[0].sources,
            vec!["fts".to_string(), "semantic".to_string()]
        );
        assert_eq!(results[0].explanations[0].source, "fts");
        assert_eq!(results[0].explanations[1].source, "semantic");
    }
}
