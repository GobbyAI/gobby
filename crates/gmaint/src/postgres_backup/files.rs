//! The files of a backup directory.
//!
//! A dump holds every row of the hub, so its directory and files belong to the owner alone, and
//! no link is followed to or from them.

use std::fs::{self, File};
use std::io::{self, Read as _, Seek as _, Write as _};
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::{DUMP_NAME, METADATA_NAME, SUMS_NAME};
use crate::hub_backup::integrity::{digest_reader, open_exclusive_binary, open_regular_binary};

/// More than either sidecar can hold.
const MAX_SIDECAR: u64 = 1024 * 1024;

/// `path` with the links of its parent resolved. The last component stays as it is, so that a
/// link there is still seen.
fn real(path: &Path) -> io::Result<PathBuf> {
    let path = std::path::absolute(path)?;
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => Ok(parent.canonicalize()?.join(name)),
        _ => Err(io::ErrorKind::InvalidInput.into()),
    }
}

/// Makes `given` an empty directory that only its owner can open.
pub(super) fn private_directory(given: &Path) -> Result<PathBuf, String> {
    let no_directory = || format!("Backup directory is not a directory: {}", given.display());
    let failed = |error: io::Error| {
        format!(
            "Backup directory cannot be used: {}: {error}",
            given.display()
        )
    };
    match fs::symlink_metadata(given) {
        Ok(found) if !found.is_dir() => return Err(no_directory()),
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let mut builder = fs::DirBuilder::new();
            #[cfg(unix)]
            std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
            builder.recursive(true).create(given).map_err(failed)?;
        }
        Err(error) => return Err(failed(error)),
    }
    let directory = real(given).map_err(failed)?;
    if fs::read_dir(&directory).map_err(failed)?.next().is_some() {
        return Err(format!(
            "Backup directory is not empty: {}",
            given.display()
        ));
    }
    close_to_others(&directory).map_err(failed)?;
    Ok(directory)
}

#[cfg(unix)]
fn close_to_others(directory: &Path) -> io::Result<()> {
    use rustix::fs::{Mode, OFlags, fchmod, open};

    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    // Only its owner can change the mode, so another user's directory fails here.
    Ok(fchmod(open(directory, flags, Mode::empty())?, Mode::RWXU)?)
}

#[cfg(not(unix))]
fn close_to_others(_directory: &Path) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

/// Writes a new private file through to the disk.
pub(super) fn write_private(path: &Path, content: &[u8]) -> io::Result<()> {
    let mut file = open_exclusive_binary(path)?;
    file.write_all(content)?;
    file.sync_all()
}

/// Gives the finished dump its name. Everything else must be on the disk before, because the
/// name is what makes the directory a backup.
pub(super) fn publish(directory: &Path, partial: &Path) -> io::Result<()> {
    let held = File::open(directory)?;
    held.sync_all()?;
    fs::rename(partial, directory.join(DUMP_NAME))?;
    held.sync_all()
}

/// Opens a backup file for reading, or says that there is none.
pub(super) fn open_plain(path: &Path) -> Result<Option<File>, String> {
    match real(path).and_then(|path| open_regular_binary(&path)) {
        Ok(file) => Ok(Some(file)),
        Err(error) => match error.kind() {
            io::ErrorKind::NotFound => Ok(None),
            io::ErrorKind::InvalidInput | io::ErrorKind::InvalidData => Err(format!(
                "PostgreSQL backup file is not a plain file: {}",
                path.display()
            )),
            _ => Err(format!(
                "PostgreSQL backup file cannot be read: {}: {error}",
                path.display()
            )),
        },
    }
}

/// A private copy of `dump` without a name, in the file system of `home`. What is checked is then
/// what is restored: nobody can change the copy, not even in place.
pub(super) fn snapshot(mut dump: File, home: &Path) -> io::Result<File> {
    let mut copy = tempfile::tempfile_in(home)?;
    io::copy(&mut dump, &mut copy)?;
    Ok(copy)
}

/// A second handle on `file`, at its start. Both share one position, so they take turns.
pub(super) fn rewound(file: &File) -> io::Result<File> {
    let mut file = file.try_clone()?;
    file.rewind()?;
    Ok(file)
}

pub(super) async fn digest(file: &File) -> Result<String, String> {
    const UNREADABLE: &str = "PostgreSQL dump cannot be read";
    let file = rewound(file).map_err(|_| UNREADABLE)?;
    tokio::task::spawn_blocking(move || digest_reader(file))
        .await
        .map_err(|_| UNREADABLE)?
        .map(|(digest, _)| digest)
        .map_err(|_| UNREADABLE.into())
}

/// The checksum that the files beside the dump record for it.
pub(super) fn recorded_digest(directory: &Path) -> Result<Option<String>, String> {
    let metadata_path = directory.join(METADATA_NAME);
    let invalid = || {
        format!(
            "Invalid PostgreSQL backup metadata: {}",
            metadata_path.display()
        )
    };
    let in_metadata = match read_sidecar(&metadata_path)? {
        Some(text) => match serde_json::from_str(&text) {
            Ok(Value::Object(metadata)) => metadata
                .get("dump_sha256")
                .and_then(Value::as_str)
                .filter(|digest| !digest.is_empty())
                .map(str::to_owned),
            _ => return Err(invalid()),
        },
        None => None,
    };
    let in_sums = read_sidecar(&directory.join(SUMS_NAME))?.and_then(|text| {
        text.lines()
            .filter_map(|line| line.split_once("  "))
            .rfind(|(digest, name)| *name == DUMP_NAME && !digest.is_empty())
            .map(|(digest, _)| digest.to_owned())
    });
    match (in_metadata, in_sums) {
        (Some(metadata), Some(sums)) if metadata != sums => {
            Err("PostgreSQL backup metadata and SHA256SUMS disagree".into())
        }
        (metadata, sums) => Ok(metadata.or(sums)),
    }
}

fn read_sidecar(path: &Path) -> Result<Option<String>, String> {
    let Some(file) = open_plain(path)? else {
        return Ok(None);
    };
    let unreadable = || format!("PostgreSQL backup file cannot be read: {}", path.display());
    let mut text = String::new();
    file.take(MAX_SIDECAR + 1)
        .read_to_string(&mut text)
        .map_err(|_| unreadable())?;
    if text.len() as u64 > MAX_SIDECAR {
        return Err(unreadable());
    }
    Ok(Some(text))
}
