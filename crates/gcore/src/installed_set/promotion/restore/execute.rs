//! Restore execution once the daemon has stopped: the success path of
//! `_replace_after_stop` in `src/gobby/install/bin_restore.py`.
//!
//! Nothing here stops or starts a process. The caller stops the daemon before calling, and
//! supplies the restart-target check and the start as closures.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use time::OffsetDateTime;

use super::{RestoreStage, RetainedMember};
use crate::durable_file::durable_replace;
use crate::installed_set::promotion::generations::burn_version;
use crate::installed_set::promotion::release::ReleaseIdentity;
use crate::installed_set::promotion::release::native::probe_native_version;
use crate::installed_set::promotion::signing::CodesignIdentity;
use crate::installed_set::promotion::stage::{
    ComponentStageRequest, StageRequest, StagedCandidate, stage_candidate,
    stage_component_candidate,
};
use crate::installed_set::promotion::swap::{
    ComponentSwapRequest, SwapMember, SwapReport, SwapRequest, swap_component_settled, swap_staged,
};
use crate::installed_set::promotion::trust::trusted_bin_dir;
use crate::installed_set::{IDENTITY_STAMP_NAME, SET_MEMBERS, native_bin_name};

#[cfg(test)]
mod tests;

/// A staged and admitted restore, ready to replace the installed members.
pub struct RestoreExecution<'a> {
    /// The private restore stage; its directory sits inside the installed bin directory.
    pub stage: &'a RestoreStage,
    pub generation_id: &'a str,
    /// The release receipts `preflight_restore_release` admitted for every staged member.
    pub releases: &'a BTreeMap<&'static str, ReleaseIdentity>,
    /// Each member's source commit, read from the admitted generation manifest.
    pub source_commits: &'a BTreeMap<&'a str, &'a str>,
    pub hold_token: Option<&'a str>,
    pub now: SystemTime,
    /// The signing identity resolved once before the stop; `None` signs ad hoc.
    pub identity: Option<&'a CodesignIdentity>,
}

/// What a restore put in place, the outgoing versions it burned, and the files it set aside.
#[derive(Debug, PartialEq, Eq)]
pub struct RestoreOutcome {
    pub generation: String,
    pub restored: BTreeMap<&'static str, String>,
    pub burned: BTreeMap<&'static str, String>,
    pub moved_aside: Vec<String>,
    /// Best-effort receipt and record write failures the swaps reported, for the caller to log.
    pub warnings: Vec<String>,
}

/// Replace the staged members, settle their sidecars, verify and burn, then start the daemon.
pub fn execute_restore(
    request: RestoreExecution<'_>,
    verify_restart_target: impl FnOnce(&Path) -> io::Result<()>,
    start_daemon: impl FnOnce() -> io::Result<()>,
) -> io::Result<RestoreOutcome> {
    let seams = Seams {
        stage_set: &|request, identity| stage_candidate(request, identity, |_| Ok(())),
        stage_companion: &stage_component_candidate,
        probe_version: &probe_native_version,
    };
    execute_with(request, &seams, verify_restart_target, start_daemon)
}

/// Stage a set member, signed with the identity, or ad hoc for `None`.
type SetStager<'s> =
    dyn Fn(StageRequest<'_>, Option<&CodesignIdentity>) -> Result<StagedCandidate, String> + 's;
/// Stage a companion, signed with the identity, or ad hoc for `None`.
type CompanionStager<'s> = dyn Fn(ComponentStageRequest<'_>, Option<&CodesignIdentity>) -> Result<StagedCandidate, String>
    + 's;

/// The steps that sign or execute a binary, injected so tests run no real binary.
pub(super) struct Seams<'s> {
    pub(super) stage_set: &'s SetStager<'s>,
    pub(super) stage_companion: &'s CompanionStager<'s>,
    pub(super) probe_version: &'s dyn Fn(&Path) -> Option<String>,
}

pub(super) fn execute_with(
    request: RestoreExecution<'_>,
    seams: &Seams<'_>,
    verify_restart_target: impl FnOnce(&Path) -> io::Result<()>,
    start_daemon: impl FnOnce() -> io::Result<()>,
) -> io::Result<RestoreOutcome> {
    let stage = request.stage;
    let bin_dir = trusted_bin_dir(
        stage
            .directory()
            .parent()
            .ok_or_else(|| io::Error::other("restore stage has no installed bin directory"))?,
    )?;
    let mut progress = Progress::default();
    let cause = match replace_after_stop(
        &bin_dir,
        &request,
        seams,
        &mut progress,
        verify_restart_target,
        start_daemon,
    ) {
        Ok(outcome) => return Ok(outcome),
        Err(cause) => cause,
    };
    Err(failed_restore(&bin_dir, &request, &progress, cause))
}

fn failed_restore(
    bin_dir: &Path,
    request: &RestoreExecution<'_>,
    progress: &Progress,
    cause: io::Error,
) -> io::Error {
    let not_replaced: Vec<&str> = request
        .stage
        .members()
        .iter()
        .map(|member| member.name)
        .filter(|name| !progress.replaced.contains(name))
        .collect();
    let burn_note = burn_swapped_over(bin_dir, request, progress);
    let warning_note = if progress.warnings.is_empty() {
        String::new()
    } else {
        format!("warnings: {}; ", progress.warnings.join("; "))
    };
    io::Error::other(format!(
        "restore of generation {} failed after the daemon was stopped; replaced: {}; \
         not replaced: {}; cause: {cause}; {burn_note}{warning_note}\
         the daemon is stopped and was not restarted",
        request.generation_id,
        names(&progress.replaced),
        names(&not_replaced),
    ))
}

/// What the restore has done so far, which a failure reports and burns from.
#[derive(Default)]
struct Progress {
    outgoing: BTreeMap<&'static str, Option<String>>,
    /// Members whose copy is swapped in, in the order the swaps report them.
    replaced: Vec<&'static str>,
    warnings: Vec<String>,
}

fn replace_after_stop(
    bin_dir: &Path,
    request: &RestoreExecution<'_>,
    seams: &Seams<'_>,
    progress: &mut Progress,
    verify_restart_target: impl FnOnce(&Path) -> io::Result<()>,
    start_daemon: impl FnOnce() -> io::Result<()>,
) -> io::Result<RestoreOutcome> {
    let members = request.stage.members();
    let probe = seams.probe_version;
    let moved_aside = move_aside_unverified(bin_dir, members, probe, request.now)?;
    progress.outgoing = members
        .iter()
        .map(|member| (member.name, installed_version(bin_dir, member.name, probe)))
        .collect();
    promote(
        bin_dir,
        request,
        seams,
        &mut progress.replaced,
        &mut progress.warnings,
    )?;
    let restored = verify_members(bin_dir, members, probe)?;
    let burned = burn_outgoing(bin_dir, request, members.iter(), &progress.outgoing)?;
    if restored.contains_key("gdaemon") {
        verify_restart_target(bin_dir)?;
    }
    start_daemon()?;
    Ok(RestoreOutcome {
        generation: request.generation_id.to_owned(),
        restored,
        burned,
        moved_aside,
        warnings: std::mem::take(&mut progress.warnings),
    })
}

/// Burn the outgoing version of every member already swapped over, even though the restore
/// failed. Returns a note for the error when a burn could not be written, or "" when all landed.
fn burn_swapped_over(
    bin_dir: &Path,
    request: &RestoreExecution<'_>,
    progress: &Progress,
) -> String {
    let members = request.stage.members();
    let replaced = progress
        .replaced
        .iter()
        .filter_map(|name| members.iter().find(|member| member.name == *name));
    match burn_outgoing(bin_dir, request, replaced, &progress.outgoing) {
        Ok(_) => String::new(),
        Err(error) => format!("outgoing versions were not all burned: {error}; "),
    }
}

fn names(members: &[&str]) -> String {
    if members.is_empty() {
        "none".to_owned()
    } else {
        members.join(", ")
    }
}

/// The installed member's path, when it is a regular file and not a link.
fn installed_file(bin_dir: &Path, name: &str) -> Option<PathBuf> {
    let installed = bin_dir.join(native_bin_name(name));
    fs::symlink_metadata(&installed)
        .is_ok_and(|metadata| metadata.is_file())
        .then_some(installed)
}

fn installed_version(
    bin_dir: &Path,
    name: &str,
    probe: &dyn Fn(&Path) -> Option<String>,
) -> Option<String> {
    installed_file(bin_dir, name).and_then(|installed| probe(&installed))
}

/// Set aside each installed member to be restored that reports no version, under a dot-name.
fn move_aside_unverified(
    bin_dir: &Path,
    members: &[RetainedMember],
    probe: &dyn Fn(&Path) -> Option<String>,
    now: SystemTime,
) -> io::Result<Vec<String>> {
    let moment = OffsetDateTime::from(now);
    let stamp = format!(
        "{:04}{:02}{:02}T{:02}{:02}{:02}{:06}Z",
        moment.year(),
        u8::from(moment.month()),
        moment.day(),
        moment.hour(),
        moment.minute(),
        moment.second(),
        moment.microsecond(),
    );
    let mut moved = Vec::new();
    for member in members {
        let Some(installed) = installed_file(bin_dir, member.name) else {
            continue;
        };
        if probe(&installed).is_none() {
            let aside = format!(".{}.unverified-{stamp}", native_bin_name(member.name));
            fs::rename(&installed, bin_dir.join(&aside))?;
            moved.push(aside);
        }
    }
    Ok(moved)
}

/// Promote the copies: the workspace set members together, then each companion alone. Each
/// member's sidecars settle under the swap's lock as soon as its copy is in place.
fn promote(
    bin_dir: &Path,
    request: &RestoreExecution<'_>,
    seams: &Seams<'_>,
    replaced: &mut Vec<&'static str>,
    warnings: &mut Vec<String>,
) -> io::Result<()> {
    let stage = request.stage;
    let source = |name: &str| stage.directory().join(native_bin_name(name));
    let release = |name: &str| {
        request
            .releases
            .get(name)
            .ok_or_else(|| io::Error::other(format!("{name}: missing admitted release receipt")))
    };
    let set: Vec<&RetainedMember> = SET_MEMBERS
        .iter()
        .filter_map(|name| stage.members().iter().find(|member| member.name == *name))
        .collect();
    if !set.is_empty() {
        let mut staged = Vec::with_capacity(set.len());
        for member in &set {
            let candidate = (seams.stage_set)(
                StageRequest {
                    member: member.name,
                    source: &source(member.name),
                    bin_dir,
                    version: &member.version,
                    allow_unstamped_ghook: true,
                },
                request.identity,
            )
            .map_err(io::Error::other)?;
            staged.push(candidate);
        }
        let mut members = Vec::with_capacity(set.len());
        for (member, candidate) in set.iter().zip(&staged) {
            members.push(SwapMember {
                staged: candidate,
                receipt: Some(release(member.name)?),
                source_commit: request.source_commits.get(member.name).copied(),
            });
        }
        let report = swap_staged(
            SwapRequest {
                bin_dir,
                members: &members,
                hold_token: request.hold_token,
            },
            |name, _| match set.iter().find(|member| member.name == name) {
                Some(member) => settle_sidecars(bin_dir, stage.directory(), member),
                None => Ok(()),
            },
        );
        finished(report, replaced, warnings)?;
    }
    for member in stage.members() {
        if SET_MEMBERS.contains(&member.name) {
            continue;
        }
        let staged = (seams.stage_companion)(
            ComponentStageRequest {
                member: member.name,
                source: &source(member.name),
                bin_dir,
                identity: release(member.name)?,
            },
            request.identity,
        )
        .map_err(io::Error::other)?;
        let report = swap_component_settled(
            ComponentSwapRequest {
                bin_dir,
                staged: &staged,
                hold_token: request.hold_token,
                source_commit: request.source_commits.get(member.name).copied(),
            },
            seams.probe_version,
            || settle_sidecars(bin_dir, stage.directory(), member),
        );
        finished(report, replaced, warnings)?;
    }
    Ok(())
}

/// Count each member the swap installed as replaced, whether or not its sidecars settled, keep
/// its warnings, and return its failure as an error.
fn finished(
    report: SwapReport,
    replaced: &mut Vec<&'static str>,
    warnings: &mut Vec<String>,
) -> io::Result<()> {
    for name in report.promoted {
        if !replaced.contains(&name) {
            replaced.push(name);
        }
    }
    warnings.extend(report.warnings);
    match report.failure {
        Some(failure) => Err(io::Error::other(failure.to_string())),
        None => Ok(()),
    }
}

/// The sidecars a member may have beside its binary, by name; the `gobby` alias is not one.
fn sidecar_names(name: &str) -> Vec<String> {
    let mut names: Vec<String> = [
        "-release-identity.json",
        "-version",
        "-install.json",
        "-source-sha256",
    ]
    .iter()
    .map(|suffix| format!(".{name}{suffix}"))
    .collect();
    match name {
        "gdaemon" => names.push(IDENTITY_STAMP_NAME.to_owned()),
        "ghook" => names.extend([".ghook-compatibility".into(), ".ghook-runtime.json".into()]),
        _ => (),
    }
    names
}

/// Make a member's sidecars match the generation's staged copies: write each recorded one, and
/// remove each unrecorded one except the release receipt and the identity stamp.
fn settle_sidecars(bin_dir: &Path, stage_dir: &Path, member: &RetainedMember) -> io::Result<()> {
    let allowed = sidecar_names(member.name);
    let receipt = format!(".{}-release-identity.json", member.name);
    let recorded: Vec<&str> = member
        .files
        .iter()
        .filter_map(|path| path.file_name()?.to_str())
        .filter(|name| allowed.iter().any(|sidecar| sidecar == name))
        .collect();
    for name in &recorded {
        if *name != receipt {
            replace_with(&stage_dir.join(name), &bin_dir.join(name))?;
        }
    }
    for name in &allowed {
        if !recorded.contains(&name.as_str()) && *name != receipt && name != IDENTITY_STAMP_NAME {
            match fs::remove_file(bin_dir.join(name)) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
                _ => (),
            }
        }
    }
    Ok(())
}

/// Put a copy of `source` at `destination` with one rename, keeping the source's mode.
fn replace_with(source: &Path, destination: &Path) -> io::Result<()> {
    let bytes = fs::read(source)?;
    #[cfg(unix)]
    let mode = {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(source)?.permissions().mode() & 0o777
    };
    #[cfg(not(unix))]
    let mode = 0o644;
    durable_replace(destination, &bytes, mode)
}

/// The version each member reports after the restore, which must be the recorded one.
fn verify_members(
    bin_dir: &Path,
    members: &[RetainedMember],
    probe: &dyn Fn(&Path) -> Option<String>,
) -> io::Result<BTreeMap<&'static str, String>> {
    let mut restored = BTreeMap::new();
    for member in members {
        let probed = probe(&bin_dir.join(native_bin_name(member.name)));
        if probed.as_deref() != Some(member.version.as_str()) {
            return Err(io::Error::other(format!(
                "{} reports {} after the restore, not {}",
                member.name,
                probed.as_deref().unwrap_or("None"),
                member.version
            )));
        }
        restored.insert(member.name, member.version.clone());
    }
    Ok(restored)
}

/// Burn each replaced version that differs from the one restored, never the restored one, in
/// the order given and stopping at the first burn that cannot be written.
fn burn_outgoing<'m>(
    bin_dir: &Path,
    request: &RestoreExecution<'_>,
    restored: impl IntoIterator<Item = &'m RetainedMember>,
    outgoing: &BTreeMap<&'static str, Option<String>>,
) -> io::Result<BTreeMap<&'static str, String>> {
    let mut burned = BTreeMap::new();
    for member in restored {
        if let Some(Some(replaced)) = outgoing.get(member.name)
            && *replaced != member.version
        {
            burn_version(
                bin_dir,
                member.name,
                replaced,
                Some(request.generation_id),
                request.now,
            )?;
            burned.insert(member.name, replaced.clone());
        }
    }
    Ok(burned)
}
