//! The managed credential lifetime around a tool-chat execution.

use std::fs::File;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gobby_core::admission::grant::{GrantBearer, RuntimeGrantCaller};
use gobby_core::grant::presentation::sign_grant;
use gobby_core::grant::{
    AiCapability, EXPECTED_API_CONTRACT, FalkorCapability, GRANT_VERSION, GrantBundle,
    GrantCapabilities, GrantDeployment, GrantPrincipal, PostgresCapability, PrincipalKind,
    QdrantCapability, expected_schema_identity,
};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_core::session_lineage::current_run_session_id;
use gobby_runtime::managed::{
    CredentialError, IssueRequest, LaunchRequest, ManagedCredential, ManagedCredentials,
    ManagedLaunch, OwnerKind, materialize_managed_launch,
};
use tokio::sync::{oneshot, watch};
use uuid::Uuid;

use super::GenerationError;

/// The registered operation root and private launch envelope for one run.
pub struct ToolLease {
    pub execution_id: Uuid,
    pub project_path: PathBuf,
    pub directory: Arc<File>,
    pub launch: ManagedLaunch,
}

/// The runtime issuer and presenter for per-request tool credentials.
pub trait ToolLeaseIssuer: Send + Sync {
    fn issue(
        &self,
        session: Uuid,
        path: &Path,
        lifetime: Duration,
    ) -> BoxFut<'_, Result<ToolLease, GenerationError>>;

    fn revoke(&self, execution: Uuid, grant_path: &Path)
    -> BoxFut<'_, Result<(), GenerationError>>;
}

/// Keep issuance, execution and revocation under a single managed lifetime.
pub async fn with_tool_lease<T, Run, Running>(
    issuer: Arc<dyn ToolLeaseIssuer>,
    session: Uuid,
    path: PathBuf,
    lifetime: Duration,
    run: Run,
) -> Result<T, GenerationError>
where
    T: Send + 'static,
    Run: FnOnce(ToolLease, watch::Receiver<bool>) -> Running + Send + 'static,
    Running: Future<Output = Result<T, GenerationError>> + Send + 'static,
{
    // The credential owner must survive a caller disconnect during issuance.
    let (mut response, result) = oneshot::channel();
    tokio::spawn(async move {
        if response.is_closed() {
            return;
        }
        let lease = match issuer.issue(session, &path, lifetime).await {
            Ok(lease) => lease,
            Err(error) => {
                let _ = response.send(Err(error));
                return;
            }
        };
        let execution = lease.execution_id;
        let grant_path = lease.launch.grant_path.clone();
        let outcome =
            if response.is_closed() {
                None
            } else {
                // The executor is bounded. The join keeps its panic from skipping cleanup.
                let (cancel, cancelled) = watch::channel(false);
                let mut worker = tokio::spawn(async move { run(lease, cancelled).await });
                let outcome = tokio::select! {
                    outcome = &mut worker => outcome,
                    () = response.closed() => {
                        cancel.send_replace(true);
                        worker.await
                    }
                };
                Some(outcome.unwrap_or_else(|_| {
                    Err(GenerationError::Failed("tool executor failed".into()))
                }))
            };
        let revoked = issuer.revoke(execution, &grant_path).await;
        if let Some(outcome) = outcome {
            let _ = response.send(outcome.and_then(|value| revoked.map(|()| value)));
        }
    });
    result.await.unwrap_or_else(|_| {
        Err(GenerationError::Failed(
            "tool credential lifecycle failed".into(),
        ))
    })
}

/// Daemon-owned inputs to a managed tool launch. Keys are supplied from the
/// published deployment and kept separate from the caller's grant.
pub struct ToolLeaseRuntime {
    pub pool: Arc<Pool>,
    pub credentials: ManagedCredentials,
    pub machine_id: Uuid,
    pub deployment: GrantDeployment,
    pub signing_secret: Vec<u8>,
    pub capability_key: Vec<u8>,
}

impl ToolLeaseRuntime {
    pub(super) async fn bind(
        self: &Arc<Self>,
        caller: RuntimeGrantCaller,
    ) -> Result<(Uuid, Arc<dyn ToolLeaseIssuer>), GenerationError> {
        let principal = caller.principal;
        if Uuid::parse_str(&principal.machine_id).ok() != Some(self.machine_id)
            || caller.grant.deployment != self.deployment
        {
            return Err(unauthorized_root());
        }
        let session = principal
            .session_id
            .as_deref()
            .and_then(|id| Uuid::parse_str(id).ok())
            .ok_or_else(unauthorized_root)?;
        let project = Uuid::parse_str(&principal.project_id).map_err(|_| unauthorized_root())?;
        let run = match caller.bearer {
            GrantBearer::Agent(claims) => claims
                .agent_run_id
                .map(|id| Uuid::parse_str(&id))
                .transpose()
                .map_err(|_| unauthorized_root())?,
            _ => None,
        };
        let session = current_run_session_id(&self.pool, run, session, project)
            .await
            .map_err(|_| credential_failed())?;
        let machine = self.machine_id;
        let binding = self
            .pool
            .transaction(None, async |tx| {
                tx.query_opt(
                    "SELECT 1 FROM sessions WHERE id = $1 AND project_id = $2 AND machine_id = $3",
                    &[&session, &project, &machine],
                )
                .await
            })
            .await
            .map_err(|_| credential_failed())?;
        if binding.is_none() {
            return Err(unauthorized_root());
        }
        Ok((
            session,
            Arc::new(ManagedToolIssuer {
                runtime: self.clone(),
                project,
            }),
        ))
    }
}

struct ManagedToolIssuer {
    runtime: Arc<ToolLeaseRuntime>,
    project: Uuid,
}

impl ToolLeaseIssuer for ManagedToolIssuer {
    fn issue(
        &self,
        session: Uuid,
        path: &Path,
        lifetime: Duration,
    ) -> BoxFut<'_, Result<ToolLease, GenerationError>> {
        let path = path.to_owned();
        Box::pin(async move {
            if !path.is_absolute() {
                return Err(unauthorized_root());
            }
            let (path, directory) = tokio::task::spawn_blocking(move || open_checkout(&path))
                .await
                .map_err(|_| credential_failed())??;
            let path_text = path.to_str().ok_or_else(unauthorized_root)?;
            let execution = Uuid::new_v4();
            let expires_at = SystemTime::now()
                .checked_add(lifetime)
                .ok_or_else(credential_failed)?;
            let credential = self
                .runtime
                .credentials
                .issue_tool_chat_for_project(
                    IssueRequest {
                        managed_execution_id: execution,
                        owner_kind: OwnerKind::ToolChat,
                        session_id: session,
                        agent_run_id: None,
                        expires_at,
                        requested_project_path: Some(path_text),
                    },
                    self.project,
                )
                .await
                .map_err(|error| match error {
                    CredentialError::Authorization => unauthorized_root(),
                    _ => credential_failed(),
                })?;
            let grant_path = credential.bootstrap_path.with_file_name("grant.json");
            let runtime = self.runtime.clone();
            let project = self.project;
            let launch = tokio::task::spawn_blocking(move || {
                Self { runtime, project }.present(&credential, session)
            })
            .await
            .unwrap_or_else(|_| Err(credential_failed()));
            match launch {
                Ok(launch) => Ok(ToolLease {
                    execution_id: execution,
                    project_path: path,
                    directory: Arc::new(directory),
                    launch,
                }),
                Err(error) => {
                    self.revoke(execution, &grant_path).await?;
                    Err(error)
                }
            }
        })
    }

    fn revoke(
        &self,
        execution: Uuid,
        grant_path: &Path,
    ) -> BoxFut<'_, Result<(), GenerationError>> {
        let grant_path = grant_path.to_owned();
        Box::pin(async move {
            let removal = tokio::task::spawn_blocking(move || std::fs::remove_file(grant_path));
            let revoked = self
                .runtime
                .credentials
                .revoke(execution, None, "tool-chat-finished")
                .await;
            let removal = removal.await.map_err(|_| credential_failed())?;
            let revoked = revoked.map_err(|_| credential_failed())?;
            if !revoked.completed
                || removal.is_err_and(|error| error.kind() != std::io::ErrorKind::NotFound)
            {
                return Err(credential_failed());
            }
            Ok(())
        })
    }
}

impl ManagedToolIssuer {
    fn present(
        &self,
        credential: &ManagedCredential,
        session: Uuid,
    ) -> Result<ManagedLaunch, GenerationError> {
        let directory = credential
            .bootstrap_path
            .parent()
            .ok_or_else(credential_failed)?;
        let expires_at = unix_seconds(credential.expires_at)?;
        let now = SystemTime::now();
        let remaining = credential
            .expires_at
            .duration_since(now)
            .map_err(|_| credential_failed())?;
        let grant = GrantBundle {
            version: GRANT_VERSION,
            api_contract: EXPECTED_API_CONTRACT,
            config_revision: 0,
            deployment: self.runtime.deployment.clone(),
            schema_identity: expected_schema_identity(),
            principal: GrantPrincipal {
                kind: PrincipalKind::ToolChat,
                machine_id: self.runtime.machine_id.to_string(),
                project_id: self.project.to_string(),
                execution_id: Some(credential.managed_execution_id.to_string()),
                session_id: Some(session.to_string()),
                code_overlay_project_id: None,
            },
            capabilities: GrantCapabilities {
                postgres: PostgresCapability::Direct {
                    dsn: credential
                        .scoped_database_url()
                        .ok_or_else(credential_failed)?,
                    role_name: credential.role_name.clone(),
                    credential_generation: i64::from(credential.credential_generation),
                    valid_until: expires_at,
                },
                falkordb: FalkorCapability::Unavailable {},
                qdrant: QdrantCapability::Unavailable {},
                embed: AiCapability::Unavailable {},
                text_generate: AiCapability::Daemon {},
                tool_chat: AiCapability::Daemon {},
                audio_transcribe: AiCapability::Unavailable {},
                broker_operations: Vec::new(),
            },
            issued_at: unix_seconds(credential.issued_at)?,
            expires_at,
            payload_checksum: String::new(),
            signature: String::new(),
        };
        let grant =
            sign_grant(&grant, &self.runtime.signing_secret).map_err(|_| credential_failed())?;
        materialize_managed_launch(&LaunchRequest {
            grant: &grant,
            dest_dir: directory,
            signing_key: &self.runtime.capability_key,
            deadline_seconds: remaining.as_secs_f64(),
            now,
            home: directory,
            gobby_home: directory,
        })
        .map_err(|_| credential_failed())
    }
}

fn unix_seconds(time: SystemTime) -> Result<i64, GenerationError> {
    time.duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| i64::try_from(elapsed.as_secs()).ok())
        .ok_or_else(credential_failed)
}

fn credential_failed() -> GenerationError {
    GenerationError::Failed("tool credential lifecycle failed".into())
}

fn unauthorized_root() -> GenerationError {
    GenerationError::Rejected("managed execution access is not authorized".into())
}

#[cfg(unix)]
fn open_checkout(path: &Path) -> Result<(PathBuf, File), GenerationError> {
    let path = path.canonicalize().map_err(|_| unauthorized_root())?;
    let handle = gobby_core::held_directory::open(&path).map_err(|_| unauthorized_root())?;
    gobby_core::held_directory::still_names(&path, &handle)
        .then_some((path, handle))
        .ok_or_else(unauthorized_root)
}

#[cfg(not(unix))]
fn open_checkout(_: &Path) -> Result<(PathBuf, File), GenerationError> {
    Err(unauthorized_root())
}
