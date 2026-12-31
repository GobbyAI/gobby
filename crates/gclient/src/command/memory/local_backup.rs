use std::path::{Component, Path, PathBuf};

use serde_json::Value;
use uuid::Uuid;

use crate::command::operator_dispatch::OperatorContext;
use crate::command::CommandError;

pub(super) fn project_id(cwd: &Path) -> Result<Option<Uuid>, CommandError> {
    let root = cwd
        .canonicalize()
        .map_err(|_| error("the working directory cannot be resolved"))?;
    let marker = root
        .ancestors()
        .map(|directory| directory.join(".gobby/project.json"))
        .find(|path| path.exists());
    let Some(data) = marker.and_then(|path| std::fs::read(path).ok()) else {
        return Ok(None);
    };
    let text = std::str::from_utf8(&data)
        .map_err(|_| error(".gobby/project.json is not valid UTF-8"))?;
    let project = serde_json::from_str::<Value>(text).ok();
    match project.as_ref().and_then(|project| project.get("id")) {
        None | Some(Value::Null | Value::Bool(false)) => Ok(None),
        Some(Value::String(id)) if id.is_empty() => Ok(None),
        Some(Value::String(id)) => id.parse().map(Some).map_err(|_| invalid_project()),
        Some(_) => Err(invalid_project()),
    }
}

pub(super) fn backup_path(
    context: &OperatorContext,
    project: Option<Uuid>,
    explicit: Option<&str>,
) -> Result<PathBuf, CommandError> {
    let Some(explicit) = explicit.filter(|path| !path.is_empty()) else {
        let mut directory = context.gobby_home.join("backups");
        if let Some(id) = project {
            directory.push(id.to_string());
        }
        return Ok(context.cwd.join(directory).join("memories.jsonl"));
    };
    let path = Path::new(explicit).strip_prefix(".").unwrap_or_else(|_| Path::new(explicit));
    let expanded = if path.as_os_str().to_string_lossy().starts_with('~') {
        gobby_core::python_gobby_home(Some(path.as_os_str()))
            .map_err(|_| error("the output path's home directory cannot be resolved"))?
    } else {
        path.to_owned()
    };
    resolve_path(&context.cwd.join(expanded), 40)
}

// Resolve links even when the destination does not exist yet. The writer
// replaces the resolved file, so leaving a final symlink would replace the link.
fn resolve_path(path: &Path, remaining_links: u8) -> Result<PathBuf, CommandError> {
    let mut resolved = PathBuf::new();
    let mut parts = path.components();
    while let Some(part) = parts.next() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                resolved.pop();
            }
            Component::Normal(name) => {
                resolved.push(name);
                if let Ok(target) = std::fs::read_link(&resolved) {
                    let remaining_links = remaining_links
                        .checked_sub(1)
                        .ok_or_else(|| error("the output path contains too many symbolic links"))?;
                    resolved.pop();
                    return resolve_path(
                        &resolved.join(target).join(parts.as_path()),
                        remaining_links,
                    );
                }
            }
            other => resolved.push(other.as_os_str()),
        }
    }
    Ok(resolved)
}

fn invalid_project() -> CommandError {
    error("invalid project_id in .gobby/project.json")
}

pub(super) fn error(message: &str) -> CommandError {
    CommandError {
        code: 1,
        message: format!("Error: {message}"),
    }
}
