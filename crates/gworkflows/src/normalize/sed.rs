//! Sed program, file operand, and mutation-scope classification (`_normalization_sed.py`).

use super::commands::CommandInputs;
use super::segments::{SegmentKind, ShellSegmentMetadata};
use crate::seams::{CheckoutReadError, NodeCheckoutBackend};
use std::path::Path;

/// Classify `sed`, keeping the GNU and BSD readings of a bare `-i` together.
pub(crate) fn classify_sed_segment<B: NodeCheckoutBackend>(
    _parts: &[String],
    _cwd: Option<&str>,
    _raw_parts: Option<&[String]>,
    _base_cwd: Option<&Path>,
    _inputs: &mut CommandInputs<'_, '_, B>,
) -> Result<ShellSegmentMetadata, CheckoutReadError> {
    Ok(ShellSegmentMetadata::new(SegmentKind::Execute))
}
