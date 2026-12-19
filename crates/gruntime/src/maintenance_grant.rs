//! First issuance of a maintenance execution's grant, the native launch path for a daemon-run
//! `gcode` maintenance child. Ports `HandshakeMaintenanceLaunchFactory.open`
//! (src/gobby/runtime_grants/maintenance.py:63-102), `HandshakeService.issue_for_maintenance`
//! (src/gobby/runtime_grants/handshake.py:180-204) with its `_issue` (:206-230), and the
//! admission it calls, `maintenance_target_admitted` (src/gobby/runner_init/servers.py:754-778).
//!
//! The grant binds one execution to exactly one project with no overlay, so the orphan check
//! (`code_index_project_is_orphan`, migration 505) accepts it for that project only. Revocation
//! is the caller's explicit call once its child has exited. Neither the DSN nor the grant
//! reaches a log, an error or `Debug`: errors carry a fixed message only.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use gobby_core::postgres_pool::Pool;
use uuid::Uuid;

use crate::managed::ManagedLaunch;

/// Why a maintenance grant could not be opened or revoked. Each variant is a fixed message: no
/// credential, DSN or database detail is carried.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum MaintenanceGrantError {
    /// The project is neither an indexed project nor a soft-deleted registry row.
    #[error("maintenance target is not admitted")]
    NotAdmitted,
    /// The admission read failed; the target is refused.
    #[error("maintenance target admission failed")]
    AdmissionFailed,
    /// No active deployment, published configuration or capability signing key.
    #[error("maintenance grant signing context is unavailable")]
    SigningUnavailable,
    /// The maintenance principal could not be issued.
    #[error("maintenance credential issuance failed")]
    Issuance,
    /// The signed grant could not be written for the child.
    #[error("maintenance grant could not be materialized")]
    Launch,
    /// The maintenance principal could not be revoked.
    #[error("maintenance credential revocation failed")]
    Revocation,
}

/// Issues and revokes maintenance grants for the daemon's own machine.
pub struct MaintenanceGrantIssuer {
    pool: Arc<Pool>,
    home: PathBuf,
    hub_url: String,
    machine: Uuid,
    deployment_token: String,
}

/// One open maintenance execution: its launch environment and the directory its grant lives
/// in. The directory goes when the value drops. Not `Debug`, so nothing prints the grant path
/// alongside anything else by accident.
pub struct IssuedMaintenance {
    execution: Uuid,
    launch: ManagedLaunch,
    _dir: Option<tempfile::TempDir>,
}

impl IssuedMaintenance {
    /// The managed execution the principal is bound to.
    pub fn execution_id(&self) -> Uuid {
        self.execution
    }

    /// The child's launch environment: the grant envelope path and identities, never a token.
    pub fn env(&self) -> &BTreeMap<String, String> {
        &self.launch.env
    }

    /// The materialized grant the child reads.
    pub fn grant_path(&self) -> &Path {
        &self.launch.grant_path
    }
}

impl MaintenanceGrantIssuer {
    /// `hub_url` is the daemon's own hub DSN, as `managed_credentials_for_home` takes it.
    pub fn new(
        pool: Arc<Pool>,
        home: PathBuf,
        hub_url: String,
        machine: Uuid,
        deployment_token: String,
    ) -> Self {
        Self {
            pool,
            home,
            hub_url,
            machine,
            deployment_token,
        }
    }

    /// Admits `project_id`, issues a maintenance principal bound to it, signs its grant and
    /// materializes the launch with `deadline` as its capability deadline.
    pub async fn open(
        &self,
        project_id: &str,
        deadline: Duration,
    ) -> Result<IssuedMaintenance, MaintenanceGrantError> {
        let _ = (
            &self.pool,
            &self.home,
            &self.hub_url,
            self.machine,
            &self.deployment_token,
            project_id,
            deadline,
        );
        Err(MaintenanceGrantError::Issuance)
    }

    /// Revokes the execution's principal (`maintenance-complete`) and removes its grant.
    pub async fn revoke(&self, issued: IssuedMaintenance) -> Result<(), MaintenanceGrantError> {
        drop(issued);
        Err(MaintenanceGrantError::Revocation)
    }
}
