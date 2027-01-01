//! Conditional installation and restoration of a terminal checkpoint index.

use std::ffi::OsStr;
use std::fmt;
use std::fs::{File, Metadata, Permissions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

use gix_lock::File as IndexLock;
use gix_lock::acquire::Fail;
use rustix::fs::{AtFlags, renameat, unlinkat};
use serde::{Deserialize, Serialize};

use super::super::STATUS_TIMEOUT;
use super::super::snapshot::{INDEX_CAP, self_contained_index};
use super::object_import::{open_entry, require_entry, same_directory};
use super::refs::{require_protected, require_protected_directory};
use super::terminal_branch::{TerminalBranchError, TerminalBranchUpdate};
use super::{CheckpointCommit, CheckpointView, HeldCheckoutGit, ImportedCheckpointObjects};

pub(super) const INDEX: &str = "index";

/// The authoritative index observed before the private view is staged.
pub struct TerminalIndexOriginal {
    pub(super) own: File,
    view: File,
    pub(super) tip: CheckpointCommit,
    pub(super) index: Option<IndexFile>,
}

/// The installed index and its corresponding recovery evidence.
pub struct TerminalIndexReceipt {
    original: TerminalIndexOriginal,
    installed: Option<IndexFile>,
}

impl fmt::Debug for TerminalIndexReceipt {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TerminalIndexReceipt")
            .finish_non_exhaustive()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum TerminalIndexError {
    #[error("terminal index reconciliation is unavailable")]
    Unavailable,
    #[error("terminal index changed since the expected observation")]
    Conflict,
    #[error("terminal index installation could not be confirmed")]
    InstallUncertain(Box<TerminalIndexReceipt>),
    #[error("terminal index restoration could not be confirmed")]
    RestoreUncertain,
}

impl From<io::Error> for TerminalIndexError {
    fn from(_: io::Error) -> Self {
        Self::Unavailable
    }
}

impl From<TerminalBranchError> for TerminalIndexError {
    fn from(error: TerminalBranchError) -> Self {
        match error {
            TerminalBranchError::Conflict => Self::Conflict,
            _ => Self::Unavailable,
        }
    }
}

#[derive(Clone, Deserialize, PartialEq, Eq, Serialize)]
struct IndexPermissions {
    owner: (u32, u32),
    mode: u32,
}

impl IndexPermissions {
    fn read(metadata: &Metadata) -> Self {
        Self {
            owner: (metadata.uid(), metadata.gid()),
            mode: metadata.mode() & 0o7777,
        }
    }

    fn preserve_on(&self, file: &File) -> io::Result<()> {
        if Self::read(&file.metadata()?).owner != self.owner {
            return Err(unavailable());
        }
        file.set_permissions(Permissions::from_mode(self.mode))?;
        if Self::read(&file.metadata()?) != *self {
            return Err(unavailable());
        }
        Ok(())
    }
}

#[derive(Clone, Deserialize, PartialEq, Eq, Serialize)]
pub(super) struct IndexStamp {
    identity: (u64, u64),
    changed: (i64, i64),
    modified: (i64, i64),
    len: u64,
    permissions: IndexPermissions,
}

impl IndexStamp {
    pub(super) fn read(file: &File) -> io::Result<Self> {
        Self::read_with_links(file, 1)
    }

    pub(super) fn read_linked_anchor(file: &File) -> io::Result<Self> {
        Self::read_with_links(file, 2)
    }

    pub(super) fn matches_after_anchor_link(&self, prepared: &Self) -> bool {
        self.identity == prepared.identity
            && self.modified == prepared.modified
            && self.len == prepared.len
            && self.permissions == prepared.permissions
    }

    fn read_with_links(file: &File, link_count: u64) -> io::Result<Self> {
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.nlink() != link_count || metadata.len() > INDEX_CAP {
            return Err(unavailable());
        }
        Ok(Self {
            identity: (metadata.dev(), metadata.ino()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            len: metadata.len(),
            permissions: IndexPermissions::read(&metadata),
        })
    }
}

pub(super) struct IndexFile {
    // Keep the inode allocated while the token or receipt is held.
    file: File,
    pub(super) stamp: IndexStamp,
    pub(super) bytes: Vec<u8>,
}

impl CheckpointView {
    pub fn capture_terminal_index(
        &self,
        held: &HeldCheckoutGit,
        original_tip: &CheckpointCommit,
        protected: &dyn Fn(&Path) -> bool,
    ) -> Result<TerminalIndexOriginal, TerminalIndexError> {
        let (_, own) = self.protected_index(held, protected)?;
        let view = self.index_view()?;
        let index = read_index(&own)?;
        let private = read_index(&view)?;
        let original_bytes = index.as_ref().map(|entry| entry.bytes.as_slice());
        if original_bytes != private.as_ref().map(|entry| entry.bytes.as_slice()) {
            return Err(TerminalIndexError::Conflict);
        }
        if let Some(bytes) = original_bytes {
            self.require_index_format(bytes)?;
        }
        held.confirm()?;
        Ok(TerminalIndexOriginal {
            own,
            view,
            tip: original_tip.clone(),
            index,
        })
    }

    pub async fn install_terminal_index(
        &mut self,
        held: &HeldCheckoutGit,
        original: TerminalIndexOriginal,
        imported: &ImportedCheckpointObjects,
        protected: &dyn Fn(&Path) -> bool,
    ) -> Result<TerminalIndexReceipt, TerminalIndexError> {
        let staged = self
            .verified_staged_index(held, &original, imported)
            .await?;

        let (path, own) = self.protected_index(held, protected)?;
        if !same_directory(&own, &original.own) {
            return Err(TerminalIndexError::Unavailable);
        }
        let reference = format!("refs/heads/{}", self.checkout.current_branch());
        let branch = self.lock_terminal_tip(
            held,
            TerminalBranchUpdate::new(&reference, imported.checkpoint()),
            protected,
        )?;
        let _lock = lock_index(path)?;
        let permissions = original
            .index
            .as_ref()
            .map(|index| &index.stamp.permissions);
        let replacement = stage_index(path, &staged.bytes, permissions, protected)?;
        require_index_match(&own, original.index.as_ref())?;
        branch.confirm()?;
        publish_index(&own, &replacement)?;

        let installed = confirm_replacement(&own, &replacement, &staged.bytes).ok();
        let receipt = TerminalIndexReceipt {
            original,
            installed,
        };
        if own.sync_all().is_ok()
            && branch.confirm().is_ok()
            && receipt
                .installed
                .as_ref()
                .is_some_and(|index| confirm_index(&own, index).is_ok())
        {
            Ok(receipt)
        } else {
            Err(TerminalIndexError::InstallUncertain(Box::new(receipt)))
        }
    }

    pub fn restore_terminal_index(
        &self,
        held: &HeldCheckoutGit,
        installed: &TerminalIndexReceipt,
        protected: &dyn Fn(&Path) -> bool,
    ) -> Result<(), TerminalIndexError> {
        let (path, own) = self.protected_index(held, protected)?;
        if !same_directory(&own, &installed.original.own)
            || !same_directory(&self.index_view()?, &installed.original.view)
        {
            return Err(TerminalIndexError::Unavailable);
        }
        let expected = installed
            .installed
            .as_ref()
            .ok_or(TerminalIndexError::Unavailable)?;
        let _lock = lock_index(path)?;
        let replacement = installed
            .original
            .index
            .as_ref()
            .map(|index| {
                stage_index(
                    path,
                    &index.bytes,
                    Some(&index.stamp.permissions),
                    protected,
                )
                .map(|file| (file, &index.bytes))
            })
            .transpose()?;
        require_index_match(&own, Some(expected))?;
        held.confirm()?;
        if let Some((replacement, _)) = &replacement {
            publish_index(&own, replacement)?;
        } else {
            unlinkat(&own, INDEX, AtFlags::empty()).map_err(io::Error::from)?;
        }

        own.sync_all()
            .and_then(|()| match replacement {
                Some((file, bytes)) => confirm_replacement(&own, &file, bytes).map(|_| ()),
                None if open_index(&own)?.is_none() => Ok(()),
                None => Err(unavailable()),
            })
            .and_then(|()| held.confirm())
            .map_err(|_| TerminalIndexError::RestoreUncertain)
    }

    pub(super) fn protected_index<'a>(
        &self,
        held: &'a HeldCheckoutGit,
        protected: &dyn Fn(&Path) -> bool,
    ) -> io::Result<(&'a Path, File)> {
        self.protected_common(held, protected)?;
        let (path, own) = held.open_own_directory()?;
        require_protected_directory(path, protected)?;
        require_protected(&path.join(INDEX), protected)?;
        require_protected(&path.join("index.lock"), protected)?;
        Ok((path, own))
    }

    fn index_view(&self) -> io::Result<File> {
        crate::held_directory::open(self.checkout.snapshot.path())
    }

    pub(super) async fn verified_staged_index(
        &self,
        held: &HeldCheckoutGit,
        original: &TerminalIndexOriginal,
        imported: &ImportedCheckpointObjects,
    ) -> Result<IndexFile, TerminalIndexError> {
        let view = self.index_view()?;
        if !same_directory(&view, &original.view) || !imported.still_names_store(held) {
            return Err(TerminalIndexError::Unavailable);
        }
        let staged = read_index(&view)?.ok_or(TerminalIndexError::Unavailable)?;
        self.require_index_format(&staged.bytes)?;
        self.verify_index_checkpoint(&original.tip, imported.checkpoint())
            .await?;
        if !same_directory(&view, &self.index_view()?) {
            return Err(TerminalIndexError::Unavailable);
        }
        confirm_index(&view, &staged)?;
        Ok(staged)
    }

    fn require_index_format(&self, bytes: &[u8]) -> Result<(), TerminalIndexError> {
        if !self_contained_index(bytes, self.checkout.oid_hex_len / 2) {
            return Err(TerminalIndexError::Unavailable);
        }
        Ok(())
    }

    async fn verify_index_checkpoint(
        &self,
        original: &CheckpointCommit,
        checkpoint: &CheckpointCommit,
    ) -> Result<(), TerminalIndexError> {
        let parent = format!("{}^", checkpoint.as_str());
        let parent = self
            .object_id(&["rev-parse", "--verify", &parent])
            .await
            .map_err(|_| TerminalIndexError::Unavailable)?;
        let head = self
            .object_id(&["rev-parse", "--verify", "HEAD^{commit}"])
            .await
            .map_err(|_| TerminalIndexError::Unavailable)?;
        if parent != original.as_str() || head != original.as_str() {
            return Err(TerminalIndexError::Conflict);
        }
        self.run(
            &[
                "--no-optional-locks",
                "diff-index",
                "--cached",
                "--quiet",
                "--no-ext-diff",
                "--no-textconv",
                "--ita-visible-in-index",
                checkpoint.as_str(),
                "--",
            ],
            STATUS_TIMEOUT,
            0,
        )
        .await
        .map_err(|_| TerminalIndexError::Unavailable)?;
        Ok(())
    }
}

fn open_index(directory: &File) -> io::Result<Option<File>> {
    match open_entry(directory, OsStr::new(INDEX)) {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn read_index(directory: &File) -> io::Result<Option<IndexFile>> {
    let Some(file) = open_index(directory)? else {
        return Ok(None);
    };
    let stamp = IndexStamp::read(&file)?;
    let mut bytes = Vec::new();
    (&file).take(INDEX_CAP + 1).read_to_end(&mut bytes)?;
    let index = IndexFile { file, stamp, bytes };
    if index.bytes.len() as u64 != index.stamp.len {
        return Err(unavailable());
    }
    confirm_index(directory, &index)?;
    Ok(Some(index))
}

fn confirm_index(directory: &File, index: &IndexFile) -> io::Result<()> {
    require_entry(directory, OsStr::new(INDEX), &index.file)?;
    if IndexStamp::read(&index.file)? != index.stamp {
        return Err(unavailable());
    }
    Ok(())
}

pub(super) fn require_index_match(
    directory: &File,
    expected: Option<&IndexFile>,
) -> Result<(), TerminalIndexError> {
    let observed = read_index(directory)?;
    match (observed.as_ref(), expected) {
        (Some(observed), Some(expected))
            if observed.stamp == expected.stamp && observed.bytes == expected.bytes =>
        {
            Ok(())
        }
        (None, None) => Ok(()),
        _ => Err(TerminalIndexError::Conflict),
    }
}

pub(super) fn lock_index(path: &Path) -> Result<IndexLock, TerminalIndexError> {
    IndexLock::acquire_to_update_resource(path.join(INDEX), Fail::Immediately, None)
        .map_err(|_| TerminalIndexError::Unavailable)
}

fn stage_index(
    path: &Path,
    bytes: &[u8],
    permissions: Option<&IndexPermissions>,
    protected: &dyn Fn(&Path) -> bool,
) -> io::Result<tempfile::NamedTempFile> {
    let mut staged = tempfile::Builder::new()
        .prefix(".gobby-terminal-index-")
        .tempfile_in(path)?;
    require_protected(staged.path(), protected)?;
    staged.write_all(bytes)?;
    if let Some(permissions) = permissions {
        permissions.preserve_on(staged.as_file())?;
    }
    staged.as_file().sync_all()?;
    Ok(staged)
}

fn publish_index(directory: &File, staged: &tempfile::NamedTempFile) -> io::Result<()> {
    let name = staged.path().file_name().ok_or_else(unavailable)?;
    require_entry(directory, name, staged.as_file())?;
    renameat(directory, name, directory, INDEX).map_err(io::Error::from)
}

fn confirm_replacement(
    directory: &File,
    staged: &tempfile::NamedTempFile,
    expected: &[u8],
) -> io::Result<IndexFile> {
    let index = read_index(directory)?.ok_or_else(unavailable)?;
    if index.stamp != IndexStamp::read(staged.as_file())? || index.bytes != expected {
        return Err(unavailable());
    }
    Ok(index)
}

fn unavailable() -> io::Error {
    io::Error::other("terminal index custody could not be confirmed")
}
