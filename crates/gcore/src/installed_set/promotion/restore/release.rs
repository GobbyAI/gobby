//! Release admission for private retained restore stages.

use std::collections::BTreeMap;
use std::time::SystemTime;

use super::RestoreStage;
use crate::installed_set::promotion::release::{
    ReleaseIdentity,
    native::{AdmissionRequest, admit_binary_release},
};

#[cfg(all(test, unix))]
mod tests;

/// Inputs for the read-only release preflight of a private restore stage.
pub struct RestoreReleaseRequest<'a> {
    pub stage: &'a RestoreStage,
    pub source_identities: &'a BTreeMap<&'a str, &'a str>,
    pub hold_token: Option<&'a str>,
    pub now: SystemTime,
}

/// Evaluate release admission for every selected member before promotion.
pub fn preflight_restore_release(
    request: RestoreReleaseRequest<'_>,
) -> Result<BTreeMap<&'static str, ReleaseIdentity>, String> {
    preflight_with(request, admit_binary_release)
}

fn preflight_with(
    _request: RestoreReleaseRequest<'_>,
    _admit: impl FnMut(AdmissionRequest<'_>) -> Result<ReleaseIdentity, String>,
) -> Result<BTreeMap<&'static str, ReleaseIdentity>, String> {
    Err("restore release preflight unavailable".to_owned())
}
