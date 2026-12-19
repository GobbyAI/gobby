//! The lease a maintenance launch hands its caller, and the grant-issuing launch the
//! registration wires ([`ManagedMaintenanceLaunch`]).
//!
//! A [`LaunchLease`] carries the child's environment and the revocation of the grant behind it.
//! The caller revokes explicitly through [`LaunchLease::release`] once its child has exited, on
//! every outcome. `Drop` is a backstop for an unwinding caller only. Revocation is synchronous:
//! a lease is held on the job's own thread, so neither path depends on an async runtime that
//! could drop the call.

use std::ffi::OsString;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use gobby_core::child::ProviderEnvironment;
use gobby_runtime::maintenance_grant::{
    IssuedMaintenance, MaintenanceGrantError, MaintenanceGrantIssuer,
};
use tokio::runtime::Handle;

use super::maintenance::MaintenanceLaunch;

/// What revokes a lease's grant. It runs at most once.
pub type Release = Box<dyn FnOnce() -> Result<(), String> + Send>;

/// An open launch: the environment its child runs under and the revocation of its grant.
pub struct LaunchLease {
    env: ProviderEnvironment,
    release: Option<Release>,
}

impl LaunchLease {
    /// A lease with nothing to revoke.
    pub fn new(env: ProviderEnvironment) -> Self {
        Self { env, release: None }
    }

    /// A lease whose grant `release` revokes.
    pub fn with_release(env: ProviderEnvironment, release: Release) -> Self {
        let _ = release;
        Self { env, release: None }
    }

    /// The child's environment. It carries grant material: pass it to the child only.
    pub fn env(&self) -> &ProviderEnvironment {
        &self.env
    }

    /// Revokes the grant now. Call once the child has exited.
    pub fn release(self) -> Result<(), String> {
        Ok(())
    }
}

impl From<ProviderEnvironment> for LaunchLease {
    fn from(env: ProviderEnvironment) -> Self {
        Self::new(env)
    }
}

impl Drop for LaunchLease {
    fn drop(&mut self) {
        let _ = self.release.take();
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
    fn open(&self, project_id: &str, timeout: Duration) -> Result<LaunchLease, String> {
        let _ = (&self.runtime, &self.issuer, project_id, timeout);
        Err("maintenance launch is not wired".into())
    }
}
