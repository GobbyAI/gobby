//! Checkout Cargo cache removal policy.

use std::path::Path;

fn target_removal_refusal(
    _build_root: &Path,
    _cache_root: &Path,
    _target: &Path,
    _is_symlink: impl Fn(&Path) -> bool,
) -> Option<String> {
    None
}

fn join_cleanup_errors(_errors: impl IntoIterator<Item = String>) -> Option<String> {
    None
}

#[cfg(test)]
#[path = "cargo_target/tests.rs"]
mod tests;
