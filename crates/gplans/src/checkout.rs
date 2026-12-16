use std::io;
use std::path::{Path, PathBuf};

#[derive(Debug, thiserror::Error)]
pub enum PlanPathError {
    #[error("checkout root cannot be resolved: {path}")]
    Checkout { path: PathBuf, source: io::Error },
    #[error("plan path escapes project root: {0}")]
    Escape(PathBuf),
    #[error("symlinked plan paths are forbidden: {0}")]
    Symlink(PathBuf),
    #[error("plan path cannot be resolved: {path}")]
    Unresolvable { path: PathBuf, source: io::Error },
    #[error("plan path is not a regular file: {0}")]
    NotRegularFile(PathBuf),
}

pub fn normalize_plan_path(root: &Path, plan_path: &Path) -> Result<PathBuf, PlanPathError> {
    Ok(root.join(plan_path))
}
