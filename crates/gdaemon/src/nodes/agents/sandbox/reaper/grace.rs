//! The exec grace for run roots. A run's pre-commit hooks and its cargo launcher are exec'd
//! from paths under its root, and macOS Gatekeeper can scan an exec'd path after the process
//! starts; a path already gone crashed `syspolicyd` (ENOENT in `staticValidate`). At run end
//! a root is pruned to those two subtrees and marked; a later reap removes it past the grace.
//! Every check and removal goes through held directory handles without following links.

use std::{
    ffi::{CStr, CString},
    io,
    os::fd::{AsFd, OwnedFd},
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use rustix::{
    fs::{
        AtFlags, CWD, Dir, FileType, Mode, OFlags, Stat, fchmod, fstat, openat, statat, unlinkat,
    },
    io::Errno,
};

use super::{EXEC_GRACE_MARKER, current_uid};

/// How long a pruned root is kept. It must outlast the deferred Gatekeeper exec scan; the
/// longest lag observed on this host was seconds, so an hour is a wide margin.
pub(super) const EXEC_GRACE: Duration = Duration::from_secs(60 * 60);

/// The subtrees a run execs from, relative to its root. Nothing inside them is traversed.
const EXEC_SUBTREES: [&[&str]; 2] = [
    &["cache", "xdg-cache-home", "pre-commit"],
    &["assets", "cargo-bin"],
];

const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

/// Prune `root` to its exec subtrees and mark it. `Ok(false)` when the root holds neither
/// subtree (the caller removes it outright); any error means the caller removes it
/// outright, so a root is never partly retained.
pub(super) fn prune_and_mark(root: &Path) -> io::Result<bool> {
    let root = open_owned_directory(CWD, root)?;
    prune_and_mark_held(&root, prune)
}

pub(super) fn prune_and_mark_held(
    root: &OwnedFd,
    prune_held: impl FnOnce(&OwnedFd, &[&[&str]]) -> io::Result<()>,
) -> io::Result<bool> {
    let mut present = Vec::new();
    for subtree in EXEC_SUBTREES {
        if subtree_present(root, subtree)? {
            present.push(subtree);
        }
    }
    if present.is_empty() {
        return Ok(false);
    }
    // An earlier mark is not pruned, so a repeated reap keeps the root's first age; a marker
    // that is not a regular file this user owns fails the check below.
    present.push(&[EXEC_GRACE_MARKER]);
    prune_held(root, &present)?;
    fchmod(root, Mode::from_raw_mode(0o700))?;
    match openat(
        root,
        EXEC_GRACE_MARKER,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o600),
    ) {
        Ok(_) => Ok(true),
        // A root marked by an earlier reap keeps its first mark, so its age stands.
        Err(Errno::EXIST) if marker_age(root, SystemTime::now()).is_some() => Ok(true),
        Err(error) => Err(error.into()),
    }
}

/// Whether a removal of a marked root happened, and if not, why.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Marked {
    /// Not a marked root, or marked for less than the age asked for: left alone.
    Kept,
    /// What the grace kept is gone, marker included; the root too unless something written
    /// after the mark is left in it.
    Removed,
    /// Marked and old enough, but the held-handle removal failed part way; the marker stays.
    Failed,
}

/// Remove what the grace kept under `name` in the held `parent` when it is a real directory
/// this user owns whose regular marker this user owns is older than `min_age`. The marker is
/// never followed or read, and the removal never follows links.
fn remove_marked(parent: &OwnedFd, name: &CStr, now: SystemTime, min_age: Duration) -> Marked {
    let Ok(root) = open_owned_directory(parent, name) else {
        return Marked::Kept;
    };
    if !marker_age(&root, now).is_some_and(|age| age >= min_age) {
        return Marked::Kept;
    }
    match remove_kept(parent, &root, name) {
        Ok(()) => Marked::Removed,
        Err(_) => Marked::Failed,
    }
}

/// Remove only what [`prune_and_mark`] kept: each exec subtree and its emptied parents, then
/// the marker last, then the root when nothing is left in it. Anything else in a marked root
/// was written after the mark (a resumed managed run's launch files), so it stays.
fn remove_kept(parent: &OwnedFd, root: &OwnedFd, name: &CStr) -> io::Result<()> {
    for subtree in EXEC_SUBTREES {
        remove_subtree(root, subtree)?;
    }
    unlinkat(root, EXEC_GRACE_MARKER, AtFlags::empty())?;
    remove_if_empty(parent, name)
}

/// Remove the `subtree` leaf under `root`, then each of its parents that is left empty,
/// innermost first. A missing component means there is nothing more to remove below it.
fn remove_subtree(root: &OwnedFd, subtree: &[&str]) -> io::Result<()> {
    let Some((leaf, parents)) = subtree.split_last() else {
        return Ok(());
    };
    let mut opened: Vec<OwnedFd> = Vec::new();
    for component in parents {
        let at = opened.last().map_or(root.as_fd(), AsFd::as_fd);
        match open_owned_directory(at, *component) {
            Ok(next) => opened.push(next),
            Err(error) if error.raw_os_error() == Some(Errno::NOENT.raw_os_error()) => break,
            Err(error) => return Err(error),
        }
    }
    if opened.len() == parents.len() {
        let at = opened.last().map_or(root.as_fd(), AsFd::as_fd);
        match remove_at(at, *leaf) {
            Err(error) if error.raw_os_error() == Some(Errno::NOENT.raw_os_error()) => {}
            result => result?,
        }
    }
    while let Some(directory) = opened.pop() {
        drop(directory);
        let at = opened.last().map_or(root.as_fd(), AsFd::as_fd);
        remove_if_empty(at, parents[opened.len()])?;
    }
    Ok(())
}

/// `rmdir` of `name` under `parent`, without following links; a directory that is gone or
/// still holds entries is left as it is.
fn remove_if_empty<P: rustix::path::Arg>(parent: impl AsFd, name: P) -> io::Result<()> {
    match unlinkat(parent, name, AtFlags::REMOVEDIR) {
        Ok(()) | Err(Errno::NOENT | Errno::NOTEMPTY) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// [`remove_marked`] for one root path, whatever its mark's age: a new or resumed run with
/// the same id lays out over nothing the grace kept.
pub(super) fn remove_if_marked(root: &Path) -> Marked {
    let (Some(parent), Some(name)) = (root.parent(), root.file_name()) else {
        return Marked::Kept;
    };
    let Ok(parent) = openat(CWD, parent, DIRECTORY, Mode::empty()) else {
        return Marked::Kept;
    };
    let Ok(name) = CString::new(name.as_encoded_bytes()) else {
        return Marked::Kept;
    };
    remove_marked(&parent, &name, SystemTime::now(), Duration::ZERO)
}

/// Remove every marked root under `parent` whose mark is older than [`EXEC_GRACE`]. Returns
/// how many were removed and the paths whose held-handle removal failed.
pub(super) fn remove_expired(parent: &Path, now: SystemTime) -> (usize, Vec<PathBuf>) {
    let Ok(parent_fd) = openat(CWD, parent, DIRECTORY, Mode::empty()) else {
        return (0, Vec::new());
    };
    let Ok(names) = names(&parent_fd) else {
        return (0, Vec::new());
    };
    let mut removed = 0;
    let mut failed = Vec::new();
    for name in names {
        match remove_marked(&parent_fd, &name, now, EXEC_GRACE) {
            Marked::Kept => {}
            Marked::Removed => removed += 1,
            Marked::Failed => {
                if let Ok(name) = name.to_str() {
                    failed.push(parent.join(name));
                }
            }
        }
    }
    (removed, failed)
}

fn marker_age(root: &OwnedFd, now: SystemTime) -> Option<Duration> {
    let stat = statat(root, EXEC_GRACE_MARKER, AtFlags::SYMLINK_NOFOLLOW).ok()?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
        || stat.st_uid != current_uid()
    {
        return None;
    }
    let modified = SystemTime::UNIX_EPOCH + Duration::from_secs(u64::try_from(stat.st_mtime).ok()?);
    Some(now.duration_since(modified).unwrap_or_default())
}

fn open_owned_directory<P: rustix::path::Arg>(parent: impl AsFd, path: P) -> io::Result<OwnedFd> {
    let directory = openat(parent, path, DIRECTORY, Mode::empty())?;
    owned_directory(&fstat(&directory)?)?;
    Ok(directory)
}

fn owned_directory(stat: &Stat) -> io::Result<()> {
    if FileType::from_raw_mode(stat.st_mode) == FileType::Directory && stat.st_uid == current_uid()
    {
        Ok(())
    } else {
        Err(io::Error::other(
            "run root component must be an owned directory",
        ))
    }
}

/// Whether every component of `subtree` is an owned real directory. A missing component
/// means absent; a link or a foreign entry anywhere on the way is an error.
fn subtree_present(root: &OwnedFd, subtree: &[&str]) -> io::Result<bool> {
    let mut directory = None::<OwnedFd>;
    for component in subtree {
        let parent = directory.as_ref().map_or(root.as_fd(), AsFd::as_fd);
        match open_owned_directory(parent, *component) {
            Ok(next) => directory = Some(next),
            Err(error) if error.raw_os_error() == Some(Errno::NOENT.raw_os_error()) => {
                return Ok(false);
            }
            Err(error) => return Err(error),
        }
    }
    Ok(true)
}

/// The names in `directory` besides `.` and `..`, read in full before any is removed:
/// removing entries mid-listing can make a listing skip others.
fn names(directory: &OwnedFd) -> io::Result<Vec<CString>> {
    let mut names = Vec::new();
    for entry in Dir::read_from(directory)? {
        let entry = entry?;
        if !matches!(entry.file_name().to_bytes(), b"." | b"..") {
            names.push(entry.file_name().to_owned());
        }
    }
    Ok(names)
}

/// Remove everything under `directory` except the `keep` subtrees, which are relative to it.
fn prune(directory: &OwnedFd, keep: &[&[&str]]) -> io::Result<()> {
    for name in names(directory)? {
        let name = name.as_c_str();
        let Ok(text) = name.to_str() else {
            remove_at(directory, name)?;
            continue;
        };
        let below: Vec<&[&str]> = keep
            .iter()
            .filter(|path| path.first() == Some(&text))
            .map(|path| &path[1..])
            .collect();
        if below.is_empty() {
            remove_at(directory, name)?;
        } else if below.iter().any(|rest| rest.is_empty()) {
            // A kept subtree: never traversed.
        } else {
            prune(&open_owned_directory(directory, name)?, &below)?;
        }
    }
    Ok(())
}

/// Remove `name` under `parent` without following links: a non-directory is unlinked, a
/// directory is emptied through its own handle and then removed.
fn remove_at<P: rustix::path::Arg + Copy>(parent: impl AsFd, name: P) -> io::Result<()> {
    let parent = parent.as_fd();
    let stat = statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
        return Ok(unlinkat(parent, name, AtFlags::empty())?);
    }
    let directory = openat(parent, name, DIRECTORY, Mode::empty())?;
    for child in names(&directory)? {
        remove_at(&directory, child.as_c_str())?;
    }
    Ok(unlinkat(parent, name, AtFlags::REMOVEDIR)?)
}
