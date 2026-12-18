//! Restore execution once the daemon has stopped: the success path of
//! `_replace_after_stop` in `src/gobby/install/bin_restore.py`.
//!
//! Nothing here stops or starts a process. The caller stops the daemon before calling, and
//! supplies the restart-target check and the start as closures.

use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::time::SystemTime;

use super::RestoreStage;
use crate::installed_set::promotion::release::ReleaseIdentity;
use crate::installed_set::promotion::release::native::probe_native_version;
use crate::installed_set::promotion::stage::{
    ComponentStageRequest, StageRequest, StagedCandidate, stage_candidate,
    stage_component_candidate,
};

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
}

/// What a restore put in place, the outgoing versions it burned, and the files it set aside.
#[derive(Debug, PartialEq, Eq)]
pub struct RestoreOutcome {
    pub generation: String,
    pub restored: BTreeMap<&'static str, String>,
    pub burned: BTreeMap<&'static str, String>,
    pub moved_aside: Vec<String>,
}

/// Replace the staged members, settle their sidecars, verify and burn, then start the daemon.
pub fn execute_restore(
    request: RestoreExecution<'_>,
    verify_restart_target: impl FnOnce(&Path) -> io::Result<()>,
    start_daemon: impl FnOnce() -> io::Result<()>,
) -> io::Result<RestoreOutcome> {
    let seams = Seams {
        stage_set: &|request| stage_candidate(request, |_| Ok(())),
        stage_companion: &stage_component_candidate,
        probe_version: &probe_native_version,
    };
    execute_with(request, &seams, verify_restart_target, start_daemon)
}

/// The steps that sign or execute a binary, injected so tests run no real binary.
struct Seams<'s> {
    stage_set: &'s dyn Fn(StageRequest<'_>) -> Result<StagedCandidate, String>,
    stage_companion: &'s dyn Fn(ComponentStageRequest<'_>) -> Result<StagedCandidate, String>,
    probe_version: &'s dyn Fn(&Path) -> Option<String>,
}

fn execute_with(
    request: RestoreExecution<'_>,
    seams: &Seams<'_>,
    verify_restart_target: impl FnOnce(&Path) -> io::Result<()>,
    start_daemon: impl FnOnce() -> io::Result<()>,
) -> io::Result<RestoreOutcome> {
    let _ = (
        request,
        seams.stage_set,
        seams.stage_companion,
        seams.probe_version,
        verify_restart_target,
        start_daemon,
    );
    Err(io::Error::other("restore execution is not implemented"))
}
