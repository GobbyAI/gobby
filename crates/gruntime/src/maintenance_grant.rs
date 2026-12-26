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

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gobby_core::capability_signing_key::read_capability_signing_key;
use gobby_core::grant::presentation::sign_grant;
use gobby_core::grant::{
    EXPECTED_API_CONTRACT, GRANT_VERSION, GrantBundle, GrantDeployment, GrantPrincipal,
    PostgresCapability, PrincipalKind, expected_schema_identity,
};
use gobby_core::postgres_pool::{FenceCapture, Pool};
use uuid::Uuid;

use crate::capabilities::capabilities_from_snapshot;
use crate::config::{ActiveState, active_state};
use crate::grant::{Fence, read_fence, unix_now};
use crate::grant_lifetime::{grant_lifetime, grant_lifetime_seconds};
use crate::handshake::{active_secrets, hub_conninfo, managed_runtime_root};
use crate::managed::{
    LaunchRequest, MaintenanceCredential, MaintenanceRequest, ManagedCredentials, ManagedLaunch,
    materialize_managed_launch,
};
use crate::secrets::SecretStore;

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
    /// Private managed launch files require platform support.
    #[error("maintenance grant materialization is unsupported on this platform")]
    UnsupportedPlatform,
    /// The maintenance principal could not be revoked.
    #[error("maintenance credential revocation failed")]
    Revocation,
}

/// Issues and revokes maintenance grants for the daemon's own machine.
pub struct MaintenanceGrantIssuer {
    pool: Arc<Pool>,
    authority: FenceCapture,
    home: PathBuf,
    hub_url: String,
    machine: Uuid,
    deployment_token: String,
    /// `_issue`'s per-principal locks, keyed by project: kind and machine are fixed here.
    locks: Mutex<HashMap<Uuid, Arc<tokio::sync::Mutex<()>>>>,
}

/// One open maintenance execution: its launch environment and the directory its grant lives
/// in. The directory goes when the value drops. Not `Debug`, so nothing prints the grant path
/// alongside anything else by accident.
pub struct IssuedMaintenance {
    expires_at: i64,
    execution: Uuid,
    launch: ManagedLaunch,
    _dir: Option<tempfile::TempDir>,
}

impl IssuedMaintenance {
    /// Expiry of the materialized grant, in Unix seconds.
    pub fn expires_at(&self) -> i64 {
        self.expires_at
    }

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
            authority: FenceCapture::current_for(&pool).unwrap_or_else(|| pool.capture_fence()),
            pool,
            home,
            hub_url,
            machine,
            deployment_token,
            locks: Mutex::default(),
        }
    }

    /// Admits `project_id`, issues a maintenance principal bound to it, signs its grant and
    /// materializes the launch with `deadline` as its capability deadline.
    ///
    /// Everything that can refuse without side effects (admission, the signing key, the
    /// published configuration and fence, the hub conninfo, the grant directory) runs before
    /// the principal is issued. Once it is issued, any failure revokes it before this returns
    /// (maintenance.py:93-101), and the directory goes with the error.
    ///
    /// A grant that is dropped without [`revoke`](Self::revoke) loses only its directory: its
    /// role still stops authenticating at the credential's expiry, at most
    /// `runtime_grant_lifetime_seconds` after issuance: `issue_maintenance_principal` creates
    /// the role `VALID UNTIL` that expiry (crates/gcore/assets/schema/baseline.sql:404-408).
    pub async fn open(
        &self,
        project_id: &str,
        deadline: Duration,
    ) -> Result<IssuedMaintenance, MaintenanceGrantError> {
        self.authority
            .clone()
            .scope(self.issue(project_id, deadline))
            .await
    }

    async fn issue(
        &self,
        project_id: &str,
        deadline: Duration,
    ) -> Result<IssuedMaintenance, MaintenanceGrantError> {
        if !self.authority.is_current() {
            return Err(MaintenanceGrantError::Issuance);
        }
        if !cfg!(unix) {
            return Err(MaintenanceGrantError::UnsupportedPlatform);
        }
        let project = self.admitted(project_id).await?;
        let signing_key = read_capability_signing_key(&self.home)
            .map_err(|_| MaintenanceGrantError::SigningUnavailable)?;
        let context = self.signing_context().await?;
        let credentials = self.credentials()?;
        let dir = grant_dir()?;

        // `_issue`'s lock (handshake.py:206-212): one issuance per (kind, machine, project).
        let lock = self.lock_for(project);
        let _held = lock.lock().await;
        if !self.authority.is_current() {
            return Err(MaintenanceGrantError::Issuance);
        }
        let execution = Uuid::new_v4();
        let issued = credentials
            .issue_maintenance(MaintenanceRequest {
                managed_execution_id: execution,
                project_id: project,
                expires_at: SystemTime::now() + grant_lifetime(&context.active),
                code_overlay_project_id: None,
            })
            .await
            .map_err(|_| MaintenanceGrantError::Issuance)?;

        let request = LaunchSigning {
            project_id,
            execution,
            machine: self.machine,
            token: &self.deployment_token,
            context: &context,
            signing_key: signing_key.as_bytes(),
            dir: dir.path(),
            home: &self.home,
            deadline,
        };
        match materialize(&request, issued) {
            Ok((launch, expires_at)) => Ok(IssuedMaintenance {
                expires_at,
                execution,
                launch,
                _dir: Some(dir),
            }),
            Err(error) => {
                // The original failure is the answer; a failed revoke has already warned.
                let _ = self.revoke_execution(&credentials, execution).await;
                drop(dir);
                Err(error)
            }
        }
    }

    /// Revokes the execution's principal (`maintenance-complete`) and removes its grant. The
    /// directory goes whether or not the revocation succeeded (maintenance.py:94-102).
    pub async fn revoke(&self, issued: IssuedMaintenance) -> Result<(), MaintenanceGrantError> {
        let revoked = match self.credentials() {
            Ok(credentials) => {
                self.authority
                    .clone()
                    .scope(self.revoke_execution(&credentials, issued.execution))
                    .await
            }
            Err(_) => {
                warn_revocation_failed(issued.execution);
                Err(MaintenanceGrantError::Revocation)
            }
        };
        drop(issued);
        revoked
    }

    async fn revoke_execution(
        &self,
        credentials: &ManagedCredentials,
        execution: Uuid,
    ) -> Result<(), MaintenanceGrantError> {
        if !self.authority.is_current() {
            warn_revocation_failed(execution);
            return Err(MaintenanceGrantError::Revocation);
        }
        revoke_execution(credentials, execution).await
    }

    /// `maintenance_target_admitted` (servers.py:754-778): an indexed project, or a soft-deleted
    /// registry row. A malformed id is refused before any SQL; a failed read refuses. Unlike
    /// Python's warning, the refusal logs neither the project nor the database error.
    async fn admitted(&self, project_id: &str) -> Result<Uuid, MaintenanceGrantError> {
        let project =
            Uuid::parse_str(project_id).map_err(|_| MaintenanceGrantError::NotAdmitted)?;
        let admitted = async {
            let client = self.pool.get().await.ok()?;
            client
                .query_opt(
                    "SELECT 1 FROM code_indexed_projects WHERE id = $1 \
                     UNION ALL \
                     SELECT 1 FROM projects WHERE id = $1 AND deleted_at IS NOT NULL \
                     LIMIT 1",
                    &[&project],
                )
                .await
                .ok()
                .map(|row| row.is_some())
        }
        .await;
        match admitted {
            Some(true) => Ok(project),
            Some(false) => Err(MaintenanceGrantError::NotAdmitted),
            None => {
                tracing::warn!(
                    target: "gobby.runtime",
                    "maintenance target admission query failed"
                );
                Err(MaintenanceGrantError::AdmissionFailed)
            }
        }
    }

    /// The deployment's fence and published configuration with its opened secrets: the
    /// signing context `_handshake_factory` builds (servers.py:690-713).
    async fn signing_context(&self) -> Result<SigningContext, MaintenanceGrantError> {
        let fence = read_fence(&self.pool, &self.deployment_token)
            .await
            .ok()
            .flatten()
            .filter(|fence| !fence.secret.is_empty())
            .ok_or(MaintenanceGrantError::SigningUnavailable)?;
        let active = active_state(&self.pool, &self.deployment_token)
            .await
            .ok()
            .flatten()
            .ok_or(MaintenanceGrantError::SigningUnavailable)?;
        let store = SecretStore::new(self.pool.clone(), self.home.clone());
        let secrets = active_secrets(&store, &self.deployment_token, &active)
            .await
            .map_err(|_| MaintenanceGrantError::SigningUnavailable)?;
        Ok(SigningContext {
            fence,
            active,
            secrets,
        })
    }

    /// The machine's credential manager over the hub conninfo, as the handshake builds it.
    fn credentials(&self) -> Result<ManagedCredentials, MaintenanceGrantError> {
        let hub =
            hub_conninfo(&self.hub_url).map_err(|_| MaintenanceGrantError::SigningUnavailable)?;
        Ok(ManagedCredentials::new(
            self.pool.clone(),
            hub.render(),
            self.machine,
            managed_runtime_root(&self.home),
        ))
    }

    fn lock_for(&self, project: Uuid) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self
            .locks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Arc::clone(locks.entry(project).or_default())
    }
}

/// The revocation reason of a maintenance execution that is over (maintenance.py:96).
const MAINTENANCE_COMPLETE: &str = "maintenance-complete";

/// What a maintenance grant is signed with besides its principal.
struct SigningContext {
    fence: Fence,
    active: ActiveState,
    secrets: BTreeMap<String, Option<String>>,
}

/// The inputs of one grant's signing and materialization. Holds the signing key: no `Debug`.
struct LaunchSigning<'a> {
    project_id: &'a str,
    execution: Uuid,
    machine: Uuid,
    token: &'a str,
    context: &'a SigningContext,
    signing_key: &'a [u8],
    dir: &'a Path,
    home: &'a Path,
    deadline: Duration,
}

/// `tempfile.mkdtemp(prefix="gobby-mnt-")`, created 0700 as `mkdtemp` creates it.
#[cfg(unix)]
fn grant_dir() -> Result<tempfile::TempDir, MaintenanceGrantError> {
    use std::os::unix::fs::PermissionsExt as _;
    tempfile::Builder::new()
        .prefix("gobby-mnt-")
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
        .map_err(|_| MaintenanceGrantError::Launch)
}

#[cfg(not(unix))]
fn grant_dir() -> Result<tempfile::TempDir, MaintenanceGrantError> {
    Err(MaintenanceGrantError::UnsupportedPlatform)
}

/// `_issue`'s grant (handshake.py:213-230) over the issued credential, signed with the fence's
/// secret, then `materialize_managed_launch` into the grant directory. The grant lives at most
/// `runtime_grant_lifetime_seconds` and no longer than its credential.
fn materialize(
    request: &LaunchSigning<'_>,
    issued: MaintenanceCredential,
) -> Result<(ManagedLaunch, i64), MaintenanceGrantError> {
    let valid_until = issued
        .credential
        .expires_at
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| i64::try_from(elapsed.as_secs()).ok())
        .ok_or(MaintenanceGrantError::Launch)?;
    let now = unix_now();
    let ttl = grant_lifetime_seconds(&request.context.active).min((valid_until - now).max(1));
    let postgres = PostgresCapability::Direct {
        dsn: issued.dsn().to_owned(),
        role_name: issued.credential.role_name.clone(),
        credential_generation: i64::from(issued.credential.credential_generation),
        valid_until,
    };
    let context = request.context;
    let grant = GrantBundle {
        version: GRANT_VERSION,
        api_contract: EXPECTED_API_CONTRACT,
        config_revision: context.active.revision,
        deployment: GrantDeployment {
            token: request.token.to_owned(),
            fencing_epoch: context.fence.epoch,
        },
        schema_identity: expected_schema_identity(),
        principal: GrantPrincipal {
            kind: PrincipalKind::Maintenance,
            machine_id: request.machine.to_string(),
            project_id: request.project_id.to_owned(),
            execution_id: Some(request.execution.to_string()),
            session_id: None,
            code_overlay_project_id: None,
        },
        capabilities: capabilities_from_snapshot(
            &context.active.document.active_values,
            &context.secrets,
            postgres,
        ),
        issued_at: now,
        expires_at: now + ttl,
        payload_checksum: String::new(),
        signature: String::new(),
    };
    let grant = sign_grant(&grant, context.fence.secret.as_bytes())
        .map_err(|_| MaintenanceGrantError::Launch)?;
    // `Path.home()` for the child's HOME, falling back to the Gobby home.
    let home = std::env::var_os("HOME").map_or_else(|| request.home.to_owned(), PathBuf::from);
    materialize_managed_launch(&LaunchRequest {
        grant: &grant,
        dest_dir: request.dir,
        signing_key: request.signing_key,
        deadline_seconds: request.deadline.as_secs_f64(),
        now: SystemTime::now(),
        home: &home,
        gobby_home: request.home,
    })
    .map(|launch| (launch, grant.expires_at))
    .map_err(|_| MaintenanceGrantError::Launch)
}

/// `revoke(execution_id, reason="maintenance-complete")`. An incomplete revocation is recorded
/// for retry by the credential manager and is no error, as in Python.
async fn revoke_execution(
    credentials: &ManagedCredentials,
    execution: Uuid,
) -> Result<(), MaintenanceGrantError> {
    match credentials
        .revoke(execution, None, MAINTENANCE_COMPLETE)
        .await
    {
        Ok(_) => Ok(()),
        Err(_) => {
            warn_revocation_failed(execution);
            Err(MaintenanceGrantError::Revocation)
        }
    }
}

/// Python's warning (maintenance.py:97-101), with the execution id and nothing else.
fn warn_revocation_failed(execution: Uuid) {
    tracing::warn!(
        target: "gobby.runtime",
        execution_id = %execution,
        "failed to revoke maintenance credential"
    );
}
