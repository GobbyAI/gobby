//! Preflight checks and release receipts for binary promotion.

pub mod bundle;
pub mod generations;
pub mod release;
pub mod restore;
pub mod signing;
pub mod stage;
pub mod stamps;
pub mod swap;
mod trust;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::{
    IDENTITY_STAMP_NAME, Identity, REBUILD_REMEDY, SET_MEMBERS, native_bin_name, probe_member,
    read_pin, render_identity,
};

/// The candidates and their embedded identities in promotion order.
#[derive(Debug, PartialEq, Eq)]
pub struct PromotionPreflight {
    pub members: Vec<(&'static str, Identity)>,
}

/// Check the candidate set's embedded identity before staging any files.
///
/// This performs blocking filesystem reads and probes only. The promotion caller
/// owns staging, locking and any changes to the bin directory. Probes retain the
/// shared native reader's 64 KiB capture bound per stream, unlike Python's
/// time-bounded capture.
pub fn preflight_candidates(
    candidates: &BTreeMap<String, PathBuf>,
    bin_dir: &Path,
    with_metadata: bool,
) -> Result<PromotionPreflight, String> {
    if candidates.is_empty() {
        return Err("workspace binary set promotion requires at least one member".to_owned());
    }
    let unknown: Vec<_> = candidates
        .keys()
        .map(String::as_str)
        .filter(|member| !SET_MEMBERS.contains(member))
        .collect();
    if !unknown.is_empty() {
        return Err(format!(
            "unknown workspace binary set members: {}",
            unknown.join(", ")
        ));
    }

    let ordered: Vec<_> = SET_MEMBERS
        .into_iter()
        .filter_map(|member| candidates.get(member).map(|path| (member, path)))
        .collect();
    for (member, path) in &ordered {
        if !path.is_file() {
            return Err(format!(
                "workspace binary set member {member} is missing: {}",
                path.display()
            ));
        }
    }

    let members = ordered
        .into_iter()
        .map(|(member, path)| probe_candidate(path, member).map(|identity| (member, identity)))
        .collect::<Result<Vec<_>, _>>()?;
    if members.len() == SET_MEMBERS.len() {
        require_candidate_agreement(&members)?;
    } else {
        if with_metadata {
            return Err(
                "workspace promotion metadata requires all three binary set members".into(),
            );
        }
        require_installed_agreement(&members, bin_dir)?;
    }
    Ok(PromotionPreflight { members })
}

fn probe_candidate(path: &Path, member: &str) -> Result<Identity, String> {
    // An explicit path probes the file we checked, even for a bare relative filename.
    let path = std::path::absolute(path)
        .map_err(|error| format!("failed to launch {member} schema identity probe: {error}"))?;
    probe_member(&path, member)
}

fn require_candidate_agreement(members: &[(&str, Identity)]) -> Result<(), String> {
    if members.windows(2).all(|pair| pair[0].1 == pair[1].1) {
        return Ok(());
    }
    let details = members
        .iter()
        .map(|(member, identity)| format!("{member}={}", render_identity(Some(identity))))
        .collect::<Vec<_>>()
        .join("; ");
    Err(format!(
        "workspace binary set identities disagree: {details}; {REBUILD_REMEDY}"
    ))
}

fn require_installed_agreement(members: &[(&str, Identity)], bin_dir: &Path) -> Result<(), String> {
    let stamp = bin_dir.join(IDENTITY_STAMP_NAME);
    let gdaemon = bin_dir.join(native_bin_name("gdaemon"));
    let installed = if stamp.is_file() {
        read_pin(&stamp)
            .map_err(|error| format!("installed schema identity pin is invalid: {error}"))?
    } else if gdaemon.is_file() {
        probe_candidate(&gdaemon, "gdaemon")?
    } else if SET_MEMBERS
        .iter()
        .any(|member| bin_dir.join(native_bin_name(member)).exists())
    {
        return Err(format!(
            "installed schema identity is unavailable for partial workspace promotion; {REBUILD_REMEDY}"
        ));
    } else {
        return Ok(());
    };

    let installed_text = render_identity(Some(&installed));
    let mismatches: Vec<_> = members
        .iter()
        .filter(|(_, identity)| *identity != installed)
        .map(|(member, identity)| {
            format!(
                "{member} embedded identity {}, installed identity {installed_text}",
                render_identity(Some(identity))
            )
        })
        .collect();
    if mismatches.is_empty() {
        return Ok(());
    }
    Err(format!(
        "workspace binary set promotion refused: {}; {REBUILD_REMEDY}",
        mismatches.join("; ")
    ))
}

#[cfg(test)]
mod tests;
