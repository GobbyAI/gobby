//! Read-only preflight for a candidate workspace binary set.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::Identity;

/// The candidates and their embedded identities in promotion order.
#[derive(Debug, PartialEq, Eq)]
pub struct PromotionPreflight {
    pub members: Vec<(&'static str, Identity)>,
}

/// Check the candidate set's embedded identity before staging any files.
pub fn preflight_candidates(
    _candidates: &BTreeMap<String, PathBuf>,
    _bin_dir: &Path,
    _with_metadata: bool,
) -> Result<PromotionPreflight, String> {
    Err("workspace binary set promotion preflight is unavailable".to_owned())
}

#[cfg(test)]
mod tests;
