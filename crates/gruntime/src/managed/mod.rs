//! The managed core: scoped managed-execution credentials and their bootstrap files.

mod credential;

pub use credential::{
    Bootstrap, CredentialError, IssueRequest, MaintenanceCredential, MaintenanceRequest,
    ManagedCredential, ManagedCredentials, OwnerKind, RevocationOutcome, materialize_bootstrap,
    scoped_dsn,
};
