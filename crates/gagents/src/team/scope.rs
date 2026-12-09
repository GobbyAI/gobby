//! A team's spawn scope and membership: the spawn guard, the pod authority checks and the three
//! membership readers other owners call.

use super::records::{SeatTarget, TeamBinding, TeamReads};
use super::{BoxFut, TeamError, TeamReadFailure};

/// The verified spawning session's facts the spawn guard reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpawnCaller {
    pub session_id: String,
    pub external_id: String,
    pub project_id: Option<String>,
    pub machine_id: Option<String>,
}

/// The spawn guard's port: the team reads plus the main checkout root and path resolution.
pub trait SpawnScope: TeamReads {
    /// The project's main checkout root on `machine_id`. A missing machine or checkout is the
    /// owner's refusal, which the guard passes through unchanged.
    fn main_checkout_root<'a>(
        &'a self,
        project_id: &'a str,
        machine_id: Option<&'a str>,
    ) -> BoxFut<'a, Result<String, TeamError>>;

    /// A path resolved as Python's non-strict `Path.resolve` resolves it.
    fn resolve_path<'a>(&'a self, path: &'a str) -> BoxFut<'a, Result<String, TeamReadFailure>>;
}

/// Refuse a seat spawn by a team runbook that would leave its admitted team.
///
/// `Ok(())` also covers a caller whose runbook declares no admission step.
pub async fn check_team_spawn<P: SpawnScope + ?Sized>(
    _ports: &P,
    _caller: &SpawnCaller,
    _target: &SeatTarget,
) -> Result<(), TeamError> {
    // Red: inert until the green.
    Err(TeamError::Read(TeamReadFailure))
}

/// The admitted team whose runbook launched this seat, or None outside any team.
///
/// A parent whose binding refuses or is absent is skipped; only a port failure surfaces.
pub async fn seat_team<R: TeamReads + ?Sized>(
    _reads: &R,
    _session_id: &str,
) -> Result<Option<TeamBinding>, TeamReadFailure> {
    // Red: inert until the green.
    Ok(None)
}

/// The task's own live team, or its containing epic team for a primary leaf.
pub async fn task_team<R: TeamReads + ?Sized>(
    _reads: &R,
    _task_id: &str,
) -> Result<Option<TeamBinding>, TeamError> {
    // Red: inert until the green.
    Ok(None)
}

/// A bound manager's own team, or one of its open leaf pods.
pub async fn managed_task_team<R: TeamReads + ?Sized>(
    _reads: &R,
    _caller_id: &str,
    _task_id: &str,
) -> Result<Option<TeamBinding>, TeamError> {
    // Red: inert until the green.
    Ok(None)
}

/// The parent epic team, when its bound manager admits a pod for an unclaimed open leaf.
pub async fn pod_parent<R: TeamReads + ?Sized>(
    _reads: &R,
    _caller_id: &str,
    _task_id: &str,
    _parent_id: &str,
) -> Result<TeamBinding, TeamError> {
    // Red: inert until the green.
    Err(TeamError::Read(TeamReadFailure))
}

/// The admitted pod `team_id`, when the epic's bound manager relaunches its seats.
pub async fn pod_relaunch<R: TeamReads + ?Sized>(
    _reads: &R,
    _caller_id: &str,
    _task_id: &str,
    _team_id: &str,
    _parent_id: Option<&str>,
) -> Result<TeamBinding, TeamError> {
    // Red: inert until the green.
    Err(TeamError::Read(TeamReadFailure))
}
