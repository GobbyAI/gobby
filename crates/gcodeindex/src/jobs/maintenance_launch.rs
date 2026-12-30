//! The lease a maintenance launch hands its caller, and the grant-issuing launch the
//! registration wires ([`ManagedMaintenanceLaunch`]).
//!
//! A [`LaunchLease`] carries the child's environment and the revocation of the grant behind it.
//! The caller revokes explicitly through [`LaunchLease::release`] once its child has exited, on
//! every outcome. `Drop` is a backstop for an unwinding caller only.
//!
//! Issue and revoke run as tasks spawned on the daemon's runtime, which owns them to
//! completion, and the calling thread waits on a channel. Nothing calls `Handle::block_on`, so
//! no call can panic as a nested runtime, whether it comes from a job's own std thread
//! (jobs/run.rs) or a blocking-pool thread inside the runtime's context. No async task holds a
//! lease: every maintenance job runs on its own std thread. The wait is bounded, so even a lease
//! dropped on a runtime thread cannot hang; its spawned revoke still runs once that thread
//! yields, and the grant's server-side deadline covers a revoke that never runs.

use std::ffi::OsString;
use std::fmt;
use std::sync::{Arc, mpsc};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gobby_core::child::ProviderEnvironment;
use gobby_runtime::maintenance_grant::{
    IssuedMaintenance, MaintenanceGrantError, MaintenanceGrantIssuer,
};
use tokio::runtime::Handle;

use super::maintenance::MaintenanceLaunch;

/// How long a release waits for its revoke before reporting it unfinished.
pub const REVOKE_WAIT: Duration = Duration::from_secs(30);

/// What revokes a lease's grant. It runs at most once.
pub type Release = Box<dyn FnOnce() -> Result<(), String> + Send>;

/// An open launch: the environment its child runs under and the revocation of its grant.
pub struct LaunchLease {
    env: ProviderEnvironment,
    release: Option<Release>,
    expires_at: Option<SystemTime>,
    managed_project_id: Option<String>,
}

impl LaunchLease {
    /// A lease with nothing to revoke.
    pub fn new(env: ProviderEnvironment) -> Self {
        Self {
            env,
            release: None,
            expires_at: None,
            managed_project_id: None,
        }
    }

    /// A lease whose grant `release` revokes.
    pub fn with_release(env: ProviderEnvironment, release: Release) -> Self {
        Self {
            env,
            release: Some(release),
            expires_at: None,
            managed_project_id: None,
        }
    }

    /// The child's environment. It carries grant material: pass it to the child only.
    pub fn env(&self) -> &ProviderEnvironment {
        &self.env
    }

    pub(super) fn expires_at(&self) -> Option<SystemTime> {
        self.expires_at
    }

    /// Revokes the grant now. Call once the child has exited. The error names the project at
    /// most, never grant material.
    pub fn release(mut self) -> Result<(), String> {
        match self.release.take() {
            Some(release) => release(),
            None => Ok(()),
        }
    }
}

impl From<ProviderEnvironment> for LaunchLease {
    fn from(env: ProviderEnvironment) -> Self {
        Self::new(env)
    }
}

impl Drop for LaunchLease {
    /// The backstop for a caller that unwinds before its explicit release. It never panics: a
    /// failed or panicking revoke is logged with fixed diagnostics.
    fn drop(&mut self) {
        let Some(release) = self.release.take() else {
            return;
        };
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(release)) {
            Ok(Ok(())) => {}
            Ok(Err(_)) => match &self.managed_project_id {
                Some(project_id) => tracing::warn!(
                    "Maintenance launch lease dropped: revocation failed for project {project_id}"
                ),
                None => tracing::warn!("Maintenance launch lease dropped: revocation failed"),
            },
            Err(_) => tracing::warn!("Maintenance launch lease dropped: its revocation panicked"),
        }
    }
}

impl fmt::Debug for LaunchLease {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LaunchLease")
            .field("env", &"<redacted>")
            .field("release", &self.release.is_some())
            .finish()
    }
}

/// What a managed launch issues and revokes. Production is gruntime's
/// [`MaintenanceGrantIssuer`], passed through unchanged; its database behaviour is witnessed in
/// gruntime/tests/maintenance_grant.rs. The seam lets the launch's own rows drive a recording
/// issuer.
pub trait MaintenanceIssuer: Send + Sync + 'static {
    /// One open execution, handed back to [`revoke`](Self::revoke).
    type Issued: Send + 'static;
    /// An issue or revoke failure. Its text may name hub material, so the launch redacts it.
    type Error: fmt::Display;

    fn open(
        &self,
        project_id: &str,
        deadline: Duration,
    ) -> impl Future<Output = Result<Self::Issued, Self::Error>> + Send;

    /// The child's environment for an open execution.
    fn env(issued: &Self::Issued) -> ProviderEnvironment;

    fn expires_at(_issued: &Self::Issued) -> Option<SystemTime> {
        None
    }

    fn revoke(&self, issued: Self::Issued) -> impl Future<Output = Result<(), Self::Error>> + Send;
}

impl MaintenanceIssuer for MaintenanceGrantIssuer {
    type Issued = IssuedMaintenance;
    type Error = MaintenanceGrantError;

    fn open(
        &self,
        project_id: &str,
        deadline: Duration,
    ) -> impl Future<Output = Result<IssuedMaintenance, MaintenanceGrantError>> + Send {
        MaintenanceGrantIssuer::open(self, project_id, deadline)
    }

    fn env(issued: &IssuedMaintenance) -> ProviderEnvironment {
        issued
            .env()
            .iter()
            .map(|(key, value)| (OsString::from(key), OsString::from(value)))
            .collect()
    }

    fn expires_at(issued: &IssuedMaintenance) -> Option<SystemTime> {
        Some(UNIX_EPOCH + Duration::from_secs(issued.expires_at().try_into().unwrap_or_default()))
    }

    fn revoke(
        &self,
        issued: IssuedMaintenance,
    ) -> impl Future<Output = Result<(), MaintenanceGrantError>> + Send {
        MaintenanceGrantIssuer::revoke(self, issued)
    }
}

/// The grant-issuing launch: each open issues a maintenance principal bound to the project,
/// and its lease revokes it.
pub struct ManagedMaintenanceLaunch<I: MaintenanceIssuer = MaintenanceGrantIssuer> {
    runtime: Handle,
    issuer: Arc<I>,
}

impl<I: MaintenanceIssuer> ManagedMaintenanceLaunch<I> {
    pub fn new(runtime: Handle, issuer: Arc<I>) -> Self {
        Self { runtime, issuer }
    }
}

impl<I: MaintenanceIssuer> MaintenanceLaunch for ManagedMaintenanceLaunch<I> {
    /// Issues a grant for `project_id` whose deadline is `timeout`, waiting up to `timeout`
    /// for the issue. An issue that finishes after the wait gave up is revoked at once.
    fn open(&self, project_id: &str, timeout: Duration) -> Result<LaunchLease, String> {
        // No buffer: a send succeeds only into a waiting receiver. A buffered grant sent as the
        // wait ends would be dropped with the channel, unrevoked.
        let (sent, received) = mpsc::sync_channel(0);
        let issuer = Arc::clone(&self.issuer);
        let project = project_id.to_owned();
        self.runtime.spawn(async move {
            let issued = issuer.open(&project, timeout).await.map_err(drop);
            if let Err(mpsc::SendError(Ok(abandoned))) = sent.send(issued)
                && issuer.revoke(abandoned).await.is_err()
            {
                tracing::warn!("Maintenance grant for {project} was abandoned and not revoked");
            }
        });
        let issued = match received.recv_timeout(timeout) {
            Ok(Ok(issued)) => issued,
            Ok(Err(())) => {
                return Err(format!(
                    "maintenance grant issue failed for project {project_id}"
                ));
            }
            Err(_) => {
                return Err(format!(
                    "maintenance grant issue did not finish for project {project_id}"
                ));
            }
        };
        let env = I::env(&issued);
        let expires_at = I::expires_at(&issued);
        let runtime = self.runtime.clone();
        let issuer = Arc::clone(&self.issuer);
        let project = project_id.to_owned();
        let mut lease = LaunchLease::with_release(
            env,
            Box::new(move || {
                let (sent, received) = mpsc::sync_channel(1);
                runtime.spawn(async move {
                    let _ = sent.send(issuer.revoke(issued).await.is_ok());
                });
                match received.recv_timeout(REVOKE_WAIT) {
                    Ok(true) => Ok(()),
                    Ok(false) => Err(format!(
                        "maintenance grant revocation failed for project {project}"
                    )),
                    Err(_) => Err(format!(
                        "maintenance grant revocation did not finish for project {project}"
                    )),
                }
            }),
        );
        lease.expires_at = expires_at;
        lease.managed_project_id = gobby_core::session_ref::python_uuid(project_id);
        Ok(lease)
    }
}
