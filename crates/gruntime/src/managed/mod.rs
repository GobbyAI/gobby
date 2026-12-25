//! The managed core: scoped managed-execution credentials, their bootstrap files and the
//! managed launch grant.

mod bootstrap;
#[cfg(unix)]
mod capability;
mod credential;
mod fromisoformat;
mod launch;
mod maintenance;
mod retry;
mod rotation;
mod sweep;

pub use bootstrap::{Bootstrap, materialize_bootstrap};
pub use credential::{
    CredentialError, HubOutage, IssueRequest, MaintenanceCredential, MaintenanceRequest,
    ManagedCredential, ManagedCredentials, OwnerKind, RevocationOutcome, is_pool_unavailable,
    scoped_dsn,
};
pub use launch::{
    GrantRewrite, LaunchError, LaunchRequest, ManagedLaunch, materialize_managed_launch,
    rewrite_managed_grant_file, write_grant_file,
};
pub use maintenance::{MaintenanceRenewal, renew_maintenance};
pub use retry::{OwnedGrantSigning, ROTATION_RETRY_DELAYS, issue_managed_with_retry};
pub(crate) use rotation::{CurrentBinding, current_binding};
pub use rotation::{
    GrantSigning, NoProbe, ProbeFuture, ReuseRequest, RotationContext, RotationError,
    RotationPoint, RotationProbe,
};
pub use sweep::{
    RotationOutcome, SWEEP_APPLICATION_NAME, SweepError, rotate_due, rotate_due_on_hub,
};
