use std::path::{Path, PathBuf};

#[derive(Debug, Default)]
pub struct GitHookInstallReport {
    pub installed: Vec<String>,
    pub skipped: Vec<String>,
    pub backups: Vec<PathBuf>,
    pub precommit_installed: bool,
    pub error: Option<String>,
}

impl GitHookInstallReport {
    pub fn success(&self) -> bool {
        self.error.is_none()
    }
}

#[derive(Debug, Default)]
pub struct GitHookUninstallReport {
    pub removed: Vec<String>,
    pub not_found: Vec<String>,
    pub error: Option<String>,
}

impl GitHookUninstallReport {
    pub fn success(&self) -> bool {
        self.error.is_none()
    }
}

pub fn install_git_hooks(project_path: &Path) -> GitHookInstallReport {
    install_git_hooks_with_options(project_path, false, true)
}

pub fn install_git_hooks_with_options(
    _project_path: &Path,
    _force: bool,
    _setup_precommit: bool,
) -> GitHookInstallReport {
    GitHookInstallReport {
        error: Some("Git hook installation is unavailable".into()),
        ..GitHookInstallReport::default()
    }
}

pub fn uninstall_git_hooks(_project_path: &Path) -> GitHookUninstallReport {
    GitHookUninstallReport {
        error: Some("Git hook removal is unavailable".into()),
        ..GitHookUninstallReport::default()
    }
}

pub fn get_stale_git_hooks(_project_path: &Path) -> Vec<String> {
    Vec::new()
}

#[cfg(test)]
mod tests;
