//! A whole restore run: `run_restore` in `src/gobby/install/bin_restore.py`.
//!
//! Nothing here stops or starts a process. The caller supplies the start check, the stop, the
//! restart-target check and the start as closures; every refusal before the stop changes
//! nothing under the bin directory and never calls the stop.

use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::time::SystemTime;

use super::{
    RestoreExecution, RestoreOutcome, RestoreReleaseRequest, RestoreRequest, RestoreSource,
    RestoreStage, execute_restore, preflight_restore_release, stage_admitted_restore,
};
use crate::installed_set::promotion::release::ReleaseIdentity;

#[cfg(all(test, unix))]
mod tests;

/// The trusted inputs of a restore run. The caller reads the source identities and the source
/// commits from the admitted generation manifest.
pub struct RestoreRun<'a> {
    pub request: RestoreRequest<'a>,
    pub source: RestoreSource<'a>,
    pub source_identities: &'a BTreeMap<&'a str, &'a str>,
    pub source_commits: &'a BTreeMap<&'a str, &'a str>,
}

/// Put a generation's members back as the installed binaries and start the daemon.
///
/// `start_refusal` checks the start against a copy of the restored gdaemon, or `None` when
/// gdaemon is not restored; `stop_daemon` reports whether the daemon stopped.
pub fn run_restore(
    run: RestoreRun<'_>,
    start_refusal: impl FnOnce(Option<&Path>) -> Option<String>,
    stop_daemon: impl FnOnce() -> bool,
    verify_restart_target: impl FnOnce(&Path) -> io::Result<()>,
    start_daemon: impl FnOnce() -> io::Result<()>,
) -> io::Result<RestoreOutcome> {
    let RestoreRun {
        request,
        source,
        source_identities,
        source_commits,
    } = run;
    let plan = Plan {
        generation_id: request.generation_id,
        hold_token: request.hold_token,
        now: request.now,
        source_commits,
    };
    let (hold_token, now) = (request.hold_token, request.now);
    run_with(
        plan,
        || stage_admitted_restore(request, source),
        |stage| {
            preflight_restore_release(RestoreReleaseRequest {
                stage,
                source_identities,
                hold_token,
                now,
            })
        },
        start_refusal,
        stop_daemon,
        |execution| execute_restore(execution, verify_restart_target, start_daemon),
    )
}

/// What the execution needs beyond the stage and the admitted releases.
struct Plan<'a> {
    generation_id: &'a str,
    hold_token: Option<&'a str>,
    now: SystemTime,
    source_commits: &'a BTreeMap<&'a str, &'a str>,
}

fn run_with(
    plan: Plan<'_>,
    stage: impl FnOnce() -> Result<RestoreStage, String>,
    admit_releases: impl FnOnce(
        &RestoreStage,
    ) -> Result<BTreeMap<&'static str, ReleaseIdentity>, String>,
    start_refusal: impl FnOnce(Option<&Path>) -> Option<String>,
    stop_daemon: impl FnOnce() -> bool,
    execute: impl FnOnce(RestoreExecution<'_>) -> io::Result<RestoreOutcome>,
) -> io::Result<RestoreOutcome> {
    let _ = (
        plan.generation_id,
        plan.hold_token,
        plan.now,
        plan.source_commits,
        stage,
        admit_releases,
        start_refusal,
        stop_daemon,
        execute,
    );
    Err(io::Error::other("restore run is not implemented"))
}
