//! Workflow export roots: the confined destinations Python's template writer publishes rule,
//! variable, agent and pipeline definitions into, and V2's managed coverage manifest subtree.
//!
//! An [`ExportRoot`] is a policy over [`FilesHome`]: the export walk opens every component from
//! `/` down to the kind directory without following a symlink, and admits it under the export
//! rules (`files_home::export_unix`); on Windows the native carrier walks it by handle with
//! reparse points refused, and a workflow hold also applies the Windows stem policy
//! ([`windows_stem_refused`]). [`ExportName`] is the one file name an export writes.
//! [`python_gobby_home`] resolves the Gobby home exactly as `paths.py:103-108` does.
#![cfg_attr(not(test), allow(dead_code))]

use std::ffi::OsStr;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::files_home::{
    Admitted, Cancel, FilesHome, FilesHomeError, Published, RelPath, Unlinked,
};

#[path = "workflow_export/home.rs"]
mod home;
#[cfg(test)]
use home::{PosixHomeInputs, WindowsHomeInputs, posix_gobby_home, windows_gobby_home};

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
    /// `<home>/workflows/<kind>`; a missing home is created. A relative home is made absolute
    /// against the working directory.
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
    #[error("the observation was made through another export root")]
    ForeignObservation,
    #[error(transparent)]
    Files(#[from] FilesHomeError),
}

/// One export file name: a stem with `.yaml` appended once.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExportName(String);

impl ExportName {
    /// Refuses a stem containing `/` or NUL, an empty stem, `.` and `..`. A workflow hold on
    /// Windows also refuses, before any I/O, a stem [`windows_stem_refused`] names.
    pub fn new(stem: &str) -> Result<Self, ExportError> {
        if stem.is_empty() || stem == "." || stem == ".." || stem.contains(['/', '\0']) {
            return Err(ExportError::InvalidName);
        }
        Ok(Self(format!("{stem}.yaml")))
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
    /// Distinguishes this hold from every other, so an observation is used only by its own.
    id: u64,
    /// A workflow kind directory, whose names the Windows workflow stem policy governs; a
    /// coverage manifest hold keeps the portable name rules.
    workflow: bool,
}

/// A regular file [`ExportRoot::observe`] found, bound to that root: its name, and the file
/// itself, held open until [`ExportRoot::unlink_checked`] consumes the observation, so its
/// identity cannot be reused by another object meanwhile.
#[derive(Debug)]
pub struct ObservedExport {
    root: u64,
    name: ExportName,
    file: Admitted<File>,
}

/// The next [`ExportRoot`] instance id.
static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

/// The anchor of an export walk, whether the anchor may be created, and the suffix below it.
type Destination<'a> = (PathBuf, bool, Vec<&'a str>);

impl ExportRoot {
    /// Holds the kind directory of `scope`, creating missing governed components.
    pub fn hold(scope: ExportScope<'_>, kind: ExportKind) -> Result<Self, ExportError> {
        Self::walk(destination(scope, kind)?, true)
    }

    /// Holds `<checkout>/.gobby/plans/coverage/<project>/<root_task>`, whose two last
    /// components must be outputs of Python's `_sanitize` (`coverage_manifest.py:134-144`).
    pub fn hold_coverage_manifest(
        checkout: &Path,
        project: &str,
        root_task: &str,
    ) -> Result<Self, ExportError> {
        Self::walk(coverage_destination(checkout, project, root_task)?, false)
    }

    /// `hold` with `hook` firing during the export walk.
    #[cfg(test)]
    pub(crate) fn hold_hooked(
        scope: ExportScope<'_>,
        kind: ExportKind,
        hook: crate::files_home::hook::Hook,
    ) -> Result<Self, ExportError> {
        Self::walk_hooked(destination(scope, kind)?, true, hook)
    }

    /// `hold_coverage_manifest` with `hook` firing during the export walk.
    #[cfg(test)]
    pub(crate) fn hold_coverage_manifest_hooked(
        checkout: &Path,
        project: &str,
        root_task: &str,
        hook: crate::files_home::hook::Hook,
    ) -> Result<Self, ExportError> {
        Self::walk_hooked(
            coverage_destination(checkout, project, root_task)?,
            false,
            hook,
        )
    }

    /// Publishes exactly `bytes` as `name`: a 0600 same-directory temp file is written and
    /// synced, the directory links this hold created are synced, the root chain and a regular
    /// or missing leaf are checked again, and the temp is renamed over the name through the
    /// held descriptor, then the directory is synced. A symlink or non-regular leaf is refused
    /// before staging and before the rename. A failure before the rename removes only the temp.
    pub fn replace(&self, name: &ExportName, bytes: &[u8]) -> Result<Published, ExportError> {
        let limit = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        let rel = self.rel(name)?;
        Ok(self.home.write_stream(&rel, bytes, limit, &Cancel::new())?)
    }

    /// The regular file named `name`, or `None` when nothing holds the name. A symlink,
    /// dangling or not, and any other non-regular entry are refused and left in place.
    pub fn observe(&self, name: &ExportName) -> Result<Option<ObservedExport>, ExportError> {
        let rel = self.rel(name)?;
        Ok(self.home.observe(&rel)?.map(|file| ObservedExport {
            root: self.id,
            name: name.clone(),
            file,
        }))
    }

    /// Removes the observed file only when its name still holds that object, through the
    /// held root's capture: another object found there is restored (`Changed`), or parked
    /// when a third took the name (`Conflict`). An observation from another root is refused.
    pub fn unlink_checked(&self, observed: ObservedExport) -> Result<Unlinked, ExportError> {
        if observed.root != self.id {
            return Err(ExportError::ForeignObservation);
        }
        let rel = self.rel(&observed.name)?;
        Ok(self.home.unlink_if(&rel, observed.file.identity())?)
    }

    /// The descendant path of `name`. On Windows a workflow hold first refuses a stem
    /// [`windows_stem_refused`] names, whatever platform created the name.
    fn rel(&self, name: &ExportName) -> Result<RelPath, ExportError> {
        let stem = name.0.strip_suffix(".yaml").unwrap_or(&name.0);
        if cfg!(windows) && self.workflow && windows_stem_refused(stem) {
            return Err(ExportError::InvalidName);
        }
        Ok(RelPath::new(name.as_str())?)
    }

    fn walk(destination: Destination<'_>, workflow: bool) -> Result<Self, ExportError> {
        let (anchor, create, suffix) = destination;
        let home = FilesHome::hold_export(&anchor, create, &suffix)?;
        Ok(Self::held(home, workflow))
    }

    #[cfg(test)]
    fn walk_hooked(
        destination: Destination<'_>,
        workflow: bool,
        hook: crate::files_home::hook::Hook,
    ) -> Result<Self, ExportError> {
        let (anchor, create, suffix) = destination;
        let home = FilesHome::hold_export_hooked(&anchor, create, &suffix, hook)?;
        Ok(Self::held(home, workflow))
    }

    fn held(home: FilesHome, workflow: bool) -> Self {
        let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        Self { home, id, workflow }
    }
}

fn destination(
    scope: ExportScope<'_>,
    kind: ExportKind,
) -> Result<Destination<'static>, ExportError> {
    let absolute = |path: &Path| std::path::absolute(path).map_err(FilesHomeError::from);
    Ok(match scope {
        ExportScope::Project(checkout) => (
            absolute(checkout)?,
            false,
            vec![".gobby", "workflows", kind.directory()],
        ),
        ExportScope::Global(home) => (absolute(home)?, true, vec!["workflows", kind.directory()]),
    })
}

fn coverage_destination<'a>(
    checkout: &Path,
    project: &'a str,
    root_task: &'a str,
) -> Result<Destination<'a>, ExportError> {
    if !sanitized(project) || !sanitized(root_task) {
        return Err(ExportError::InvalidComponent);
    }
    let anchor = std::path::absolute(checkout).map_err(FilesHomeError::from)?;
    Ok((
        anchor,
        false,
        vec![".gobby", "plans", "coverage", project, root_task],
    ))
}

/// The device names Python's `_sanitize` suffixes with `_` (`coverage_manifest.py:18-24`).
fn python_reserved(stem: &str) -> bool {
    let upper = stem.to_ascii_uppercase();
    matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || ["COM", "LPT"].iter().any(|prefix| {
            upper
                .strip_prefix(prefix)
                .is_some_and(|digit| matches!(digit.as_bytes(), [b'1'..=b'9']))
        })
}

/// Whether `component` is a value Python's `_sanitize` can return: allowlisted ASCII, at most
/// 64 bytes, starting and ending with an alphanumeric (`strip("-._")`), except that a reserved
/// device name ends with its added `_`, and an unsuffixed reserved name never appears.
fn sanitized(component: &str) -> bool {
    let bytes = component.as_bytes();
    let allowed = |byte: &u8| byte.is_ascii_alphanumeric() || b"._-".contains(byte);
    let (Some(first), Some(last)) = (bytes.first(), bytes.last()) else {
        return false;
    };
    if bytes.len() > 64 || !bytes.iter().all(allowed) || !first.is_ascii_alphanumeric() {
        return false;
    }
    if last.is_ascii_alphanumeric() {
        return !python_reserved(component);
    }
    *last == b'_' && python_reserved(&component[..component.len() - 1])
}

/// The Gobby home Python resolves from `GOBBY_HOME` (`configured`) and this process's home
/// inputs. It touches no file. A relative result stays relative, as Python's does.
pub fn python_gobby_home(configured: Option<&OsStr>) -> Result<PathBuf, ExportError> {
    home::python_gobby_home(configured)
}

/// Whether Windows refuses `stem` as an export file name: a reserved character
/// (`< > : " / \\ | ? *`, so no stream suffix), a code point below 32, or a reserved device
/// name before the first dot, trailing spaces trimmed, compared ASCII case-insensitively.
pub(crate) fn windows_stem_refused(stem: &str) -> bool {
    if stem
        .chars()
        .any(|c| matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || c < ' ')
    {
        return true;
    }
    let base = stem
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    let numbered = |family: &str| {
        base.strip_prefix(family).is_some_and(|rest| {
            let mut rest = rest.chars();
            matches!(
                (rest.next(), rest.next()),
                (Some('0'..='9' | '\u{b9}' | '\u{b2}' | '\u{b3}'), None)
            )
        })
    };
    matches!(
        base.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || numbered("COM")
        || numbered("LPT")
}

#[cfg(test)]
#[path = "workflow_export/tests.rs"]
mod tests;
