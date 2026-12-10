//! PostgreSQL pg_search BM25 query sanitization and execution.
//!
//! The module name stays `fts` to keep command wiring stable; runtime keyword
//! search is pg_search BM25 against Gobby's PostgreSQL hub.

mod common;
mod content;
mod counts;
mod errors;
mod graph;
mod symbols;

#[cfg(test)]
mod tests;

pub(crate) use common::has_glob_meta;
pub use common::{
    FILTERED_FETCH_CAP, ResolvedGraphSymbol, compile_patterns, expand_paths,
    path_filter_requires_post_filter,
};
pub use content::search_content_visible;
pub use counts::{count_content_visible, count_text_visible};
pub(crate) use graph::resolve_graph_path_endpoint;
pub use graph::{resolve_graph_symbol, resolve_graph_symbol_by_id};
pub(crate) use symbols::search_graph_symbols_by_name;
pub use symbols::{
    search_symbols_by_name_visible, search_symbols_exact_first_visible, search_symbols_fts_visible,
    search_text_visible,
};

#[cfg(test)]
use common::{
    append_unique_symbols, glob_to_like_prefix, path_like_prefixes, sanitize_pg_search_query,
};
#[cfg(test)]
use content::make_snippet;
#[cfg(test)]
use symbols::search_symbols_fts;
