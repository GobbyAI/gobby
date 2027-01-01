//! Typed monitor checkpoint refs in the held authoritative namespace.

use std::fs::{self, File};
use std::io::{self, ErrorKind, Read as _, Write as _};
use std::num::NonZeroU64;
use std::path::Path;

use gix_lock::{File as RefLock, acquire::Fail};
use rustix::fs::{AtFlags, Dir, Mode, linkat, mkdirat, statat};
use uuid::Uuid;

use super::object_import::{
    ObjectCheck, open_directory, open_entry, require_entry, verify_import_custody,
};
use super::{CheckpointView, HeldCheckoutGit, ImportedCheckpointObjects, Unavailable};
use crate::git_checkout::snapshot::{LINE_CAP, REF_COUNT_CAP, valid_loose_ref};

#[derive(Debug, PartialEq, Eq)]
pub struct CheckpointRef(String);

impl CheckpointRef {
    pub fn new(task: Uuid, sequence: NonZeroU64) -> Self {
        Self(format!("{}/{sequence}", task_prefix(task)))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum CheckpointRefError {
    #[error("checkpoint ref publication is unavailable")]
    Unavailable,
    #[error("checkpoint ref already exists")]
    Conflict,
    #[error("checkpoint ref publication could not be confirmed")]
    CommitUncertain,
}

impl From<io::Error> for CheckpointRefError {
    fn from(_: io::Error) -> Self {
        Self::Unavailable
    }
}

impl CheckpointView {
    /// Read the largest direct numeric suffix in this task's protected Git namespace.
    pub fn highest_checkpoint_sequence(
        &self,
        held: &HeldCheckoutGit,
        task: Uuid,
        protected: &dyn Fn(&Path) -> bool,
    ) -> Result<u64, Unavailable> {
        let (common_path, common) = self
            .protected_common(held, protected)
            .map_err(|_| Unavailable)?;
        let prefix = task_prefix(task);
        let relative = Path::new(&prefix);
        let oid_len = self.checkout.oid_hex_len;
        let mut highest = 0;
        if let Some(directory) =
            open_ref_directory(common_path, &common, relative, false, protected)
                .map_err(|_| Unavailable)?
        {
            let task_path = common_path.join(relative);
            for (index, entry) in Dir::read_from(&directory)
                .map_err(|_| Unavailable)?
                .enumerate()
            {
                if index >= REF_COUNT_CAP {
                    return Err(Unavailable);
                }
                let entry = entry.map_err(|_| Unavailable)?;
                let name = entry.file_name().to_str().map_err(|_| Unavailable)?;
                if let Some(number) = numeric_suffix(name.as_bytes()) {
                    let path = task_path.join(name);
                    require_protected(&path, protected).map_err(|_| Unavailable)?;
                    let file = open_entry(&directory, name.as_ref()).map_err(|_| Unavailable)?;
                    let metadata = file.metadata().map_err(|_| Unavailable)?;
                    if metadata.is_dir() {
                        continue;
                    }
                    if !metadata.is_file() || metadata.len() > LINE_CAP {
                        return Err(Unavailable);
                    }
                    let mut data = Vec::new();
                    (&file)
                        .take(LINE_CAP + 1)
                        .read_to_end(&mut data)
                        .map_err(|_| Unavailable)?;
                    if data.len() as u64 != metadata.len() || !valid_loose_ref(&data, oid_len) {
                        return Err(Unavailable);
                    }
                    highest = highest.max(number);
                }
            }
        }

        let packed = common_path.join("packed-refs");
        require_protected(&packed, protected).map_err(|_| Unavailable)?;
        let prefix = format!("{prefix}/");
        held.visit_packed_refs(oid_len, |name, _| {
            if let Some(number) = name
                .strip_prefix(prefix.as_bytes())
                .and_then(numeric_suffix)
            {
                highest = highest.max(number);
            }
        })
        .map_err(|_| Unavailable)?;
        self.checkout.confirm()?;
        Ok(highest)
    }

    /// Create a monitor ref while the caller retains checkout and namespace protection.
    /// This blocking operation keeps both Git-compatible locks through confirmation.
    pub fn create_checkpoint_ref(
        &self,
        held: &HeldCheckoutGit,
        imported: &ImportedCheckpointObjects,
        reference: &CheckpointRef,
        protected: &dyn Fn(&Path) -> bool,
    ) -> Result<(), CheckpointRefError> {
        let (common_path, common) = self.protected_common(held, protected)?;
        let relative = Path::new(reference.as_str());
        let parent = relative.parent().ok_or_else(unavailable)?;
        let filename = relative.file_name().ok_or_else(unavailable)?;
        let destination = common_path.join(relative);
        let packed = common_path.join("packed-refs");
        for path in [
            &packed,
            &packed.with_extension("lock"),
            &destination,
            &destination.with_extension("lock"),
        ] {
            require_protected(path, protected)?;
        }

        verify_import_custody(
            imported,
            held,
            common_path,
            protected,
            ObjectCheck::Metadata,
        )?;
        let _packed_lock = RefLock::acquire_to_update_resource(&packed, Fail::Immediately, None)
            .map_err(|_| CheckpointRefError::Unavailable)?;
        let directory = open_ref_directory(common_path, &common, parent, true, protected)?
            .ok_or_else(unavailable)?;
        let _destination_lock =
            RefLock::acquire_to_update_resource(&destination, Fail::Immediately, None)
                .map_err(|_| CheckpointRefError::Unavailable)?;

        let mut exists_in_pack = false;
        held.visit_packed_refs(self.checkout.oid_hex_len, |name, _| {
            exists_in_pack |= name == reference.as_str().as_bytes();
        })?;
        match statat(&directory, filename, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(_) => return Err(CheckpointRefError::Conflict),
            Err(rustix::io::Errno::NOENT) if !exists_in_pack => {}
            Err(rustix::io::Errno::NOENT) => return Err(CheckpointRefError::Conflict),
            Err(error) => return Err(io::Error::from(error).into()),
        }

        let mut staged = tempfile::Builder::new()
            .prefix(".gobby-checkpoint-ref-")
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
        self.checkout
            .confirm()
            .map_err(|_| CheckpointRefError::Unavailable)?;
        require_entry(&common, parent.as_os_str(), &directory)?;
        let staged_name = staged.path().file_name().ok_or_else(unavailable)?;
        require_entry(&common, staged_name, staged.as_file())?;
        match linkat(&common, staged_name, &directory, filename, AtFlags::empty()) {
            Ok(()) => {}
            Err(rustix::io::Errno::EXIST) => return Err(CheckpointRefError::Conflict),
            Err(error) => return Err(io::Error::from(error).into()),
        }

        require_entry(&directory, filename, staged.as_file())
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
            .map_err(|_| CheckpointRefError::CommitUncertain)?;
        self.checkout
            .confirm()
            .map_err(|_| CheckpointRefError::CommitUncertain)
    }

    pub(super) fn protected_common<'a>(
        &self,
        held: &'a HeldCheckoutGit,
        protected: &dyn Fn(&Path) -> bool,
    ) -> io::Result<(&'a Path, File)> {
        if self.checkout.verified.as_ref() != Some(held.identity()) {
            return Err(unavailable());
        }
        self.checkout.confirm().map_err(|_| unavailable())?;
        let (path, directory) = held.open_common_directory()?;
        require_protected_directory(path, protected)?;
        Ok((path, directory))
    }
}

fn task_prefix(task: Uuid) -> String {
    format!("refs/gobby/ckpt/{task}")
}

fn numeric_suffix(name: &[u8]) -> Option<u64> {
    if name.is_empty() || name.len() > 20 || !name.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(name)
        .ok()?
        .parse()
        .ok()
        .filter(|&value| value > 0)
}

pub(super) fn require_protected_directory(
    path: &Path,
    protected: &dyn Fn(&Path) -> bool,
) -> io::Result<()> {
    for ancestor in path.ancestors() {
        require_protected(ancestor, protected)?;
        if !fs::symlink_metadata(ancestor)?.is_dir() {
            return Err(unavailable());
        }
    }
    Ok(())
}

pub(super) fn require_protected(path: &Path, protected: &dyn Fn(&Path) -> bool) -> io::Result<()> {
    if !protected(path) {
        return Err(unavailable());
    }
    Ok(())
}

pub(super) fn open_ref_directory(
    common_path: &Path,
    common: &File,
    relative: &Path,
    create: bool,
    protected: &dyn Fn(&Path) -> bool,
) -> io::Result<Option<File>> {
    let mut directory = common.try_clone()?;
    let mut path = common_path.to_path_buf();
    for component in relative.components() {
        let std::path::Component::Normal(name) = component else {
            return Err(unavailable());
        };
        path.push(name);
        require_protected(&path, protected)?;
        let name = name.to_str().ok_or_else(unavailable)?;
        directory = match open_directory(&directory, name) {
            Ok(opened) => opened,
            Err(error) if error.kind() == ErrorKind::NotFound && !create => return Ok(None),
            Err(error) if error.kind() == ErrorKind::NotFound => {
                match mkdirat(&directory, name, Mode::from_bits_truncate(0o755)) {
                    Ok(()) => directory.sync_all()?,
                    Err(rustix::io::Errno::EXIST) => {}
                    Err(error) => return Err(error.into()),
                }
                open_directory(&directory, name)?
            }
            Err(error) => return Err(error),
        };
    }
    Ok(Some(directory))
}

fn unavailable() -> io::Error {
    ErrorKind::PermissionDenied.into()
}
