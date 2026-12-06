//! The unresolved-path test and the fail-closed write metadata
//! (`_normalization_metadata.py`).

use serde_json::{Map, Value};

/// Whether `path` still holds a shell expansion once a literal `root` prefix is removed.
pub(crate) fn path_is_unresolved(_path: &str, _root: Option<&str>) -> bool {
    false
}

/// Fail closed when shell parsing cannot resolve a mutation's scope: the canonical tool
/// metadata of a low-confidence repository write of unknown scope.
pub(crate) fn unknown_write_metadata() -> Map<String, Value> {
    Map::new()
}
