//! The checked patch read for a literal `git apply` (`read_validated_patch`,
//! `_normalization_apply_rewrite.py:59-108`).
//!
//! The hook reads outside the seat sandbox and hands the bytes to the CLI, so it reads
//! only a regular, singly linked file inside the checkout root, through directory
//! descriptors that never follow a symlink below the root. Anything else is refused.

use super::LocalProof;
use std::ffi::OsStr;
use std::path::{Component, Path};

/// The read is bounded: a larger patch stays an unknown-scope write.
const MAX_PATCH_BYTES: usize = 1024 * 1024;
/// Bytes read from the leaf: one past the bound, so an oversized patch is seen.
pub(super) const READ_LIMIT: usize = MAX_PATCH_BYTES + 1;
/// A second hard link could name a file outside the root, so only a sole link is read.
pub(super) const REQUIRE_SINGLE_LINK: bool = true;

pub(super) fn validated_patch_bytes(root: &Path, patch: &Path) -> LocalProof<Vec<u8>> {
    let Some(parts) = relative_parts(root, patch) else {
        return LocalProof::Unproven;
    };
    match read_without_following(root, &parts) {
        Some(raw) if is_complete_patch(&raw) => LocalProof::Proven(raw),
        _ => LocalProof::Unproven,
    }
}

/// `PurePosixPath` keeps exactly two leading slashes as their own anchor.
fn anchor(path: &Path) -> &'static str {
    let text = path.as_os_str().as_encoded_bytes();
    if text.starts_with(b"//") && !text.starts_with(b"///") {
        "//"
    } else if text.starts_with(b"/") {
        "/"
    } else {
        ""
    }
}

/// `patch.relative_to(root).parts`, refused when the anchors differ, or when the parts
/// are empty or hold a `..` part.
fn relative_parts<'a>(root: &Path, patch: &'a Path) -> Option<Vec<&'a OsStr>> {
    if anchor(root) != anchor(patch) {
        return None;
    }
    let parts = patch
        .strip_prefix(root)
        .ok()?
        .components()
        .map(|part| match part {
            Component::Normal(part) => Some(part),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()?;
    (!parts.is_empty()).then_some(parts)
}

fn is_complete_patch(raw: &[u8]) -> bool {
    raw.len() <= MAX_PATCH_BYTES
        && !raw.contains(&0)
        && raw.ends_with(b"\n")
        && std::str::from_utf8(raw).is_ok()
}

/// Read `root/parts` through directory descriptors opened `O_NOFOLLOW`. The leaf is
/// opened non-blocking so a FIFO cannot stall the hook, and a second hard link could
/// name a file outside the root, so only a sole link is read.
#[cfg(unix)]
fn read_without_following(root: &Path, parts: &[&OsStr]) -> Option<Vec<u8>> {
    use rustix::fs::{CWD, FileType, Mode, OFlags, fstat, openat};
    use std::io::Read as _;
    let directory = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let (leaf, parents) = parts.split_last()?;
    let mut parent = openat(CWD, root, directory, Mode::empty()).ok()?;
    for part in parents {
        parent = openat(&parent, *part, directory | OFlags::NOFOLLOW, Mode::empty()).ok()?;
    }
    let leaf_flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let file = openat(&parent, *leaf, leaf_flags, Mode::empty()).ok()?;
    let status = fstat(&file).ok()?;
    if FileType::from_raw_mode(status.st_mode) != FileType::RegularFile
        || (REQUIRE_SINGLE_LINK && status.st_nlink != 1)
    {
        return None;
    }
    let mut raw = Vec::new();
    std::fs::File::from(file)
        .take(READ_LIMIT as u64)
        .read_to_end(&mut raw)
        .ok()?;
    Some(raw)
}

/// Without `O_NOFOLLOW` directory descriptors the confined read cannot be proven.
#[cfg(not(unix))]
fn read_without_following(_root: &Path, _parts: &[&OsStr]) -> Option<Vec<u8>> {
    None
}
