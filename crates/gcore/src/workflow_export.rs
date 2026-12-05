//! Workflow export roots: the confined destinations Python's template writer publishes rule,
//! variable, agent and pipeline definitions into, and V2's managed coverage manifest subtree.
//!
//! An [`ExportRoot`] is a policy over [`FilesHome`]: the export walk opens every component from
//! `/` down to the kind directory without following a symlink, and admits it under the export
//! rules (`files_home::export_unix`). [`ExportName`] is the one file name an export writes.
//! [`python_gobby_home`] resolves the Gobby home exactly as `paths.py:103-108` does.
#![cfg_attr(not(test), allow(dead_code))]

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use crate::files_home::{FilesHome, FilesHomeError};

/// The definition kinds Python exports, each to its own directory (`paths.py:419-441`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExportKind {
    Rule,
    Variable,
    Agent,
    Pipeline,
}

impl ExportKind {
    /// The kind's directory name under `workflows`.
    pub fn directory(self) -> &'static str {
        match self {
            Self::Rule => "rules",
            Self::Variable => "variables",
            Self::Agent => "agents",
            Self::Pipeline => "pipelines",
        }
    }
}

/// Where an export goes, from trusted application state: a verified project checkout, or the
/// configured Gobby home.
#[derive(Clone, Copy, Debug)]
pub enum ExportScope<'a> {
    /// `<checkout>/.gobby/workflows/<kind>`; the checkout already exists.
    Project(&'a Path),
    /// `<home>/workflows/<kind>`; a missing home is created.
    Global(&'a Path),
}

/// Why an export was refused.
#[derive(Debug, thiserror::Error)]
pub enum ExportError {
    #[error("export name is not a single safe file name")]
    InvalidName,
    #[error("coverage manifest component is not an admitted component")]
    InvalidComponent,
    #[error("could not determine the home directory")]
    HomeUnresolved,
    #[error(transparent)]
    Files(#[from] FilesHomeError),
}

/// One export file name: a stem with `.yaml` appended once.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExportName(String);

impl ExportName {
    /// Refuses a stem containing `/` or NUL, an empty stem, `.` and `..`.
    pub fn new(stem: &str) -> Result<Self, ExportError> {
        let _ = stem;
        Err(ExportError::InvalidName)
    }

    /// The file name, with its `.yaml` suffix.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A held export directory.
#[derive(Debug)]
pub struct ExportRoot {
    home: FilesHome,
}

impl ExportRoot {
    /// Holds the kind directory of `scope`, creating missing governed components.
    pub fn hold(scope: ExportScope<'_>, kind: ExportKind) -> Result<Self, ExportError> {
        let _ = (scope, kind);
        Err(FilesHomeError::Unsupported.into())
    }

    /// Holds `<checkout>/.gobby/plans/coverage/<project>/<root_task>`, whose two last
    /// components must be outputs of Python's `_sanitize` (`coverage_manifest.py:134-144`).
    pub fn hold_coverage_manifest(
        checkout: &Path,
        project: &str,
        root_task: &str,
    ) -> Result<Self, ExportError> {
        let _ = (checkout, project, root_task);
        Err(FilesHomeError::Unsupported.into())
    }

    /// `hold` with `hook` firing during the export walk.
    #[cfg(test)]
    pub(crate) fn hold_hooked(
        scope: ExportScope<'_>,
        kind: ExportKind,
        hook: crate::files_home::hook::Hook,
    ) -> Result<Self, ExportError> {
        let _ = (scope, kind, hook);
        Err(FilesHomeError::Unsupported.into())
    }

    /// `hold_coverage_manifest` with `hook` firing during the export walk.
    #[cfg(test)]
    pub(crate) fn hold_coverage_manifest_hooked(
        checkout: &Path,
        project: &str,
        root_task: &str,
        hook: crate::files_home::hook::Hook,
    ) -> Result<Self, ExportError> {
        let _ = (checkout, project, root_task, hook);
        Err(FilesHomeError::Unsupported.into())
    }
}

/// The home inputs Python's `posixpath.expanduser` reads: `HOME`, and the passwd entry of the
/// real uid (`None`) or of a named account (`Some(name)`).
pub(crate) struct PosixHomeInputs<'a> {
    pub home: Option<&'a [u8]>,
    pub account: &'a dyn Fn(Option<&[u8]>) -> Option<Vec<u8>>,
}

/// The home inputs Python's `ntpath.expanduser` reads, as UTF-16.
#[derive(Default)]
pub(crate) struct WindowsHomeInputs<'a> {
    pub userprofile: Option<&'a [u16]>,
    pub homedrive: Option<&'a [u16]>,
    pub homepath: Option<&'a [u16]>,
    pub username: Option<&'a [u16]>,
}

/// `paths.py:103-108` over POSIX inputs: a missing or blank configured value is the home plus
/// `.gobby`; otherwise the configured value with a leading tilde expanded.
pub(crate) fn posix_gobby_home(
    configured: Option<&[u8]>,
    inputs: &PosixHomeInputs<'_>,
) -> Result<Vec<u8>, ExportError> {
    let _ = (configured, inputs);
    Err(ExportError::HomeUnresolved)
}

/// `paths.py:103-108` over Windows inputs.
pub(crate) fn windows_gobby_home(
    configured: Option<&[u16]>,
    inputs: &WindowsHomeInputs<'_>,
) -> Result<Vec<u16>, ExportError> {
    let _ = (configured, inputs);
    Err(ExportError::HomeUnresolved)
}

/// The Gobby home Python resolves from `GOBBY_HOME` (`configured`) and this process's home
/// inputs. It touches no file. A relative result stays relative, as Python's does.
pub fn python_gobby_home(configured: Option<&OsStr>) -> Result<PathBuf, ExportError> {
    let _ = configured;
    Err(ExportError::HomeUnresolved)
}

#[cfg(test)]
#[path = "workflow_export/tests.rs"]
mod tests;
