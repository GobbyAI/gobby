use std::{
    future::ready,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};

use gobby_core::mcp::{ToolCaller, ToolContext};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    backup,
    store::{MemoryStore, StoreError},
    write::store::RestoreScope,
};

use super::scope::ToolScope;

const DEFAULT_RESTORE_PATH: &str = ".gobby/memories.jsonl";

pub(crate) struct Manager {
    pub(crate) enabled: bool,
    pub(crate) backup_target: PathBuf,
    pub(crate) restore_source: PathBuf,
    pub(crate) backup_project: Uuid,
}

pub(crate) enum BackupTool {
    Backup,
    Restore,
}

impl BackupTool {
    pub(crate) fn from_name(name: &str) -> Option<Self> {
        match name {
            "backup_memories" => Some(Self::Backup),
            "restore_memories" => Some(Self::Restore),
            _ => None,
        }
    }

    pub(crate) async fn invoke(
        self,
        manager: Option<&Manager>,
        state: &Arc<OnceLock<MemoryStore>>,
        store: &MemoryStore,
        arguments: Value,
    ) -> Value {
        let Some(manager) = manager else {
            return failure("Memory backup manager not available");
        };
        if !arguments.as_object().is_some_and(serde_json::Map::is_empty) {
            return failure("Memory backup tools take no arguments");
        }
        if !manager.enabled {
            return self.outcome(Ok(0));
        }
        let path = match self {
            Self::Backup => &manager.backup_target,
            Self::Restore => &manager.restore_source,
        };
        self.run(path, Some(manager.backup_project), state, store, None)
            .await
    }

    pub(crate) async fn serve(
        self,
        state: &Arc<OnceLock<MemoryStore>>,
        store: &MemoryStore,
        context: &ToolContext,
        arguments: Value,
        startup_directory: Option<&Path>,
    ) -> Value {
        if !arguments.as_object().is_some_and(serde_json::Map::is_empty) {
            return failure("Memory backup tools take no arguments");
        }
        // An unconfined operator without a project covers every project; an unreadable
        // project is a refusal for every caller.
        let verified = match (&context.caller, context.project_id.as_deref()) {
            (Some(_), Some(id)) => Uuid::parse_str(id).ok().map(Some),
            (Some(ToolCaller::ApiKey { .. } | ToolCaller::Browser { .. }), None) => Some(None),
            _ => None,
        };
        let Some(project) = verified else {
            return failure("Memory backup requires a verified project");
        };
        let family = store.family_context();
        let epoch = family.config_epoch();
        if epoch.revision <= 0 {
            return failure("Memory backup configuration not available");
        }
        let values = epoch.active_values;
        let enabled = match values.get("memory_backup.enabled") {
            None => true,
            Some(Value::Bool(enabled)) => *enabled,
            Some(_) => return failure("Memory backup configuration is invalid"),
        };
        if !enabled {
            return failure("Memory backup manager not available");
        }
        let scope = if matches!(self, Self::Restore) {
            let caller = match ToolScope::of(context) {
                Ok(caller) => caller,
                Err(error) => return error,
            };
            if caller.current_project != project {
                return failure("Memory restore project is outside the verified scope");
            }
            project.map(|project| RestoreScope {
                project,
                allow_global: !caller.confined,
            })
        } else {
            None
        };
        let configured = match values.get("memory_backup.backup_path") {
            None => DEFAULT_RESTORE_PATH,
            Some(Value::String(path)) if !path.trim().is_empty() => path,
            Some(_) => return failure("Memory backup configuration is invalid"),
        };
        let path = if matches!(self, Self::Backup) && configured == DEFAULT_RESTORE_PATH {
            let home = family.home();
            backup::default_backup_path(home, startup_directory.unwrap_or(home), project)
        } else {
            match configured_path(
                store,
                context,
                project,
                startup_directory,
                Path::new(configured),
            )
            .await
            {
                Some(path) => path,
                None if matches!(self, Self::Restore) => {
                    return failure("Memory restore source not available");
                }
                None => return failure("Memory backup target not available"),
            }
        };
        self.run(&path, project, state, store, scope).await
    }

    async fn run(
        self,
        path: &Path,
        project: Option<Uuid>,
        state: &Arc<OnceLock<MemoryStore>>,
        store: &MemoryStore,
        scope: Option<RestoreScope>,
    ) -> Value {
        let count = match self {
            Self::Backup => {
                let project = project.map(|id| id.to_string());
                backup::export(store.pool(), path, project.as_deref(), ready(())).await
            }
            Self::Restore => {
                match backup::restore_with_scope(Arc::clone(state), path, scope).await {
                    // Restore emits an I/O error only when reading the configured source.
                    Err(backup::Error::Io(error)) if error.kind() == ErrorKind::NotFound => Ok(0),
                    result => result,
                }
            }
        };
        self.outcome(count)
    }

    fn outcome(self, count: Result<usize, backup::Error>) -> Value {
        match (self, count) {
            (Self::Backup, Ok(count)) => json!({"success": true, "backed_up": count}),
            (Self::Restore, Ok(count)) => json!({"success": true, "restored": count}),
            (_, Err(backup::Error::Store(StoreError::RestoreScope(reason)))) => failure(reason),
            (_, Err(backup::Error::OtherProject(path))) => failure(&format!(
                "Memory backup refused: {} holds another project's memories or lines whose \
                 project cannot be read. Move the file away, or unset \
                 memory_backup.backup_path to give each project its own backup file.",
                path.display()
            )),
            (_, Err(_)) => failure("Memory backup operation failed"),
        }
    }
}

async fn configured_path(
    store: &MemoryStore,
    context: &ToolContext,
    project: Option<Uuid>,
    startup_directory: Option<&Path>,
    configured: &Path,
) -> Option<PathBuf> {
    if configured.is_absolute() {
        return Some(configured.to_owned());
    }
    let machine = context
        .machine_id
        .as_deref()
        .and_then(|id| Uuid::parse_str(id).ok());
    if let (Some(project), Some(machine)) = (project, machine) {
        let connection = store.pool().get().await.ok()?;
        let row = connection
            .query_opt(
                "SELECT root_path FROM project_checkouts WHERE project_id = $1 AND machine_id = $2",
                &[&project, &machine],
            )
            .await
            .ok()?;
        if let Some(row) = row {
            let root = PathBuf::from(row.try_get::<_, String>(0).ok()?);
            return root.is_absolute().then(|| root.join(configured));
        }
    }
    startup_directory.map(|root| root.join(configured))
}

fn failure(error: &str) -> Value {
    json!({"success": false, "error": error})
}
