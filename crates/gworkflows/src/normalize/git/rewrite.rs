//! Simple apply words and checked-byte rewrite construction.

use crate::event::SessionSource;
use crate::seams::{CheckoutReads, NodeCheckoutBackend};
use std::path::Path;

pub(crate) fn applies_rewritten_input(_source: Option<SessionSource>) -> bool {
    false
}

pub(crate) fn simple_apply_words(_command: &str) -> Option<Vec<String>> {
    None
}

pub(crate) fn read_validated_patch<B: NodeCheckoutBackend>(
    _root: &Path,
    _patch: &Path,
    _reads: &CheckoutReads<'_, B>,
) -> Option<String> {
    None
}

pub(crate) fn build_apply_rewrite(
    _words: &[String],
    _text: &str,
    _delimiter: impl FnOnce() -> String,
) -> Option<String> {
    None
}
