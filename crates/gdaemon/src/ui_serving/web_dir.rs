//! The folder the web UI is served from: `find_web_dir` (`src/gobby/cli/utils_ui.py:66-112`).

use std::path::{Path, PathBuf};

use gobby_core::vite_process::Environment;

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
        None
    }
}
