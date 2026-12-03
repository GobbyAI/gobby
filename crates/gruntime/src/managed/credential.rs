//! Managed-execution database credentials: Python's `ManagedCredentialManager`
//! (src/gobby/storage/managed_credentials.py) over the auth-schema SQL functions (D19).
//!
//! Inert stub of the public API. Every function returns a fixed error or an empty value and
//! touches neither the hub nor the filesystem; plan commit 7 implements them.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use gobby_core::postgres_pool::Pool;
use uuid::Uuid;

/// Python's `CredentialIssuanceError`, `CredentialAuthorizationError` and the `ValueError`s the
/// manager raises before any hub call. The variants carry no value from the hub or a DSN.
#[derive(Debug, thiserror::Error)]
pub enum CredentialError {
    /// A scoped role could not be issued and materialized safely.
    #[error("managed credential issuance failed")]
    Issuance,
    /// The hub refused the principal binding (`23505` or `42501`).
    #[error("managed execution access is not authorized")]
    Authorization,
    /// A request the manager refuses before any hub call.
    #[error("{0}")]
    InvalidRequest(&'static str),
}

/// The managed owner kinds `issue` accepts (`issue_principal` and `issue_tool_principal`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnerKind {
    AgentRun,
    ToolChat,
}

/// Python's `ManagedCredential`: secret-free identity and lifecycle metadata for a scoped role.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedCredential {
    pub managed_execution_id: Uuid,
    pub role_name: String,
    pub credential_generation: i32,
    pub issued_at: SystemTime,
    pub expires_at: SystemTime,
    pub bootstrap_path: PathBuf,
}

/// Python's `MaintenanceCredential`: the maintenance role and the DSN its grant carries. The DSN
/// holds the role password, so the type has no `Debug`.
pub struct MaintenanceCredential {
    pub credential: ManagedCredential,
    dsn: String,
}

impl MaintenanceCredential {
    pub fn dsn(&self) -> &str {
        &self.dsn
    }
}

/// Python's `RevocationOutcome`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RevocationOutcome {
    pub completed: bool,
    pub revoked_count: i32,
    pub retry_recorded: bool,
    pub failure_code: Option<String>,
}

/// The arguments of Python's `ManagedCredentialManager.issue`.
#[derive(Debug, Clone, Copy)]
pub struct IssueRequest<'a> {
    pub managed_execution_id: Uuid,
    pub owner_kind: OwnerKind,
    pub session_id: Uuid,
    pub agent_run_id: Option<Uuid>,
    pub expires_at: SystemTime,
    pub requested_project_path: Option<&'a str>,
}

/// The arguments of Python's `ManagedCredentialManager.issue_maintenance`.
#[derive(Debug, Clone, Copy)]
pub struct MaintenanceRequest {
    pub managed_execution_id: Uuid,
    pub project_id: Uuid,
    pub expires_at: SystemTime,
    pub code_overlay_project_id: Option<Uuid>,
}

/// The fields `_materialize_bootstrap` writes to `<runtime_root>/<execution>/bootstrap.json`.
/// `scoped_dsn` holds the role password, so the type has no `Debug`.
#[derive(Clone, Copy)]
pub struct Bootstrap<'a> {
    pub managed_execution_id: Uuid,
    pub role_name: &'a str,
    pub credential_generation: i32,
    pub expires_at: SystemTime,
    pub scoped_dsn: &'a str,
}

/// Python's `ManagedCredentialManager` for one machine: the hub pool, the hub conninfo the scoped
/// DSNs are built from (Python's `HubDatabase.conninfo`), and the managed runtime root.
pub struct ManagedCredentials {
    pool: Arc<Pool>,
    hub_conninfo: String,
    machine_id: Uuid,
    runtime_root: PathBuf,
}

impl ManagedCredentials {
    pub fn new(
        pool: Arc<Pool>,
        hub_conninfo: String,
        machine_id: Uuid,
        runtime_root: PathBuf,
    ) -> Self {
        Self {
            pool,
            hub_conninfo,
            machine_id,
            runtime_root,
        }
    }

    /// Stub: the context commit 7 issues and revokes through.
    fn inert(&self) -> CredentialError {
        let _ = (
            &self.pool,
            &self.hub_conninfo,
            self.machine_id,
            &self.runtime_root,
        );
        CredentialError::Issuance
    }

    /// `issue`: `issue_principal` (agent_run) or `issue_tool_principal` (tool_chat), then the
    /// bootstrap; any failure after the role exists revokes it (`issuance-rollback`).
    pub async fn issue(
        &self,
        _request: IssueRequest<'_>,
    ) -> Result<ManagedCredential, CredentialError> {
        Err(self.inert())
    }

    /// `issue_maintenance`: `issue_maintenance_principal`, then the bootstrap.
    pub async fn issue_maintenance(
        &self,
        _request: MaintenanceRequest,
    ) -> Result<MaintenanceCredential, CredentialError> {
        Err(self.inert())
    }

    /// `revoke`: `revoke_principal(execution, generation)`, or `force_revoke_principal` for the
    /// `operator-forced` reason, which refuses a generation.
    pub async fn revoke(
        &self,
        _managed_execution_id: Uuid,
        _generation: Option<i32>,
        _reason: &str,
    ) -> Result<RevocationOutcome, CredentialError> {
        let _ = self.inert();
        Ok(RevocationOutcome::default())
    }

    /// `force_revoke`: `revoke(execution, reason="operator-forced")`.
    pub async fn force_revoke(
        &self,
        _managed_execution_id: Uuid,
    ) -> Result<RevocationOutcome, CredentialError> {
        let _ = self.inert();
        Ok(RevocationOutcome::default())
    }

    /// `release_forced_revocation`.
    pub async fn release_forced_revocation(
        &self,
        _managed_execution_id: Uuid,
    ) -> Result<bool, CredentialError> {
        let _ = self.inert();
        Ok(false)
    }

    /// `get_live_binding_generation`: the one current binding from `managed_binding_states`.
    pub async fn live_binding_generation(
        &self,
        _managed_execution_id: Uuid,
    ) -> Result<Option<i32>, CredentialError> {
        let _ = self.inert();
        Ok(None)
    }
}

/// `_scoped_dsn`: the hub conninfo with the role, its password and the execution's
/// `application_name`, rendered as `make_conninfo("", **parsed)`.
pub fn scoped_dsn(
    _hub_conninfo: &str,
    _role_name: &str,
    _password: &str,
    _managed_execution_id: Uuid,
) -> Result<String, CredentialError> {
    Err(CredentialError::Issuance)
}

/// `_materialize_bootstrap`: the private runtime directories and the atomically replaced
/// `bootstrap.json`. Returns the bootstrap path.
pub fn materialize_bootstrap(
    _runtime_root: &Path,
    _bootstrap: &Bootstrap<'_>,
) -> Result<PathBuf, CredentialError> {
    Err(CredentialError::Issuance)
}
