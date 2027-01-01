//! Conditional advance of the terminal checkout's planned branch.

use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, ErrorKind, Read as _, Write as _};
use std::path::{Path, PathBuf};

use gix_lock::{File as RefLock, acquire::Fail};
use rustix::fs::renameat;

use super::object_import::{ObjectCheck, open_entry, require_entry, verify_import_custody};
use super::refs::{open_ref_directory, require_protected, require_protected_directory};
use super::{CheckpointCommit, CheckpointView, HeldCheckoutGit, ImportedCheckpointObjects};
use crate::git_checkout::snapshot::{LINE_CAP, is_hex, line};

/// The full planned ref name and the object ID recorded before staging.
#[derive(Debug)]
pub struct TerminalBranchUpdate<'a> {
    reference: &'a str,
    expected: &'a CheckpointCommit,
}

impl<'a> TerminalBranchUpdate<'a> {
    pub fn new(reference: &'a str, expected: &'a CheckpointCommit) -> Self {
        Self {
            reference,
            expected,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum TerminalBranchError {
    #[error("terminal branch update is unavailable")]
    Unavailable,
    #[error("terminal checkout no longer matches its planned branch or tip")]
    Conflict,
    #[error("terminal branch update could not be confirmed")]
    CommitUncertain,
}

impl From<io::Error> for TerminalBranchError {
    fn from(_: io::Error) -> Self {
        Self::Unavailable
    }
}

impl CheckpointView {
    /// Advance the planned branch if its held HEAD and current tip still match the plan.
    /// The caller holds the checkout for writing and protects the ref and object paths.
    /// This dormant primitive updates the branch ref only. Reflog and index handling are
    /// required at the terminal publication boundary before enabling a live caller.
    pub fn advance_terminal_branch(
        &self,
        held: &HeldCheckoutGit,
        imported: &ImportedCheckpointObjects,
        update: &TerminalBranchUpdate<'_>,
        protected: &dyn Fn(&Path) -> bool,
    ) -> Result<(), TerminalBranchError> {
        if !update.reference.starts_with("refs/heads/")
            || gix_validate::reference::branch_name(update.reference.as_bytes().into()).is_err()
        {
            return Err(TerminalBranchError::Unavailable);
        }

        let (common_path, common) = self.protected_common(held, protected)?;
        let (own_path, own) = held.open_own_directory()?;
        require_protected_directory(own_path, protected)?;
        let relative = Path::new(update.reference);
        let parent = relative.parent().ok_or(TerminalBranchError::Unavailable)?;
        let name = relative
            .file_name()
            .ok_or(TerminalBranchError::Unavailable)?;
        let destination = common_path.join(relative);
        let oid_len = self.checkout.oid_hex_len;

        verify_import_custody(
            imported,
            held,
            common_path,
            protected,
            ObjectCheck::Metadata,
        )?;
        let _packed_lock = lock_ref(&common_path.join("packed-refs"), protected)?;
        let _head_lock = lock_ref(&own_path.join("HEAD"), protected)?;
        require_head(&own, update.reference)?;
        require_protected(&destination, protected)?;
        let directory = match open_ref_directory(common_path, &common, parent, false, protected)? {
            Some(directory) => directory,
            None => {
                // A packed-only branch may have no loose parent. Check its tip before creating
                // the directory, then recheck after locking the loose destination below.
                if !packed_tip_matches(held, oid_len, update)? {
                    return Err(TerminalBranchError::Conflict);
                }
                open_ref_directory(common_path, &common, parent, true, protected)?
                    .ok_or(TerminalBranchError::Unavailable)?
            }
        };
        let _destination_lock = lock_ref(&destination, protected)?;

        let matches = match read_ref(&directory, name)? {
            Some(bytes) => {
                let tip = line(&bytes)?;
                if !is_hex(tip, oid_len) {
                    return Err(TerminalBranchError::Unavailable);
                }
                tip == update.expected.as_str().as_bytes()
            }
            None => packed_tip_matches(held, oid_len, update)?,
        };
        if !matches {
            return Err(TerminalBranchError::Conflict);
        }

        let mut staged = tempfile::Builder::new()
            .prefix(".gobby-terminal-ref-")
            .tempfile_in(common_path)?;
        require_protected(staged.path(), protected)?;
        writeln!(staged, "{}", imported.checkpoint().as_str())?;
        staged.as_file().sync_all()?;
        verify_import_custody(
            imported,
            held,
            common_path,
            protected,
            ObjectCheck::Contents,
        )?;
        held.confirm()?;
        require_head(&own, update.reference)?;
        require_entry(&common, parent.as_os_str(), &directory)?;
        let staged_name = staged
            .path()
            .file_name()
            .ok_or(TerminalBranchError::Unavailable)?;
        require_entry(&common, staged_name, staged.as_file())?;
        renameat(&common, staged_name, &directory, name).map_err(io::Error::from)?;

        require_entry(&directory, name, staged.as_file())
            .and_then(|_| directory.sync_all())
            .and_then(|_| common.sync_all())
            .and_then(|_| require_entry(&common, parent.as_os_str(), &directory))
            .and_then(|_| {
                verify_import_custody(
                    imported,
                    held,
                    common_path,
                    protected,
                    ObjectCheck::Metadata,
                )
            })
            .and_then(|_| held.confirm())
            .map_err(|_| TerminalBranchError::CommitUncertain)?;
        require_head(&own, update.reference).map_err(|_| TerminalBranchError::CommitUncertain)
    }
}

fn lock_ref(
    path: &Path,
    protected: &dyn Fn(&Path) -> bool,
) -> Result<RefLock, TerminalBranchError> {
    let mut lock_name = path.as_os_str().to_os_string();
    lock_name.push(".lock");
    require_protected(path, protected)?;
    require_protected(&PathBuf::from(lock_name), protected)?;
    RefLock::acquire_to_update_resource(path, Fail::Immediately, None)
        .map_err(|_| TerminalBranchError::Unavailable)
}

fn require_head(own: &File, reference: &str) -> Result<(), TerminalBranchError> {
    let bytes = read_ref(own, OsStr::new("HEAD"))?.ok_or(TerminalBranchError::Unavailable)?;
    if line(&bytes)?.strip_prefix(b"ref: ") == Some(reference.as_bytes()) {
        Ok(())
    } else {
        Err(TerminalBranchError::Conflict)
    }
}

fn read_ref(directory: &File, name: &OsStr) -> io::Result<Option<Vec<u8>>> {
    let file = match open_entry(directory, name) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !file.metadata()?.is_file() {
        return Err(io::Error::from(ErrorKind::InvalidData));
    }
    let mut bytes = Vec::new();
    file.take(LINE_CAP + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > LINE_CAP {
        return Err(io::Error::from(ErrorKind::InvalidData));
    }
    Ok(Some(bytes))
}

fn packed_tip_matches(
    held: &HeldCheckoutGit,
    oid_len: usize,
    update: &TerminalBranchUpdate<'_>,
) -> Result<bool, TerminalBranchError> {
    let mut entries = 0;
    let mut tip_matches = false;
    held.visit_packed_refs(oid_len, |name, oid| {
        if name == update.reference.as_bytes() {
            entries += 1;
            tip_matches = oid == update.expected.as_str().as_bytes();
        }
    })?;
    if entries > 1 {
        return Err(TerminalBranchError::Unavailable);
    }
    Ok(tip_matches)
}
