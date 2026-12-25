//! `rotate_due` (src/gobby/storage/managed_credentials.py:557-610): the periodic sweep that
//! recovers revoked live runs, drains rotation predecessors and rotates principals that are due.
//!
//! A candidate whose issuance or rotation is refused is logged and skipped, so the ones after it
//! are still served. A hub failure outside a candidate's own `try` ends the sweep, as the
//! driver's error ends Python's.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use gobby_core::capability_signing_key::read_capability_signing_key;
use gobby_core::grant::deployment_token;
use gobby_core::machine::read_machine_id_from_home;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::write_fence::WriteFence;
use tokio_postgres::Row;
use uuid::Uuid;

use super::bootstrap::{execution_root, require_private_files};
use super::credential::{IssueRequest, ManagedCredential, ManagedCredentials, OwnerKind};
use super::retry::{OwnedGrantSigning, detached};
use super::rotation::{GRANT_FILE, NoProbe, RotationContext, RotationError, hub_failure};
use crate::grant::read_fence;
use crate::handshake::{hub_conninfo, managed_runtime_root};

/// The `application_name` of the pool one sweep opens for itself.
pub const SWEEP_APPLICATION_NAME: &str = "gobby-gdaemon-rotation";
/// The smallest share [`Pool::build`] accepts; a sweep holds one connection at a time.
const SWEEP_POOL_SIZE: usize = 2;
const SWEEP_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(5);
/// The lifetime of a swept credential, Python's `timedelta(minutes=59)`.
const SWEPT_LIFETIME: Duration = Duration::from_secs(59 * 60);

/// Why a sweep did not complete.
pub type SweepError = Box<dyn std::error::Error + Send + Sync>;

/// The credentials one sweep issued or rotated, in the order it did.
#[derive(Debug, Default)]
pub struct RotationOutcome {
    pub credentials: Vec<ManagedCredential>,
}

/// `rotate_due`. The sweep runs on its own task, which the returned future only awaits, so a
/// caller that is dropped never cancels an issuance or rotation half way through.
pub async fn rotate_due(
    credentials: Arc<ManagedCredentials>,
    signing: Option<OwnedGrantSigning>,
) -> Result<RotationOutcome, RotationError> {
    detached(async move {
        let context = RotationContext {
            signing: signing.as_ref().map(OwnedGrantSigning::borrowed),
            probe: &NoProbe,
        };
        credentials.sweep(&context).await
    })
    .await
}

/// [`rotate_due`] for the daemon at `home`, over a pool of its own that closes when the sweep
/// ends. Every write runs under `fence`, the lease lifetime's, when one is given. Without a
/// deployment row, with an empty signing secret, or when their read fails, no launch grant is
/// rewritten: a candidate with one is refused, and the others are still served.
pub async fn rotate_due_on_hub(
    database_url: &str,
    home: &Path,
    fence: Option<&WriteFence>,
) -> Result<RotationOutcome, SweepError> {
    let hub = hub_conninfo(database_url).map_err(|_| "the hub database URL does not parse")?;
    let machine_id = Uuid::parse_str(&read_machine_id_from_home(home)?)?;
    let pool = Pool::build(
        database_url,
        PoolSettings {
            max_size: SWEEP_POOL_SIZE,
            application_name: SWEEP_APPLICATION_NAME.to_owned(),
            acquire_timeout: SWEEP_ACQUIRE_TIMEOUT,
        },
    )?;
    let pool = Arc::new(match fence {
        Some(fence) => pool.with_fence(fence.clone()),
        None => pool,
    });
    let signing = if cfg!(unix) {
        let deployment_token = deployment_token(home);
        read_fence(&pool, &deployment_token)
            .await
            .unwrap_or_else(|error| {
                tracing::error!(
                    target: "gobby.runtime",
                    "Managed credential rotation has no grant signing context: {error}"
                );
                None
            })
            .filter(|fence| !fence.secret.is_empty())
            .map(|fence| OwnedGrantSigning {
                deployment_token,
                fencing_epoch: fence.epoch,
                signing_secret: fence.secret,
                signing_key: read_capability_signing_key(home)
                    .ok()
                    .map(|key| key.as_bytes().to_vec()),
            })
    } else {
        None
    };
    let credentials =
        ManagedCredentials::new(pool, hub.render(), machine_id, managed_runtime_root(home));
    Ok(rotate_due(Arc::new(credentials), signing).await?)
}

impl ManagedCredentials {
    async fn sweep(&self, context: &RotationContext<'_>) -> Result<RotationOutcome, RotationError> {
        self.heartbeat().await?;
        let auth = self.auth_schema().await.map_err(hub_failure)?;
        let mut credentials = Vec::new();
        // A cold drain removes every live binding, so ordinary rotation cannot discover these
        // runs. They are reissued through the same guarded issuance.
        if cfg!(unix) {
            let recoverable = self
                .candidates(&format!(
                    "SELECT managed_execution_id, session_id, agent_run_id \
                     FROM {auth}.recoverable_agent_principals($1)"
                ))
                .await?;
            for row in recoverable {
                let execution: Uuid = row.try_get(0).map_err(hub_failure)?;
                if !execution_root(&self.runtime_root, execution)
                    .join(GRANT_FILE)
                    .exists()
                {
                    continue;
                }
                let request = IssueRequest {
                    managed_execution_id: execution,
                    owner_kind: OwnerKind::AgentRun,
                    session_id: row.try_get(1).map_err(hub_failure)?,
                    agent_run_id: Some(row.try_get(2).map_err(hub_failure)?),
                    expires_at: SystemTime::now() + SWEPT_LIFETIME,
                    requested_project_path: None,
                };
                match self.issue_attempt(request, Some(context)).await? {
                    Ok(credential) => credentials.push(credential),
                    Err(error) => {
                        tracing::error!(
                            target: "gobby.runtime",
                            "Managed credential recovery failed for {execution}: {error}"
                        );
                    }
                }
            }
        }
        // Bounded, deadline-only cleanup: a generic reconcile would revoke an expired current
        // binding before its live owner can refresh it.
        self.write(
            &format!("SELECT {auth}.drain_rotation_predecessors($1)"),
            &[&self.machine_id],
        )
        .await
        .map_err(hub_failure)?;
        // Retire old generations on every platform. Recovery and successor minting require
        // private files, so refusing those operations must not bypass the predecessor drain.
        require_private_files()?;
        let due = self
            .candidates(&format!(
                "SELECT managed_execution_id, credential_generation \
                 FROM {auth}.principals_due_for_rotation($1)"
            ))
            .await?;
        for row in due {
            let execution: Uuid = row.try_get(0).map_err(hub_failure)?;
            let generation: i32 = row.try_get(1).map_err(hub_failure)?;
            let issued_at = SystemTime::now();
            let rotated = self
                .rotate_if_generation(
                    execution,
                    generation,
                    issued_at,
                    issued_at + SWEPT_LIFETIME,
                    context,
                )
                .await;
            match rotated {
                Ok(credential) => credentials.extend(credential),
                // One principal that keeps failing must not leave the ones after it to expire.
                Err(error @ (RotationError::Issuance(_) | RotationError::IssuanceOutage(..))) => {
                    tracing::error!(
                        target: "gobby.runtime",
                        "Managed credential rotation failed for {execution}: {error}"
                    );
                }
                Err(error) => return Err(error),
            }
        }
        Ok(RotationOutcome { credentials })
    }

    /// This machine's rows of one candidate function, read whole so that no checkout is held
    /// while a candidate is served.
    async fn candidates(&self, statement: &str) -> Result<Vec<Row>, RotationError> {
        let client = self.pool.get().await.map_err(hub_failure)?;
        client
            .query(statement, &[&self.machine_id])
            .await
            .map_err(hub_failure)
    }
}
