use std::{
    future::ready,
    io::ErrorKind,
    path::PathBuf,
    sync::{Arc, OnceLock},
};

use serde_json::{Value, json};
use uuid::Uuid;

use crate::{backup, store::MemoryStore};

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

        let count = if manager.enabled {
            match self {
                Self::Backup => {
                    let project = manager.backup_project.to_string();
                    backup::export(store, &manager.backup_target, Some(&project), ready(())).await
                }
                Self::Restore => {
                    match backup::restore(Arc::clone(state), &manager.restore_source).await {
                        // Restore emits an I/O error only when reading the configured source.
                        Err(backup::Error::Io(error)) if error.kind() == ErrorKind::NotFound => {
                            Ok(0)
                        }
                        result => result,
                    }
                }
            }
        } else {
            Ok(0)
        };
        match (self, count) {
            (Self::Backup, Ok(count)) => json!({"success": true, "backed_up": count}),
            (Self::Restore, Ok(count)) => json!({"success": true, "restored": count}),
            (_, Err(_)) => failure("Memory backup operation failed"),
        }
    }
}

fn failure(error: &'static str) -> Value {
    json!({"success": false, "error": error})
}
