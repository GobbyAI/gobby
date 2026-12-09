//! The folder the web UI is served from: `find_web_dir` (`src/gobby/cli/utils_ui.py:66-112`).

use std::path::{Path, PathBuf};

use gobby_core::vite_process::Environment;

pub(super) fn package_from_env(environment: &Environment) -> Option<PathBuf> {
    super::string_env(environment, "GOBBY_PACKAGE_WEB_DIR")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
}

/// Where a search looks, and what counts as found.
#[derive(Clone, Copy, Debug)]
pub struct WebDirSearch<'a> {
    /// `ui.web_dir`, when the search reads the configuration. A leading `~` is the home that
    /// `environment` names, and a relative path is one below `cwd`.
    pub configured: Option<&'a str>,
    /// Whether only a source folder counts, one that holds `package.json`. Otherwise a built
    /// one does too, one that holds `dist/index.html`. Python requires a source folder whenever
    /// `ui.mode` is `dev` (`src/gobby/cli/utils_ui.py:75`).
    pub source_required: bool,
    /// The folder this process runs in. Its `web` counts inside a Gobby checkout.
    pub cwd: Option<&'a Path>,
    /// The web folder of an installed Gobby. A release ships `dist` alone there.
    pub package: Option<&'a Path>,
    pub environment: &'a Environment,
}

impl WebDirSearch<'_> {
    /// The first of the configured folder, the checkout's and the installed one that counts.
    pub fn find(&self) -> Option<PathBuf> {
        self.configured
            .filter(|dir| !dir.is_empty())
            .map(|dir| {
                let env = |key: &str| super::string_env(self.environment, key);
                let path = crate::logging::settings::expand_user(&env, Path::new(dir));
                match self.cwd {
                    Some(cwd) => cwd.join(path),
                    None => path,
                }
            })
            .filter(|path| self.qualifies(path))
            .or_else(|| {
                self.cwd
                    .filter(|cwd| cwd.ancestors().any(is_gobby_project))
                    .map(|cwd| cwd.join("web"))
                    .filter(|path| self.qualifies(path))
            })
            .or_else(|| {
                self.package
                    .filter(|path| self.qualifies(path))
                    .map(Path::to_owned)
            })
    }

    fn qualifies(&self, path: &Path) -> bool {
        path.join("package.json").exists()
            || (!self.source_required && path.join("dist/index.html").exists())
    }
}

fn is_gobby_project(path: &Path) -> bool {
    path.join("src/gobby/install/shared").is_dir()
        && std::fs::read_to_string(path.join("pyproject.toml")).is_ok_and(|contents| {
            contents.contains("name = \"gobby\"") || contents.contains("name = 'gobby'")
        })
}
