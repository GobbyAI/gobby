//! Output redirection targets and where source reads end up (`_normalization_redirects.py`).

use super::ShellToken;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};

/// Whether redirecting output to `path` cannot mutate a file.
pub(crate) fn is_benign_redirect_target(_path: &str) -> bool {
    false
}

/// Resolve inherited stdout and stderr destinations in shell redirection order.
pub(crate) fn source_output_destinations(_tokens: &[ShellToken]) -> BTreeMap<String, String> {
    BTreeMap::new()
}

/// Channels `tee` copies to, recognizing terminal, stderr and equivalent descriptors.
pub(crate) fn tee_output_channels(_paths: &[String], _tokens: &[ShellToken]) -> BTreeSet<String> {
    BTreeSet::new()
}

/// Keep each source read only when its output can reach the caller.
pub(crate) fn redirect_source_read_metadata(
    _extra: Option<&Map<String, Value>>,
    _tokens: &[ShellToken],
) -> Option<Map<String, Value>> {
    None
}

/// Whether any output redirection may write somewhere other than a benign sink.
/// A missing or undeterminable target counts as mutating.
pub(crate) fn has_mutating_output_redirection(_tokens: &[ShellToken]) -> bool {
    false
}

/// Explicit output redirection targets from quote-aware shell tokens.
pub(crate) fn extract_redirection_paths(_tokens: &[ShellToken]) -> Vec<String> {
    Vec::new()
}

/// Explicit output redirection targets from plain shell words.
pub(crate) fn extract_redirection_paths_from_words(_parts: &[String]) -> Vec<String> {
    Vec::new()
}
