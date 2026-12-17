//! Release admission for private retained restore stages.

use std::collections::BTreeMap;
use std::time::SystemTime;

use super::RestoreStage;
use crate::installed_set::native_bin_name;
use crate::installed_set::promotion::generations::promotion_refusal;
use crate::installed_set::promotion::release::{
    ReleaseIdentity,
    native::{AdmissionRequest, admit_binary_release},
    staged_file_digest,
};

#[cfg(all(test, unix))]
mod tests;

/// Inputs for the read-only release preflight of a private restore stage.
pub struct RestoreReleaseRequest<'a> {
    pub stage: &'a RestoreStage,
    /// Trusted source identities from the stage's own admitted generation manifest.
    pub source_identities: &'a BTreeMap<&'a str, &'a str>,
    pub hold_token: Option<&'a str>,
    pub now: SystemTime,
}

/// Evaluate release admission for every selected member before promotion.
/// The caller must preserve trust in the bin directory and the private stage.
/// Promotion repeats admission and staged byte checks under the generation lock.
pub fn preflight_restore_release(
    request: RestoreReleaseRequest<'_>,
) -> Result<BTreeMap<&'static str, ReleaseIdentity>, String> {
    preflight_with(request, admit_binary_release)
}

fn preflight_with(
    request: RestoreReleaseRequest<'_>,
    mut admit: impl FnMut(AdmissionRequest<'_>) -> Result<ReleaseIdentity, String>,
) -> Result<BTreeMap<&'static str, ReleaseIdentity>, String> {
    let RestoreReleaseRequest {
        stage,
        source_identities,
        hold_token,
        now,
    } = request;
    let directory = stage.directory();
    let bin_dir = directory
        .parent()
        .ok_or("restore stage has no installed bin directory")?;
    let mut checked = Vec::with_capacity(stage.members().len());
    for member in stage.members() {
        let name = member.name;
        let source_identity = source_identities
            .get(name)
            .copied()
            .filter(|source| !source.trim().is_empty())
            .ok_or_else(|| format!("{name}: missing trusted source identity"))?;
        let candidate = directory.join(native_bin_name(name));
        let digest = staged_file_digest(&candidate)
            .map_err(|error| format!("{name}: cannot verify staged executable sha256: {error}"))?;
        if digest != member.sha256 {
            return Err(format!(
                "{name}: staged executable differs from its admitted sha256"
            ));
        }
        if let Some(refusal) =
            promotion_refusal(bin_dir, name, Some(&member.version), hold_token, now)
        {
            return Err(format!("{name}: {refusal}"));
        }
        checked.push((member, source_identity, candidate));
    }

    let mut admitted = BTreeMap::new();
    for (member, source_identity, candidate) in checked {
        let name = member.name;
        let identity = admit(AdmissionRequest {
            name,
            candidate: &candidate,
            bin_dir,
            workspace: true,
            source_identity: Some(source_identity),
            hold_token,
            now,
        })?;
        if identity.version != member.version || identity.artifact_sha256 != member.sha256 {
            return Err(format!(
                "{name}: release evidence differs from the admitted stage"
            ));
        }
        admitted.insert(name, identity);
    }
    Ok(admitted)
}
