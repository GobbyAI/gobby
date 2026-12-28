//! Daemon host for durable web-chat session creation.

use std::path::PathBuf;
use std::sync::Arc;

use gobby_chat::resume_read::CurrentChatPolicy;
use gobby_chat::session_create::{
    CreateError, Registration, RegistrationContext, SessionCreateHost,
};
use gobby_chat::ws_config::ChatMode;
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_sessions::model::SessionRow;
use gobby_sessions::register::{WebChatRegistration, register_web_chat_in};
use gobby_sessions::store::{RowLock, SessionSelector, session_rows};
use uuid::Uuid;

pub struct NativeSessionCreate {
    pool: Arc<Pool>,
    machine_id: Uuid,
    policy: Arc<CurrentChatPolicy>,
}

impl NativeSessionCreate {
    pub fn new(pool: Arc<Pool>, machine_id: Uuid, policy: Arc<CurrentChatPolicy>) -> Self {
        Self {
            pool,
            machine_id,
            policy,
        }
    }
}

pub(super) fn local_model(source: &str, model: Option<&str>) -> bool {
    [Some(source), model].into_iter().flatten().any(|name| {
        name.trim()
            .get(.."endpoint:".len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("endpoint:"))
    })
}

pub(super) async fn session_by_id(
    tx: &Transaction<'_>,
    id: Uuid,
    lock: RowLock,
) -> Result<Option<SessionRow>, TransactionError> {
    Ok(session_rows(tx, SessionSelector::SessionIds(&[id]), lock)
        .await?
        .pop())
}

#[derive(Debug)]
enum RegisterError {
    MachineMissing,
    ProjectMissing,
    Internal,
}

impl From<TransactionError> for RegisterError {
    fn from(error: TransactionError) -> Self {
        tracing::warn!(
            class = error.log_class(),
            "Web chat session registration failed"
        );
        Self::Internal
    }
}

impl SessionCreateHost for NativeSessionCreate {
    fn resolve_project<'a>(
        &'a self,
        cwd: Option<&'a str>,
    ) -> BoxFut<'a, Result<String, CreateError>> {
        let default_project = cwd.is_none();
        let cwd = cwd.filter(|cwd| !cwd.is_empty()).map(PathBuf::from);
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                if default_project
                    && let Ok(project) = std::env::var("GOBBY_PROJECT_ID")
                    && !project.is_empty()
                {
                    return Ok(project);
                }
                let cwd = if let Some(cwd) = cwd {
                    std::path::absolute(cwd).map_err(|_| CreateError::Internal)?
                } else {
                    std::env::current_dir().map_err(|_| CreateError::Internal)?
                };
                let root = cwd.canonicalize().unwrap_or_else(|_| cwd.clone());
                root.ancestors()
                    .map(|dir| dir.join(".gobby/project.json"))
                    .find(|path| path.exists())
                    .and_then(|path| std::fs::read_to_string(path).ok())
                    .and_then(|contents| gobby_core::project::parse_project_id(&contents).ok())
                    .ok_or_else(|| {
                        CreateError::InvalidValue(format!(
                            "No .gobby/project.json found in {} or parents. Run 'gobby init' to initialize a project.",
                            cwd.display()
                        ))
                    })
            })
            .await
            .map_err(|_| CreateError::Internal)?
        })
    }

    fn registration_context(
        &self,
        source: &str,
        model: Option<&str>,
    ) -> Result<RegistrationContext, CreateError> {
        Ok(RegistrationContext {
            machine_id: self.machine_id,
            is_local: local_model(source, model),
            sandbox_policy_hash: (self.policy)().to_string(),
        })
    }

    fn register(&self, input: Registration) -> BoxFut<'_, Result<SessionRow, CreateError>> {
        Box::pin(async move {
            if let Some(mode) = &input.chat_mode
                && ChatMode::parse(mode).is_none()
            {
                return Err(CreateError::InvalidValue(format!(
                    "Invalid chat_mode '{mode}'. Must be one of: accept_edits, bypass, normal, plan"
                )));
            }
            let project = Uuid::parse_str(&input.project_id)
                .map_err(|_| CreateError::InvalidValue("Invalid project ID".into()))?;
            let row = self.pool.fenced_transaction(None, async |tx| {
                if tx.query_opt("SELECT id FROM machines WHERE id = $1 FOR KEY SHARE", &[&self.machine_id])
                    .await?.is_none()
                {
                    return Err(RegisterError::MachineMissing);
                }
                if tx.query_opt("SELECT id FROM projects WHERE id = $1 AND deleted_at IS NULL FOR SHARE", &[&project])
                    .await?.is_none()
                {
                    return Err(RegisterError::ProjectMissing);
                }
                let id = register_web_chat_in(tx, WebChatRegistration {
                    machine_id: self.machine_id,
                    project_id: project,
                    source: input.source,
                    model: input.model.as_deref(),
                    is_local: input.is_local,
                    sandbox_policy_hash: &input.sandbox_policy_hash,
                }).await?;
                if let Some(mode) = &input.chat_mode {
                    tx.execute("UPDATE sessions SET chat_mode = $1 WHERE id = $2", &[mode, &id]).await?;
                }
                session_by_id(tx, id, RowLock::None).await?.ok_or(RegisterError::Internal)
            }).await;
            row.map_err(|error| match error {
                RegisterError::MachineMissing => CreateError::MachineNotRegistered(format!(
                    "Machine {} is not registered; run authenticated enrollment first",
                    self.machine_id
                )),
                RegisterError::ProjectMissing => {
                    CreateError::InvalidValue("Project not found".into())
                }
                RegisterError::Internal => CreateError::Internal,
            })
        })
    }
}
