//! The unresolved-path test and the fail-closed write metadata
//! (`_normalization_metadata.py`).

use super::shell::contains_unexpanded_shell_reference;
use serde_json::{Map, Value};

/// Whether `path` still holds a shell expansion once a literal `root` prefix is removed.
pub(crate) fn path_is_unresolved(path: &str, root: Option<&str>) -> bool {
    let root = root.filter(|root| !root.is_empty());
    if root == Some(path) {
        return false;
    }
    let path = match root {
        Some(root) => path
            .strip_prefix(&format!("{}/", root.trim_end_matches('/')))
            .unwrap_or(path),
        None => path,
    };
    contains_unexpanded_shell_reference(path)
}

/// Fail closed when shell parsing cannot resolve a mutation's scope: the canonical tool
/// metadata of a low-confidence repository write of unknown scope.
pub(crate) fn unknown_write_metadata() -> Map<String, Value> {
    let mut metadata = Map::new();
    metadata.insert("canonical_tool_kind".into(), Value::from("write"));
    metadata.insert("canonical_tool_confidence".into(), Value::from("low"));
    metadata.insert("canonical_repo_mutation".into(), Value::Bool(true));
    metadata.insert(
        "canonical_repo_mutation_scope_unknown".into(),
        Value::Bool(true),
    );
    metadata
}
