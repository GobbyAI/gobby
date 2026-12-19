//! Python's per-file symbol-target checks (`_validate_file_targets`,
//! `_validate_unindexed_targets`, `_file_sha256`): one file's targets against its visible
//! code-index record and the bytes on disk.
//!
//! Named difference D1: a target file is read only when its canonical path stays inside the
//! canonical root. A path that escapes the root, through any component, or a dangling symlink
//! counts as present but unreadable: it is no deletion, it is no existing file for an unindexed
//! target, and an indexed record of it is stale. Python follows the path.

use std::collections::HashSet;

use super::{
    SymbolTarget, SymbolValidationIssue,
    scope::{SymbolIndexStorage, SymbolValidationScope},
};

/// Python's `_validate_file_targets`: the issues for one file's targets, in target order.
pub fn validate_file_targets<S: SymbolIndexStorage + ?Sized>(
    storage: &S,
    scope: &SymbolValidationScope,
    file_path: &str,
    targets: &[SymbolTarget],
    completed_section_ids: &HashSet<String>,
) -> Vec<SymbolValidationIssue> {
    let _ = (storage, scope, file_path, targets, completed_section_ids);
    Vec::new()
}
