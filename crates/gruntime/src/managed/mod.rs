//! The managed core: scoped managed-execution credentials, their bootstrap files and the
//! managed launch grant.

mod bootstrap;
mod capability;
mod credential;
mod launch;
mod rotation;

pub use bootstrap::{Bootstrap, materialize_bootstrap};
pub use credential::{
    CredentialError, IssueRequest, MaintenanceCredential, MaintenanceRequest, ManagedCredential,
    ManagedCredentials, OwnerKind, RevocationOutcome, scoped_dsn,
};
pub use launch::{
    GrantRewrite, LaunchError, LaunchRequest, ManagedLaunch, materialize_managed_launch,
    rewrite_managed_grant_file, write_grant_file,
};
pub use rotation::{
    GrantSigning, NoProbe, ProbeFuture, ReuseRequest, RotationContext, RotationError,
    RotationPoint, RotationProbe,
};
