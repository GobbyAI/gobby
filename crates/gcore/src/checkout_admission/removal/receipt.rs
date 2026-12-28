use std::fs::File;
use std::io::{Read as _, Write as _};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use rustix::fs::{AtFlags, Dir, Mode, OFlags, fsync, mkdirat, openat, renameat, unlinkat};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{Kind, Witness};

const MAX_RECEIPT: u64 = 16 * 1024;
const DIR_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

/// Database facts that must still match the deleting row before each effect.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Reservation {
    pub machine: Uuid,
    pub project: Uuid,
    pub row: Uuid,
    pub version: String,
    pub kind: Kind,
    pub path: PathBuf,
    pub source: PathBuf,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Receipt {
    pub reservation: Reservation,
    pub epoch: i64,
    #[serde(default)]
    pub intent: ReceiptIntent,
    pub witness: Witness,
}

/// The durable disposition authorized when the checkout was reserved.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReceiptIntent {
    Delete,
    Expire,
    Abandon,
    #[default]
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum ReceiptError {
    #[error("receipt_missing")]
    Missing,
    #[error("receipt_invalid")]
    Invalid,
    #[error("receipt_version_changed")]
    Changed,
    #[error("receipt_busy")]
    Busy,
}

impl Receipt {
    /// Publish before any effect. A leftover file cannot block a new reservation.
    pub fn save(&self, home: &Path) -> Result<(), ReceiptError> {
        let directory = open_directory(home, true)?.0;
        lock_mutation(&directory)?;
        let name = filename(self.reservation.row);
        let temporary = format!(".{name}.tmp-{}", Uuid::new_v4());
        let bytes = serde_json::to_vec(self).map_err(|_| ReceiptError::Invalid)?;
        if u64::try_from(bytes.len()).map_or(true, |length| length > MAX_RECEIPT) {
            return Err(ReceiptError::Invalid);
        }
        let result = (|| {
            let fd = openat(
                &directory,
                temporary.as_str(),
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::RUSR | Mode::WUSR,
            )?;
            let mut file = File::from(fd);
            file.write_all(&bytes)?;
            file.sync_all()?;
            renameat(&directory, temporary.as_str(), &directory, name.as_str())?;
            remove_abandoned_temps(&directory, &name);
            fsync(&directory)?;
            Ok::<_, std::io::Error>(())
        })();
        if result.is_err() {
            let _ = unlinkat(&directory, temporary.as_str(), AtFlags::empty());
            return Err(ReceiptError::Invalid);
        }
        Ok(())
    }

    pub fn load(home: &Path, reservation: &Reservation) -> Result<Self, ReceiptError> {
        let (directory, owner) = open_directory(home, false)?;
        read(&directory, owner, reservation)
    }

    /// Bounded scan for receipts left by a crash after a database commit.
    pub fn cleanup_candidates(home: &Path, machine: Uuid) -> Vec<Self> {
        let Ok((directory, owner)) = open_directory(home, false) else {
            return Vec::new();
        };
        let Ok(entries) = Dir::read_from(&directory) else {
            return Vec::new();
        };
        entries
            .take(1024)
            .flatten()
            .filter_map(|entry| {
                let row = entry
                    .file_name()
                    .to_str()
                    .ok()?
                    .strip_suffix(".json")?
                    .parse()
                    .ok()?;
                let receipt = read_file(&directory, owner, row).ok()?;
                (receipt.reservation.machine == machine && receipt.reservation.row == row)
                    .then_some(receipt)
            })
            .collect()
    }

    /// Never remove another version's proof during cleanup of a completed result.
    pub fn remove_completed(&self, home: &Path) -> Result<(), ReceiptError> {
        let (directory, owner) = open_directory(home, false)?;
        lock_mutation(&directory)?;
        if read(&directory, owner, &self.reservation)? != *self {
            return Err(ReceiptError::Changed);
        }
        unlinkat(&directory, filename(self.reservation.row), AtFlags::empty()).map_err(classify)?;
        fsync(&directory).map_err(classify)
    }
}

fn lock_mutation(directory: &File) -> Result<(), ReceiptError> {
    // Keep publication and compare/unlink serialized even if a row moves to a new path.
    match crate::durable_file::try_exclusive_lock(directory) {
        Ok(true) => Ok(()),
        Ok(false) => Err(ReceiptError::Busy),
        Err(_) => Err(ReceiptError::Invalid),
    }
}

fn remove_abandoned_temps(directory: &File, final_name: &str) {
    let prefix = format!(".{final_name}.tmp-");
    if let Ok(entries) = Dir::read_from(directory) {
        for entry in entries.take(1024).flatten() {
            let name = entry.file_name();
            if name.to_bytes().starts_with(prefix.as_bytes()) {
                let _ = unlinkat(directory, name, AtFlags::empty());
            }
        }
    }
}

fn filename(row: Uuid) -> String {
    format!("{row}.json")
}

fn read(directory: &File, owner: u32, reservation: &Reservation) -> Result<Receipt, ReceiptError> {
    let receipt = read_file(directory, owner, reservation.row)?;
    if &receipt.reservation != reservation {
        return Err(ReceiptError::Changed);
    }
    Ok(receipt)
}

fn read_file(directory: &File, owner: u32, row: Uuid) -> Result<Receipt, ReceiptError> {
    let fd = openat(
        directory,
        filename(row),
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(classify)?;
    let file = File::from(fd);
    let metadata = file.metadata().map_err(|_| ReceiptError::Invalid)?;
    if !metadata.is_file()
        || metadata.uid() != owner
        || metadata.mode() & 0o777 != 0o600
        || metadata.nlink() != 1
        || metadata.len() > MAX_RECEIPT
    {
        return Err(ReceiptError::Invalid);
    }
    let mut bytes = Vec::new();
    file.take(MAX_RECEIPT + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| ReceiptError::Invalid)?;
    if u64::try_from(bytes.len()).map_or(true, |length| length > MAX_RECEIPT) {
        return Err(ReceiptError::Invalid);
    }
    serde_json::from_slice(&bytes).map_err(|_| ReceiptError::Invalid)
}

fn open_directory(home: &Path, create: bool) -> Result<(File, u32), ReceiptError> {
    let home = crate::held_directory::open(home).map_err(|_| ReceiptError::Invalid)?;
    let owner = home.metadata().map_err(|_| ReceiptError::Invalid)?.uid();
    let state = child(&home, "state", create)?;
    let state_metadata = state.metadata().map_err(|_| ReceiptError::Invalid)?;
    if state_metadata.uid() != owner || state_metadata.mode() & 0o022 != 0 {
        return Err(ReceiptError::Invalid);
    }
    let directory = child(&state, "checkout-removal", create)?;
    let receipt_metadata = directory.metadata().map_err(|_| ReceiptError::Invalid)?;
    if receipt_metadata.uid() != owner || receipt_metadata.mode() & 0o777 != 0o700 {
        return Err(ReceiptError::Invalid);
    }
    Ok((directory, owner))
}

fn child(parent: &File, name: &str, create: bool) -> Result<File, ReceiptError> {
    if create {
        match mkdirat(parent, name, Mode::RWXU) {
            Ok(()) => fsync(parent).map_err(classify)?,
            Err(Errno::EXIST) => (),
            Err(error) => return Err(classify(error)),
        }
    }
    openat(parent, name, DIR_FLAGS, Mode::empty())
        .map(File::from)
        .map_err(classify)
}

fn classify(error: Errno) -> ReceiptError {
    if error == Errno::NOENT {
        ReceiptError::Missing
    } else {
        ReceiptError::Invalid
    }
}
