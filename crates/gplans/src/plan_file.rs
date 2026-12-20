//! Reading a plan file inside its project checkout.
//!
//! The checkout root is opened once as a directory, before `checkout::normalize_plan_path` decides
//! where the path leads, as Python's `normalize_plan_path` does. After the check the held root must
//! be the directory the canonical root names, by device and inode. The requested components,
//! contained lexically as the check contains them, are then opened below that held root one at a
//! time without following a link, and the file is read from the descriptor whose regular-file type
//! was checked. A link put in place after the check is refused at the open.
//!
//! Limit: the check resolves the root by its path again, so the root's identity is compared
//! afterwards, not carried from the check to the open. The caller controls only the plan path; a
//! root replaced by someone who can write above the checkout is read as that new root.
//!
//! Differences from Python's route, which reads the path as given: a path outside the checkout,
//! missing or not, and a path through a symlink each get a fixed text (F6, F7). No refusal carries
//! an operating system message, and nothing here logs.

use std::fs::File;
use std::io::{ErrorKind, Read};
use std::os::fd::OwnedFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

use gobby_core::checkout_paths::{PathError, Target};

use crate::checkout::{PlanPathError, normalize_plan_path};
use crate::plan_answer::PlanFileOutcome;

/// Read the plan file at `plan_path`, relative to `checkout_root` or absolute, from inside that
/// checkout. A refusal is the answer outcome that ends validation.
pub fn read_plan_file(
    checkout_root: &Path,
    plan_path: &Path,
) -> Result<Vec<u8>, PlanFileOutcome<'static>> {
    // Held before the check, as a directory and without following its last component, so a root
    // swapped in between fails the identity test below.
    let held = Target::resolve(checkout_root, "").and_then(|target| target.root());
    normalize_plan_path(checkout_root, plan_path).map_err(|error| match error {
        PlanPathError::Escape(_) => PlanFileOutcome::OutsideCheckout,
        PlanPathError::Symlink(_) => PlanFileOutcome::SymlinkedPath,
        PlanPathError::Unresolvable { source, .. } if source.kind() == ErrorKind::NotFound => {
            PlanFileOutcome::NotFound
        }
        PlanPathError::MissingCheckout
        | PlanPathError::Checkout { .. }
        | PlanPathError::Unresolvable { .. }
        | PlanPathError::NotRegularFile(_) => PlanFileOutcome::Unreadable,
    })?;
    let held = File::from(held.map_err(|_| PlanFileOutcome::Unreadable)?);
    let root = checkout_root
        .canonicalize()
        .map_err(|_| PlanFileOutcome::Unreadable)?;
    let checked = root.metadata().map_err(|_| PlanFileOutcome::Unreadable)?;
    let opened = held.metadata().map_err(|_| PlanFileOutcome::Unreadable)?;
    if (opened.dev(), opened.ino()) != (checked.dev(), checked.ino()) {
        return Err(PlanFileOutcome::Unreadable);
    }
    let relative = contained(&root, plan_path).ok_or(PlanFileOutcome::OutsideCheckout)?;
    let mut file = Target::below(&OwnedFd::from(held), &relative)
        .and_then(Target::open_file)
        .map_err(refused)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|_| PlanFileOutcome::Unreadable)?;
    Ok(bytes)
}

/// The requested components below `root`, with `.` and `..` collapsed by spelling alone, as the
/// check collapses them; `None` when they leave the root.
fn contained(root: &Path, plan_path: &Path) -> Option<PathBuf> {
    let mut lexical = PathBuf::new();
    for component in root.join(plan_path).components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                lexical.pop();
            }
            _ => lexical.push(component.as_os_str()),
        }
    }
    lexical.strip_prefix(root).ok().map(Path::to_path_buf)
}

/// A refusal at the open, after the path was checked: something changed in between.
fn refused(error: PathError) -> PlanFileOutcome<'static> {
    match error {
        PathError::Outside => PlanFileOutcome::SymlinkedPath,
        PathError::Missing => PlanFileOutcome::NotFound,
        PathError::Denied | PathError::Unopened(_) => PlanFileOutcome::Unreadable,
    }
}
