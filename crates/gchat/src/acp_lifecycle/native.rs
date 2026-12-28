use std::path::{Path, PathBuf};
use std::sync::Arc;

use gobby_core::acp::{CallbackError, SandboxOptions};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_sessions::model::SessionRow;
use gobby_sessions::mutate::StatusSink;
use gobby_sessions::store::{RowLock, SessionSelector, session_rows};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{
    AcpLifecycleHost, AcpSession, DeleteOutcome, LifecycleError, Operation, WorkspacePaths, apply,
    storage,
};
use crate::hosts::ConfiguredAcpHost;
use crate::ws_turn::TurnIdentity;

/// Resolve the saved policy fingerprint against the daemon's configured policies.
pub type AcpLifecyclePolicy = Arc<dyn Fn(&str) -> Option<Value> + Send + Sync>;

/// Explicitly installed session lifecycle adapter using the native chat host and store.
pub struct NativeAcpLifecycle {
    pool: Arc<Pool>,
    machine: Uuid,
    provider: Arc<ConfiguredAcpHost>,
    status: StatusSink,
    sandbox_policy: AcpLifecyclePolicy,
    daemon_port: u16,
    websocket_port: u16,
}

impl NativeAcpLifecycle {
    pub fn new(
        pool: Arc<Pool>,
        machine: Uuid,
        provider: Arc<ConfiguredAcpHost>,
        status: StatusSink,
        sandbox_policy: AcpLifecyclePolicy,
        daemon_port: u16,
        websocket_port: u16,
    ) -> Self {
        Self {
            pool,
            machine,
            provider,
            status,
            sandbox_policy,
            daemon_port,
            websocket_port,
        }
    }

    async fn load(pool: &Pool, id: Uuid) -> Result<Option<SessionRow>, LifecycleError> {
        let rows = pool
            .read_snapshot(async |transaction| {
                Ok::<_, LifecycleError>(
                    session_rows(
                        transaction,
                        SessionSelector::SessionIds(&[id]),
                        RowLock::None,
                    )
                    .await?,
                )
            })
            .await?;
        Ok(rows.into_iter().next())
    }

    fn snapshot(row: SessionRow) -> Result<AcpSession, LifecycleError> {
        let wire = storage::wire(&row)?;
        Ok(AcpSession {
            id: row.id.to_string(),
            project_id: row.project_id.to_string(),
            source: row.source,
            session_type: row.session_type,
            external_id: row.external_id,
            workspace_path: row.workspace_path.map(PathBuf::from),
            workspace_generation: row.workspace_generation,
            sandbox_enabled: row.sandbox_enabled.unwrap_or(false),
            sandbox_policy_hash: row.sandbox_policy_hash,
            wire,
        })
    }

    async fn validate_saved(
        pool: &Pool,
        machine: Uuid,
        saved: &AcpSession,
    ) -> Result<(), LifecycleError> {
        let id = session_id(&saved.id)?;
        let row = Self::load(pool, id)
            .await?
            .ok_or_else(|| changed("session disappeared during provider launch"))?;
        if row.machine_id != machine
            || row.project_id.to_string() != saved.project_id
            || row.workspace_generation != saved.workspace_generation
            || row.workspace_path.as_deref().map(Path::new) != saved.workspace_path.as_deref()
            || row.source != saved.source
            || row.session_type != saved.session_type
            || row.external_id != saved.external_id
            || row.sandbox_enabled.unwrap_or(false) != saved.sandbox_enabled
            || row.sandbox_policy_hash != saved.sandbox_policy_hash
        {
            return Err(changed("session identity changed during provider launch"));
        }
        Ok(())
    }

    fn sandbox(&self, saved: &AcpSession) -> Result<Option<SandboxOptions>, LifecycleError> {
        if !saved.sandbox_enabled {
            return Ok(None);
        }
        let policy = saved
            .sandbox_policy_hash
            .as_deref()
            .and_then(|fingerprint| (self.sandbox_policy)(fingerprint))
            .filter(|policy| {
                policy["enabled"] == true && self.provider.config.sandbox_prepare.is_some()
            })
            .ok_or_else(|| changed("saved sandbox policy is unavailable"))?;
        Ok(Some(SandboxOptions {
            policy,
            run_id: Some(saved.id.clone()),
        }))
    }
}

impl AcpLifecycleHost for NativeAcpLifecycle {
    fn perform<'a>(
        &'a self,
        id: &'a str,
        operation: Operation,
    ) -> BoxFut<'a, Result<Value, LifecycleError>> {
        Box::pin(async move {
            let stable_id = session_id(id)?.to_string();
            let _operation = self.provider.reserve_lifecycle(&stable_id)?;
            storage::capture(&self.pool)?
                .scope(apply(self, id, operation))
                .await
        })
    }

    fn lookup<'a>(&'a self, id: &'a str) -> BoxFut<'a, Result<Option<AcpSession>, LifecycleError>> {
        Box::pin(async move {
            let id = session_id(id)?;
            Self::load(&self.pool, id)
                .await?
                .filter(|row| row.machine_id == self.machine)
                .map(Self::snapshot)
                .transpose()
        })
    }

    fn is_acp_provider(&self, source: &str) -> bool {
        source == self.provider.config.name
    }

    fn check_provider(&self, source: &str) -> Result<(), LifecycleError> {
        if self.is_acp_provider(source)
            && self.provider.config.executable.is_file()
            && self.provider.config.supervisor.executable.is_file()
        {
            Ok(())
        } else {
            Err(LifecycleError::ProviderUnavailable(source.into()))
        }
    }

    fn workspace_paths<'a>(
        &'a self,
        project_id: &'a str,
        workspace: &'a Path,
    ) -> BoxFut<'a, Result<WorkspacePaths, LifecycleError>> {
        Box::pin(async move {
            let project = Uuid::parse_str(project_id)
                .map_err(|_| changed("session project identity is invalid"))?;
            if !workspace.is_absolute() {
                return Err(changed("session workspace is not absolute"));
            }
            let workspace = tokio::fs::canonicalize(workspace)
                .await
                .map_err(|_| changed("session workspace is unavailable"))?;
            let roots = self.pool.read_snapshot(async |transaction| {
                let rows = transaction.query(
                    "SELECT root_path AS root FROM project_checkouts WHERE project_id = $1 AND machine_id = $2
                     UNION SELECT worktree_path AS root FROM worktrees WHERE project_id = $1 AND machine_id = $2 AND status <> 'deleting'",
                    &[&project, &self.machine],
                ).await?;
                rows.into_iter().map(|row| row.try_get::<_, String>("root").map_err(|_| LifecycleError::Internal)).collect::<Result<Vec<_>, _>>()
            }).await?;
            let mut registered_roots = Vec::new();
            for root in roots {
                let root = Path::new(&root);
                if root.is_absolute()
                    && let Ok(canonical) = tokio::fs::canonicalize(root).await
                {
                    registered_roots.push(canonical);
                }
            }
            Ok(WorkspacePaths {
                workspace,
                registered_roots,
            })
        })
    }

    fn check_sandbox_policy(&self, session: &AcpSession) -> Result<(), LifecycleError> {
        self.sandbox(session).map(|_| ())
    }

    fn invoke<'a>(
        &'a self,
        operation: Operation,
        session: &'a AcpSession,
    ) -> BoxFut<'a, Result<Option<Value>, LifecycleError>> {
        Box::pin(async move {
            Self::validate_saved(&self.pool, self.machine, session).await?;
            let saved = session
                .workspace_path
                .as_deref()
                .ok_or_else(|| changed("session workspace is absent"))?;
            let paths = self.workspace_paths(&session.project_id, saved).await?;
            if !paths
                .registered_roots
                .iter()
                .any(|root| paths.workspace.starts_with(root))
            {
                return Err(changed("session workspace escaped its registered roots"));
            }
            let options = self
                .provider
                .config
                .options(&paths.workspace, self.sandbox(session)?);
            let mut callbacks = self
                .provider
                .config
                .callbacks(self.daemon_port, self.websocket_port);
            let pool = self.pool.clone();
            let machine = self.machine;
            let expected = session.clone();
            callbacks.after_process_spawned = Some(Arc::new(move || {
                let (pool, expected) = (pool.clone(), expected.clone());
                Box::pin(async move {
                    Self::validate_saved(&pool, machine, &expected)
                        .await
                        .map_err(|_| CallbackError("session identity changed during launch".into()))
                })
            }));
            let target = TurnIdentity {
                conversation_id: String::new(),
                project_id: session.project_id.clone(),
                session_id: session.id.clone(),
            };
            let result = self
                .provider
                .operate(
                    target,
                    options,
                    callbacks,
                    Self::validate_saved(&self.pool, self.machine, session),
                    operation.method(),
                    json!({"sessionId": session.external_id, "cwd": paths.workspace}),
                )
                .await;
            if matches!(result, Err(LifecycleError::Internal)) {
                // Distinguish the generation refusal raised by the spawn callback.
                Self::validate_saved(&self.pool, self.machine, session).await?;
            }
            result.map(|caps| {
                Some(json!({
                    "capabilities": {
                        "resume": caps["resume"].as_bool().unwrap_or(false),
                        "close": caps["close"].as_bool().unwrap_or(false),
                        "delete": caps["delete"].as_bool().unwrap_or(false),
                    },
                    "additional_directories": [],
                }))
            })
        })
    }

    fn expire<'a>(
        &'a self,
        session: &'a AcpSession,
    ) -> BoxFut<'a, Result<Option<AcpSession>, LifecycleError>> {
        Box::pin(async move {
            storage::expire(
                &self.pool,
                session_id(&session.id)?,
                self.machine,
                session,
                self.status.clone(),
            )
            .await?
            .map(Self::snapshot)
            .transpose()
        })
    }

    fn delete<'a>(
        &'a self,
        session: &'a AcpSession,
    ) -> BoxFut<'a, Result<DeleteOutcome, LifecycleError>> {
        Box::pin(async move {
            storage::delete(
                &self.pool,
                session_id(&session.id)?,
                self.machine,
                session,
                self.status.clone(),
            )
            .await
        })
    }
}

fn session_id(id: &str) -> Result<Uuid, LifecycleError> {
    Uuid::parse_str(id).map_err(|_| LifecycleError::SessionNotFound(id.to_owned()))
}

fn changed(reason: &str) -> LifecycleError {
    LifecycleError::WorkspaceIdentity(reason.into())
}
