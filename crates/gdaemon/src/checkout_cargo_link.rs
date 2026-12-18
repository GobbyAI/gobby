//! The Cargo target link of a registered checkout: `<checkout>/target` points at the
//! checkout's own folder under the agent build root.
//!
//! Dormant: the Projects domain calls it through [`RegistrationEffects`] once the
//! cwd-marker checkout writer is bound.
//!
//! Ports `agents/cargo_target.py` `link_checkout_cargo_target` and `exclude_checkout_target`.
//! The checkout's files can be agent-written, so every read and write goes through a held
//! folder reached without following a link, as on the worktree create path. Declared
//! differences from Python: the link names the canonical build root; an owner file that
//! names another checkout skips the link; a linked `.git` or `commondir`, or an
//! `info/exclude` that is linked, not a regular file or over 1 MiB, gets no exclude line;
//! a `.git` pointer that is not UTF-8 gets no exclude line where Python raises; a failed
//! link or exclude warns with the error kind, without the path and traceback Python logs.

use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};

use anyhow::Result;
use gobby_projects::projects::cwd_marker_checkout::RegistrationEffects;

use crate::checkout_create_effects::{OWNER_FILE, READ_LIMIT, claim_folder};
use crate::nodes::agents::sandbox::{checkout_component, safe_component};
use crate::provider_project_hooks::files::{Directory, Kind, ProjectFiles};

const TARGET: &str = "target";

/// Point `<checkout>/target` at its checkout-specific Cargo target folder under
/// `build_root`. True when the link exists afterwards. Nothing fails out of it.
pub fn link_checkout_cargo_target(build_root: &Path, checkout: &Path, project_id: &str) -> bool {
    if !checkout.join("Cargo.toml").is_file() {
        return false;
    }
    // A foreign link or a folder at `target` is Ok(false) and stays silent, as Python
    // only debug-logs it; a failure warns with its step and error kind, never a path.
    match hold(checkout).and_then(|held| Ok((link(build_root, &held, project_id)?, held))) {
        Ok((true, held)) => {
            // Python reports the link whether or not the exclude line was written.
            if let Err(error) = exclude_target(&held) {
                tracing::warn!(kind = ?error_kind(&error), "checkout target exclude failed");
            }
            true
        }
        Ok((false, _)) => false,
        Err(error) => {
            tracing::warn!(kind = ?error_kind(&error), "checkout Cargo target link failed");
            false
        }
    }
}

fn error_kind(error: &anyhow::Error) -> Option<io::ErrorKind> {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<io::Error>())
        .map(io::Error::kind)
}

fn hold(root: &Path) -> Result<Directory> {
    ProjectFiles::new(root)?.real_directory(Path::new(""))
}

fn link(build_root: &Path, held: &Directory, project_id: &str) -> Result<bool> {
    let name = OsStr::new(TARGET);
    let relative = Path::new("cargo-target-v2")
        .join(safe_component(project_id, 80, "unknown-project"))
        .join(checkout_component(&held.path));
    let current = match held.kind(name)? {
        None => None,
        Some(Kind::Link) => Some(held.read_link(name)?),
        Some(_) => return Ok(false),
    };
    if let Some(current) = &current {
        let desired = |root: &Path| *current == root.join(&relative);
        let canonical = build_root.canonicalize().is_ok_and(|root| desired(&root));
        if !desired(build_root) && !canonical && !names_checkout(&held.path.join(current), held) {
            return Ok(false);
        }
    }
    std::fs::create_dir_all(build_root)?;
    let folder = ProjectFiles::new(build_root)?.real_directory(&relative)?;
    claim_folder(&folder, &held.path)?;
    if current.as_deref() != Some(folder.path.as_path()) {
        held.replace_link(&folder.path, name)?;
    }
    Ok(true)
}

/// Whether the folder a link names holds an owner file naming this checkout.
fn names_checkout(destination: &Path, checkout: &Directory) -> bool {
    hold(destination)
        .and_then(|folder| Ok(folder.read(OsStr::new(OWNER_FILE), READ_LIMIT)?))
        .is_ok_and(|owner| owner == checkout.path.as_os_str().as_encoded_bytes())
}

fn exclude_target(held: &Directory) -> Result<()> {
    let Some(common) = common_dir(held) else {
        return Ok(());
    };
    ProjectFiles::new(&common)?
        .real_directory(Path::new("info"))?
        .append_line(OsStr::new("exclude"), "/target", READ_LIMIT)?;
    Ok(())
}

/// The repository folder a checkout shares with its worktrees, read from `.git` and
/// `commondir` without running Git.
fn common_dir(held: &Directory) -> Option<PathBuf> {
    let git = OsStr::new(".git");
    match held.kind(git).ok()?? {
        Kind::Directory => return Some(held.path.join(git)),
        Kind::File => {}
        Kind::Link | Kind::Other => return None,
    }
    let git_dir = against(&held.path, pointer(held, git)?.strip_prefix("gitdir:")?)?;
    let Ok(folder) = hold(&git_dir) else {
        return Some(git_dir);
    };
    let commondir = OsStr::new("commondir");
    match folder.kind(commondir).ok()? {
        // An unreadable commondir falls back as Python's OSError does; a non-UTF-8 one
        // raises in Python, and one over the bound is refused (coordinator 6809096b).
        Some(Kind::File) => match folder.read(commondir, READ_LIMIT) {
            Ok(bytes) => against(&git_dir, &String::from_utf8(bytes).ok()?),
            Err(error) if error.kind() == io::ErrorKind::FileTooLarge => None,
            Err(_) => Some(git_dir),
        },
        Some(Kind::Link) => None,
        _ => Some(git_dir),
    }
}

fn pointer(folder: &Directory, name: &OsStr) -> Option<String> {
    let bytes = folder.read(name, READ_LIMIT).ok()?;
    Some(String::from_utf8(bytes).ok()?.trim().to_owned())
}

fn against(base: &Path, raw: &str) -> Option<PathBuf> {
    let raw = raw.trim();
    (!raw.is_empty()).then(|| base.join(raw))
}

/// The production [`RegistrationEffects`] of a cwd-marker checkout registration.
pub struct CheckoutRegistrationEffects {
    build_root: PathBuf,
}

impl CheckoutRegistrationEffects {
    /// `build_root` is the agent build root, resolved once when the writer is bound, as
    /// Python reads `agent_build.build_root` once at start.
    pub fn new(build_root: PathBuf) -> Self {
        Self { build_root }
    }
}

impl RegistrationEffects for CheckoutRegistrationEffects {
    fn link_cargo_target(&self, root: &Path, project_id: &str) {
        link_checkout_cargo_target(&self.build_root, root, project_id);
    }

    /// Operator text from the registration writer, logged as Python logs it.
    fn warn(&self, message: &str) {
        tracing::warn!("{message}");
    }
}
