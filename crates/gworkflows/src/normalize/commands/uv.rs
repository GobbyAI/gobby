//! UV project and lockfile classification.

use crate::seams::{CheckoutReads, NodeCheckoutBackend};
use serde_json::Value;

pub(crate) fn names_uv_project_variable(_text: &str) -> bool {
    false
}

pub(crate) fn uv_project_is_proven<B: NodeCheckoutBackend>(
    _directory: &str,
    _reads: &CheckoutReads<'_, B>,
) -> bool {
    false
}

pub(crate) fn uv_lockfile_targets<B: NodeCheckoutBackend>(
    _parts: &[String],
    _cwd: Option<&str>,
    _reads: &CheckoutReads<'_, B>,
) -> Option<Vec<String>> {
    None
}

pub(crate) fn apply_uv_project_redirect(result: Value, _texts: &[String]) -> Value {
    result
}
