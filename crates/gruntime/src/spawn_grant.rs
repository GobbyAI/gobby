//! Issue the local spawned run's scoped runtime grant after durable admission.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gobby_core::capability_signing_key::read_capability_signing_key;
use gobby_core::grant::presentation::sign_grant;
use gobby_core::grant::{
    EXPECTED_API_CONTRACT, GRANT_VERSION, GrantBundle, GrantDeployment, GrantPrincipal,
    PostgresCapability, PrincipalKind, expected_schema_identity,
};
use gobby_core::postgres_pool::Pool;
use gobby_core::write_fence::WriteFence;
use tokio::time::timeout;
use uuid::Uuid;

use crate::capabilities::capabilities_from_snapshot;
use crate::config::active_state;
use crate::grant::read_fence;
use crate::grant_lifetime::grant_lifetime_seconds;
use crate::handshake::active_secrets;
use crate::managed::{
    IssueRequest, LaunchRequest, ManagedCredentials, ManagedLaunch, OwnerKind,
    materialize_managed_launch,
};
use crate::secrets::SecretStore;

/// Bounds the grant preflight and each native credential SQL transaction.
pub const SPAWN_GRANT_SQL_TIMEOUT: Duration = Duration::from_secs(30);

pub struct SpawnGrantRequest<'a> {
    pub fence: &'a WriteFence,
    pub home: &'a Path,
    pub user_home: &'a Path,
    pub workspace: &'a str,
    pub machine: Uuid,
    pub project: Uuid,
    pub child: Uuid,
    pub run: Uuid,
}

/// A fixed refusal. Underlying credential and database errors may carry secrets.
#[derive(Debug, thiserror::Error)]
#[error("Native agent runtime grant is unavailable")]
pub struct SpawnGrantUnavailable;

pub async fn issue_spawn_grant(
    pool: &Arc<Pool>,
    issuer: &ManagedCredentials,
    request: SpawnGrantRequest<'_>,
) -> Result<ManagedLaunch, SpawnGrantUnavailable> {
    let token = request.fence.token();
    let (active, fence, secrets) = timeout(SPAWN_GRANT_SQL_TIMEOUT, async {
        let active = active_state(pool, token)
            .await
            .ok()
            .flatten()
            .ok_or(SpawnGrantUnavailable)?;
        let fence = read_fence(pool, token)
            .await
            .ok()
            .flatten()
            .filter(|fence| fence.epoch == request.fence.epoch())
            .ok_or(SpawnGrantUnavailable)?;
        let store = SecretStore::new(Arc::clone(pool), request.home.to_owned());
        let secrets = active_secrets(&store, token, &active)
            .await
            .map_err(|_| SpawnGrantUnavailable)?;
        Ok::<_, SpawnGrantUnavailable>((active, fence, secrets))
    })
    .await
    .map_err(|_| SpawnGrantUnavailable)??;
    let now = SystemTime::now();
    let issued_at = epoch_seconds(now).ok_or(SpawnGrantUnavailable)?;
    let ttl = grant_lifetime_seconds(&active);
    let expiry = Duration::from_secs(u64::try_from(ttl).map_err(|_| SpawnGrantUnavailable)?);
    let ends_at = now.checked_add(expiry).ok_or(SpawnGrantUnavailable)?;
    let key_home = request.home.to_owned();
    let key = tokio::task::spawn_blocking(move || read_capability_signing_key(&key_home))
        .await
        .ok()
        .and_then(Result::ok)
        .ok_or(SpawnGrantUnavailable)?;
    let issued = issuer
        .issue(IssueRequest {
            managed_execution_id: request.run,
            owner_kind: OwnerKind::AgentRun,
            session_id: request.child,
            agent_run_id: Some(request.run),
            expires_at: ends_at,
            requested_project_path: Some(request.workspace),
        })
        .await
        .map_err(|_| SpawnGrantUnavailable)?;
    let home = request.home.to_owned();
    let user_home = request.user_home.to_owned();
    let run = request.run;
    let generation = issued.credential_generation;
    let deployment = GrantDeployment {
        token: token.to_owned(),
        fencing_epoch: fence.epoch,
    };
    let principal = GrantPrincipal {
        kind: PrincipalKind::AgentRun,
        machine_id: request.machine.to_string(),
        project_id: request.project.to_string(),
        execution_id: Some(run.to_string()),
        session_id: Some(request.child.to_string()),
        code_overlay_project_id: None,
    };
    let materialized = tokio::task::spawn_blocking(move || {
        let valid_until = epoch_seconds(issued.expires_at).ok_or(SpawnGrantUnavailable)?;
        let deadline = issued
            .expires_at
            .duration_since(now)
            .map_err(|_| SpawnGrantUnavailable)?
            .as_secs_f64();
        let postgres = PostgresCapability::Direct {
            dsn: issued.scoped_database_url().ok_or(SpawnGrantUnavailable)?,
            role_name: issued.role_name,
            credential_generation: i64::from(issued.credential_generation),
            valid_until,
        };
        let grant = GrantBundle {
            version: GRANT_VERSION,
            api_contract: EXPECTED_API_CONTRACT,
            config_revision: active.revision,
            deployment,
            schema_identity: expected_schema_identity(),
            principal,
            capabilities: capabilities_from_snapshot(
                &active.document.active_values,
                &secrets,
                postgres,
            ),
            issued_at,
            expires_at: (issued_at + ttl).min(valid_until),
            payload_checksum: String::new(),
            signature: String::new(),
        };
        let grant =
            sign_grant(&grant, fence.secret.as_bytes()).map_err(|_| SpawnGrantUnavailable)?;
        let directory: PathBuf = issued
            .bootstrap_path
            .parent()
            .ok_or(SpawnGrantUnavailable)?
            .into();
        materialize_managed_launch(&LaunchRequest {
            grant: &grant,
            dest_dir: &directory,
            signing_key: key.as_bytes(),
            deadline_seconds: deadline,
            now,
            home: &user_home,
            gobby_home: &home,
        })
        .map_err(|_| SpawnGrantUnavailable)
    })
    .await;
    if let Ok(Ok(launch)) = materialized {
        return Ok(launch);
    }
    let _ = issuer
        .revoke(run, Some(generation), "spawn_grant_preparation_failed")
        .await;
    Err(SpawnGrantUnavailable)
}

fn epoch_seconds(value: SystemTime) -> Option<i64> {
    i64::try_from(value.duration_since(UNIX_EPOCH).ok()?.as_secs()).ok()
}
