//! A whole restore run: `run_restore` in `src/gobby/install/bin_restore.py`.
//!
//! Nothing here stops or starts a process. The caller supplies the start check, the stop, the
//! restart-target check and the start as closures; every refusal before the stop changes
//! nothing under the bin directory and never calls the stop.

use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::time::SystemTime;

use serde_json::Value;

use super::{
    RestoreExecution, RestoreOutcome, RestoreReleaseRequest, RestoreRequest, RestoreSource,
    RestoreStage, execute_restore, preflight_restore_release, stage_admitted_restore,
};
use crate::installed_set::native_bin_name;
use crate::installed_set::promotion::release::ReleaseIdentity;
use crate::installed_set::promotion::signing::{
    CodesignIdentity, IdentityRefusal, resolve_codesign_identity,
};

#[cfg(all(test, unix))]
mod tests;

/// The trusted inputs of a restore run. Provenance is read during admission and carried with
/// the staged artifacts.
pub struct RestoreRun<'a> {
    pub request: RestoreRequest<'a>,
    pub source: RestoreSource<'a>,
}

/// Put a generation's members back as the installed binaries and start the daemon.
///
/// `start_refusal` checks the start against a copy of the restored gdaemon, or `None` when
/// gdaemon is not restored. It also receives the admitted generation's schema identity.
/// `stop_daemon` reports whether the daemon stopped.
pub fn run_restore(
    run: RestoreRun<'_>,
    start_refusal: impl FnOnce(Option<&Path>, &Value) -> Option<String>,
    stop_daemon: impl FnOnce() -> bool,
    verify_restart_target: impl FnOnce(&Path) -> io::Result<()>,
    start_daemon: impl FnOnce() -> io::Result<()>,
) -> io::Result<RestoreOutcome> {
    let RestoreRun { request, source } = run;
    let plan = Plan {
        generation_id: request.generation_id,
        hold_token: request.hold_token,
        now: request.now,
    };
    let (hold_token, now) = (request.hold_token, request.now);
    run_with(
        plan,
        || stage_admitted_restore(request, source),
        |stage| {
            let source_identities = stage
                .metadata
                .source_identities
                .iter()
                .map(|(&name, value)| (name, value.as_str()))
                .collect();
            preflight_restore_release(RestoreReleaseRequest {
                stage,
                source_identities: &source_identities,
                hold_token,
                now,
            })
        },
        start_refusal,
        resolve_codesign_identity,
        stop_daemon,
        |execution| execute_restore(execution, verify_restart_target, start_daemon),
    )
}

/// What the execution needs beyond the stage and the admitted releases.
struct Plan<'a> {
    generation_id: &'a str,
    hold_token: Option<&'a str>,
    now: SystemTime,
}

fn run_with(
    plan: Plan<'_>,
    stage: impl FnOnce() -> Result<RestoreStage, String>,
    admit_releases: impl FnOnce(
        &RestoreStage,
    ) -> Result<BTreeMap<&'static str, ReleaseIdentity>, String>,
    start_refusal: impl FnOnce(Option<&Path>, &Value) -> Option<String>,
    resolve_identity: impl FnOnce() -> Result<Option<CodesignIdentity>, IdentityRefusal>,
    stop_daemon: impl FnOnce() -> bool,
    execute: impl FnOnce(RestoreExecution<'_>) -> io::Result<RestoreOutcome>,
) -> io::Result<RestoreOutcome> {
    let refused = |refusal: String| io::Error::other(format!("refusing to restore: {refusal}"));
    // Read once, first, so a refused key leaves no stage behind. The execution signs with this
    // value even if the file changes after the stop.
    let identity = resolve_identity().map_err(|refusal| refused(refusal.to_string()))?;
    // A dropped stage removes its directory unless one of its copies has run; a kept stage is
    // swept after an hour.
    let stage = stage().map_err(refused)?;
    let releases = admit_releases(&stage).map_err(refused)?;
    let candidate = stage
        .members()
        .iter()
        .any(|member| member.name == "gdaemon")
        .then(|| stage.directory().join(native_bin_name("gdaemon")));
    if let Some(refusal) = start_refusal(candidate.as_deref(), &stage.metadata.schema_identity) {
        return Err(refused(refusal));
    }
    if !stop_daemon() {
        return Err(io::Error::other(
            "the daemon did not stop, so nothing was replaced",
        ));
    }
    let source_commits = stage
        .metadata
        .source_commits
        .iter()
        .map(|(&name, value)| (name, value.as_str()))
        .collect();
    execute(RestoreExecution {
        stage: &stage,
        generation_id: plan.generation_id,
        releases: &releases,
        source_commits: &source_commits,
        hold_token: plan.hold_token,
        now: plan.now,
        identity: identity.as_ref(),
    })
}
