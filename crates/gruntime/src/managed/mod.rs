//! The managed core: scoped managed-execution credentials and their bootstrap files.

mod bootstrap;
mod credential;

pub use bootstrap::{Bootstrap, materialize_bootstrap};
pub use credential::{
    CredentialError, IssueRequest, MaintenanceCredential, MaintenanceRequest, ManagedCredential,
    ManagedCredentials, OwnerKind, RevocationOutcome, scoped_dsn,
};
