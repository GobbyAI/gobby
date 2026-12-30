//! Cutover's workspace promotion boundary.

use std::path::Path;
use std::time::SystemTime;

use gobby_core::installed_set::promotion::generations::promotion_refusal;
use gobby_core::installed_set::promotion::release::ReleaseIdentity;
use gobby_core::installed_set::promotion::signing::CodesignIdentity;
use gobby_core::installed_set::promotion::stage::{stage_candidate, StageRequest};
use gobby_core::installed_set::promotion::stamps::{
    promote_staged_workspace, workspace_bin_dir, WorkspaceMetadata, WorkspaceRequest,
};
use gobby_core::installed_set::promotion::swap::{SwapMember, SwapReport, SwapRequest};
use gobby_core::installed_set::{Identity, SET_MEMBERS};

pub(super) struct AdmittedMember<'a> {
    pub artifact: &'a Path,
    pub receipt: &'a ReleaseIdentity,
}

pub(super) struct WorkspacePromotion<'a> {
    pub bin_dir: &'a Path,
    pub members: [AdmittedMember<'a>; SET_MEMBERS.len()],
    pub identity: &'a Identity,
    pub hold_token: Option<&'a str>,
    pub signing_identity: Option<&'a CodesignIdentity>,
    pub metadata: Option<&'a WorkspaceMetadata<'a>>,
}

pub(super) fn workspace(
    request: WorkspacePromotion<'_>,
    stop: impl FnOnce() -> Result<(), String>,
    start: impl FnOnce() -> Result<(), String>,
) -> Result<Vec<String>, String> {
    let bin_dir = workspace_bin_dir(request.bin_dir)
        .map_err(|error| format!("refusing to promote: {error}"))?;
    let now = SystemTime::now();
    for (name, candidate) in SET_MEMBERS.into_iter().zip(&request.members) {
        if let Some(refusal) = promotion_refusal(
            &bin_dir,
            name,
            Some(&candidate.receipt.version),
            request.hold_token,
            now,
        ) {
            return Err(refusal);
        }
    }

    stop()?;
    let stages = SET_MEMBERS
        .into_iter()
        .zip(&request.members)
        .map(|(member, candidate)| {
            stage_candidate(
                StageRequest {
                    member,
                    source: candidate.artifact,
                    bin_dir: &bin_dir,
                    version: &candidate.receipt.version,
                    allow_unstamped_ghook: false,
                },
                request.signing_identity,
                |_| Ok(()),
            )
        })
        .collect::<Result<Vec<_>, _>>()
        .map_err(recover_start)?;
    let members: Vec<_> = stages
        .iter()
        .zip(&request.members)
        .map(|(staged, candidate)| SwapMember {
            staged,
            receipt: Some(candidate.receipt),
            source_commit: None,
        })
        .collect();
    let report = promote_staged_workspace(
        WorkspaceRequest {
            swap: SwapRequest {
                bin_dir: &bin_dir,
                members: &members,
                hold_token: request.hold_token,
            },
            identity: request.identity,
            metadata: request.metadata,
        },
        |_| Ok(()),
        || Ok(()),
    );
    if let Some(failure) = &report.failure {
        return Err(promotion_error(&failure.to_string(), &report));
    }
    start().map_err(|error| promotion_error(&error, &report))?;
    Ok(report.warnings)
}

pub(super) fn promotion_error(error: &str, report: &SwapReport) -> String {
    let mut message = recover_start(error.to_owned());
    if !report.promoted.is_empty() {
        message.push_str("\nAlready replaced ");
        message.push_str(&report.promoted.join(", "));
        message.push('.');
    }
    for warning in &report.warnings {
        message.push_str("\nWarning: ");
        message.push_str(warning);
    }
    message
}

pub(super) fn recover_start(error: String) -> String {
    format!("{error}. After resolving this failure, run `gobby start`.")
}
