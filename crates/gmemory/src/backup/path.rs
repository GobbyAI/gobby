use std::path::{Path, PathBuf};

use uuid::Uuid;

pub(crate) fn default_backup_path(
    daemon_home: &Path,
    daemon_working_directory: &Path,
    project: Option<Uuid>,
) -> PathBuf {
    let directory = match project {
        Some(project) => daemon_home.join("backups").join(project.to_string()),
        None => daemon_working_directory.join(".gobby"),
    };
    directory.join("memories.jsonl")
}
