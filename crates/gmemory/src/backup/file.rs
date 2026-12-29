use std::{fs, io::ErrorKind, path::Path};

use gobby_core::durable_file::{durable_replace, exclusive_export_file_lock};
use serde_json::Value;

use super::{Error, Result, format};

/// Replace the file at `path`. The export of one `project` never replaces another project's
/// memories; an export of every project replaces any file.
pub(super) fn export(path: &Path, records: &[Value], project: Option<&str>) -> Result<()> {
    let bytes = format::encode(records)?;
    let _lock = exclusive_export_file_lock(path)?;
    if bytes.is_empty() && path.try_exists()? {
        return Ok(());
    }
    if let Some(project) = project
        && holds_another_project(path, project)?
    {
        return Err(Error::OtherProject(path.to_owned()));
    }
    durable_replace(path, bytes.as_bytes(), 0o600)?;
    Ok(())
}

/// Whether any record in the file names another owner. A line without a readable owner
/// belongs to no project.
fn holds_another_project(path: &Path, project: &str) -> Result<bool> {
    let contents = match fs::read(path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    Ok(contents
        .split(|byte| *byte == b'\n')
        .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
        .any(|record| {
            record["project_id"]
                .as_str()
                .is_some_and(|owner| owner != project)
        }))
}
