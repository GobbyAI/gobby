//! Git command operands and checkout classification.

use crate::seams::{CheckoutReadError, CheckoutReads, NodeCheckoutBackend};

pub(crate) fn positional_checkout_is_path<B: NodeCheckoutBackend>(
    _paths: &[String],
    _cwd: &str,
    _branch_candidate: Option<&str>,
    _reads: &mut CheckoutReads<'_, B>,
) -> Result<Option<bool>, CheckoutReadError> {
    Ok(None)
}

pub(crate) fn git_add_positional_args_after(_parts: &[String], _start: usize) -> Vec<String> {
    Vec::new()
}

pub(crate) fn git_restore_positional_args_after(_parts: &[String], _start: usize) -> Vec<String> {
    Vec::new()
}

pub(crate) fn git_grep_is_revision_scoped(_parts: &[String]) -> bool {
    false
}
