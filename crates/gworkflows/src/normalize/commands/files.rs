//! Mutation scope for file-management shell commands (`_normalization_file_commands.py`).

use super::super::segments::{SegmentKind, ShellSegmentMetadata};
use crate::seams::{CheckoutReadError, CheckoutReads, NodeCheckoutBackend};
use std::path::Path;

pub(crate) fn classify_file_command<B: NodeCheckoutBackend>(
    _cmd: &str,
    _parts: &[String],
    _cwd: Option<&str>,
    _base_cwd: Option<&Path>,
    _reads: &mut CheckoutReads<'_, B>,
) -> Result<ShellSegmentMetadata, CheckoutReadError> {
    Ok(ShellSegmentMetadata::new(SegmentKind::Execute))
}
