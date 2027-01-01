//! Admit the install directory only when no other account can change it or its path.

use anyhow::{Context, Result, ensure};
use gobby_core::held_directory;
use std::collections::VecDeque;
use std::fs::{self, File, Metadata};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};

const MAX_SYMLINKS: usize = 40;

/// Create the install directory below a trusted path and hold it, writing nothing if refused.
pub(super) fn admit_install_parent(parent: &Path) -> Result<File> {
    let existing = parent
        .ancestors()
        .find(|path| {
            !matches!(fs::symlink_metadata(path), Err(err) if err.kind() == io::ErrorKind::NotFound)
        })
        .context("managed SRT install root is invalid")?;
    resolve_trusted(existing).context("managed SRT install directory is not trusted")?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)
        .context("create managed SRT install directory")?;
    let held =
        held_directory::open(parent).context("managed SRT install directory is not trusted")?;
    resolve_trusted(parent).context("managed SRT install directory is not trusted")?;
    Ok(held)
}

fn resolve_trusted(candidate: &Path) -> Result<PathBuf> {
    ensure!(candidate.is_absolute(), "path must be absolute");
    let mut path = PathBuf::from("/");
    check_entry(&path, &fs::symlink_metadata(&path)?, false)?;
    let mut pending = candidate
        .components()
        .map(|part| part.as_os_str().to_owned())
        .collect::<VecDeque<_>>();
    let mut links = 0;
    while let Some(part) = pending.pop_front() {
        if part == "/" {
            path = PathBuf::from("/");
            continue;
        }
        if part == ".." {
            path.pop();
            continue;
        }
        let entry = path.join(part);
        let metadata = fs::symlink_metadata(&entry)?;
        check_entry(&entry, &metadata, !pending.is_empty())?;
        if metadata.is_symlink() {
            links += 1;
            ensure!(links <= MAX_SYMLINKS, "too many links in the path");
            for part in fs::read_link(&entry)?.components().rev() {
                pending.push_front(part.as_os_str().to_owned());
            }
        } else {
            ensure!(
                pending.is_empty() || metadata.is_dir(),
                "non-directory in the path"
            );
            path = entry;
        }
    }
    check_entry(&path, &fs::symlink_metadata(&path)?, false)?;
    Ok(path)
}

fn check_entry(path: &Path, metadata: &Metadata, ancestor: bool) -> Result<()> {
    // SAFETY: geteuid has no arguments or caller obligations.
    let owner = unsafe { libc::geteuid() };
    ensure!(
        metadata.uid() == 0 || metadata.uid() == owner,
        "untrusted owner at {}",
        path.display()
    );
    if metadata.is_symlink() {
        // Trust the name's protected parent and owner, then check the target separately.
        return Ok(());
    }
    let sticky_ancestor =
        ancestor && metadata.is_dir() && metadata.uid() == 0 && metadata.mode() & 0o1000 != 0;
    ensure!(
        (metadata.is_file() || metadata.is_dir())
            && (sticky_ancestor || metadata.mode() & 0o022 == 0),
        "untrusted file type or permissions at {}",
        path.display()
    );
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsFd;
        use std::os::unix::fs::OpenOptionsExt;

        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        let opened = file.metadata()?;
        ensure!(
            opened.dev() == metadata.dev() && opened.ino() == metadata.ino(),
            "path changed during admission"
        );
        ensure!(
            !gobby_core::held_directory::acl_allows_write(file.as_fd())?,
            "writable ACL at {}",
            path.display()
        );
    }
    Ok(())
}
