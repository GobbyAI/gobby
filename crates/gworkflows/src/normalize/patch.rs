//! Write scope of `patch` with a proven single unified diff (`_normalization_patch.py`).

use super::segments::{SegmentKind, ShellSegmentMetadata};
use crate::seams::{CheckoutReadError, CheckoutReads, NodeCheckoutBackend};
use std::collections::BTreeSet;
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PatchOptions {
    pub(crate) flags: BTreeSet<String>,
    pub(crate) values: Vec<(String, String)>,
    pub(crate) operands: Vec<String>,
}

/// patch's option grammar, or `None` when a word is dynamic or an option is unproven.
pub(crate) fn patch_options(_arguments: &[String]) -> Option<PatchOptions> {
    None
}

/// Whether `data` is exactly one well-formed unified diff of bounded size.
pub(crate) fn single_unified_diff(_data: &[u8]) -> bool {
    false
}

/// Scope persistent writes for explicit originals with `-g0` and a safe `-z` suffix.
///
/// The single diff must live outside all destination parents. Unproved input, option
/// grammar, backup placement or self-rewrite stays an unknown write.
pub(crate) fn classify_patch<B: NodeCheckoutBackend>(
    _parts: &[String],
    _cwd: Option<&str>,
    _base_cwd: Option<&Path>,
    _reads: &mut CheckoutReads<'_, B>,
) -> Result<ShellSegmentMetadata, CheckoutReadError> {
    Ok(ShellSegmentMetadata::new(SegmentKind::Execute))
}
