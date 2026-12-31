//! The Windows metadata guard, recovery scan and marker writer.
//!
//! Every open passes `FILE_FLAG_OPEN_REPARSE_POINT`, so a final symlink or junction is opened
//! as itself and refused by its attributes. `.gobby` is held without `FILE_SHARE_DELETE`, and a
//! child is accepted only when its final path's parent is the held directory's final path.
//! There is no stale-temp sweep here: a multiply linked project.json is refused.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read as _, Write as _};
use std::os::windows::ffi::OsStringExt as _;
use std::os::windows::fs::OpenOptionsExt as _;
use std::os::windows::io::AsRawHandle as _;
use std::path::{Path, PathBuf};

use windows_sys::Wdk::Storage::FileSystem::{FILE_DIRECTORY_FILE, FILE_OPEN, FILE_OPEN_IF};
use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, GENERIC_WRITE};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, DELETE, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_ATTRIBUTE_TAG_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_NAME_NORMALIZED, FILE_SHARE_DELETE,
    FILE_SHARE_READ, FILE_SHARE_WRITE, FileAttributeTagInfo, GetFileInformationByHandle,
    GetFileInformationByHandleEx, GetFinalPathNameByHandleW, UnlockFileEx, VOLUME_NAME_DOS,
};
use windows_sys::Win32::System::IO::OVERLAPPED;

use crate::files_home::windows::nt;

use super::{ExistingMarker, Metadata, MetadataRefusal, classify_entries};

mod authority;

/// The admitted `.gobby` directory: its handle and the final path taken once at admission.
#[derive(Debug)]
pub(super) struct Dir {
    handle: File,
    held: PathBuf,
}

const SIDECAR: &str = ".project.json.lock";
const METADATA: &str = "project.json";
const RECOVERY: &str = ".project-update-recovery";

/// Every open opens the final component itself and may open a directory.
const OPEN_FLAGS: u32 = FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS;
/// Held handles refuse a rename or delete of their name while open.
const HELD_SHARE: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE;

/// What an open handle names, from its attribute tag.
#[derive(Debug, PartialEq, Eq)]
enum Kind {
    Reparse,
    Directory,
    File,
}

/// Opens `.gobby` as itself: `None` only when it does not exist.
pub(super) fn open_gobby(path: &Path) -> Result<Option<Dir>, MetadataRefusal> {
    let handle = match OpenOptions::new()
        .read(true)
        .share_mode(HELD_SHARE)
        .custom_flags(OPEN_FLAGS)
        .open(path)
    {
        Ok(handle) => handle,
        Err(error) if not_found(&error) => return Ok(None),
        Err(error) => return Err(MetadataRefusal::Unreadable(error.kind())),
    };
    if !matches!(kind(&handle), Ok(Kind::Directory)) {
        return Err(MetadataRefusal::DirectoryInvalid);
    }
    let held = final_path(&handle).map_err(|error| MetadataRefusal::Unreadable(error.kind()))?;
    Ok(Some(Dir { handle, held }))
}

/// Opens or creates the sidecar through the held directory and validates it: a regular file
/// with one link whose parent is the held directory. It is never truncated.
pub(super) fn open_sidecar(dir: &Dir) -> Result<File, MetadataRefusal> {
    let name = nt::entry_name(OsStr::new(SIDECAR)).map_err(|_| MetadataRefusal::LockInvalid)?;
    let sidecar = nt::open_at(
        &dir.handle,
        &name,
        FILE_GENERIC_READ | FILE_GENERIC_WRITE,
        HELD_SHARE,
        FILE_OPEN_IF,
        0,
    )
    .map(File::from)
    .map_err(|_| MetadataRefusal::LockInvalid)?;
    if !matches!(kind(&sidecar), Ok(Kind::File))
        || !matches!(links(&sidecar), Ok(1))
        || !dir.is_parent_of(&sidecar)
    {
        return Err(MetadataRefusal::LockInvalid);
    }
    Ok(sidecar)
}

/// Unlocks byte [0, 1) before the handle closes, as Python's `LK_UNLCK` does.
pub(super) fn release(sidecar: &File) {
    let mut overlapped = OVERLAPPED::default();
    // SAFETY: the handle is owned by `sidecar` and open; `overlapped` names offset 0.
    unsafe { UnlockFileEx(sidecar.as_raw_handle(), 0, 1, 0, &mut overlapped) };
}

/// Checks `.project-update-recovery` under the held lock: absent or empty permits access; any
/// entry is pending evidence; a reparse point, a non-directory or a foreign parent is invalid.
pub(super) fn check_recovery(dir: &Dir) -> Result<(), MetadataRefusal> {
    let recovery = match OpenOptions::new()
        .read(true)
        .share_mode(HELD_SHARE)
        .custom_flags(OPEN_FLAGS)
        .open(dir.held.join(RECOVERY))
    {
        Ok(recovery) => recovery,
        Err(error) if not_found(&error) && dir.still_held() => return Ok(()),
        Err(_) => return Err(MetadataRefusal::RecoveryInvalid),
    };
    if !matches!(kind(&recovery), Ok(Kind::Directory)) || !dir.is_parent_of(&recovery) {
        return Err(MetadataRefusal::RecoveryInvalid);
    }
    let path = final_path(&recovery).map_err(|_| MetadataRefusal::RecoveryInvalid)?;
    let entries = fs::read_dir(path).map_err(|_| MetadataRefusal::RecoveryInvalid)?;
    // `recovery` stays open through the listing, so its name cannot be rebound meanwhile.
    let outcome = classify_entries(entries.map(|entry| entry.map(|entry| entry.file_name())));
    drop(recovery);
    outcome
}

/// Opens project.json through the held directory as itself, refuses a reparse point, a
/// directory, a foreign parent or a second link, and reads it. `None` when it does not exist.
pub(super) fn read_metadata(dir: &Dir) -> Result<Option<Vec<u8>>, MetadataRefusal> {
    read_metadata_bounded(dir, u64::MAX)
}

pub(super) fn read_metadata_bounded(
    dir: &Dir,
    max_bytes: u64,
) -> Result<Option<Vec<u8>>, MetadataRefusal> {
    let file = match OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(OPEN_FLAGS)
        .open(dir.held.join(METADATA))
    {
        Ok(file) => file,
        Err(error) if not_found(&error) => {
            return if dir.still_held() {
                Ok(None)
            } else {
                Err(MetadataRefusal::MetadataInvalid)
            };
        }
        Err(error) => return Err(MetadataRefusal::Unreadable(error.kind())),
    };
    if !matches!(kind(&file), Ok(Kind::File))
        || !matches!(links(&file), Ok(1))
        || !dir.is_parent_of(&file)
    {
        return Err(MetadataRefusal::MetadataInvalid);
    }
    let mut bytes = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|error| MetadataRefusal::Unreadable(error.kind()))?;
    if bytes.len() as u64 > max_bytes {
        return Err(MetadataRefusal::Unreadable(io::ErrorKind::InvalidData));
    }
    Ok(Some(bytes))
}

pub(super) fn store_metadata(
    dir: &Dir,
    metadata: &Metadata,
    existing: ExistingMarker,
) -> io::Result<bool> {
    require_current_writer(dir)?;
    let name = nt::entry_name(OsStr::new(METADATA))?;
    let replace = matches!(existing, ExistingMarker::Replace);
    if !publication_needed(dir, &name, replace)? {
        return Ok(false);
    }

    let mut bytes = serde_json::to_vec_pretty(metadata).map_err(io::Error::other)?;
    bytes.push(b'\n');
    let temp = nt::entry_name(OsStr::new(&format!(
        ".project.json.{}.tmp",
        uuid::Uuid::new_v4()
    )))?;
    let mut staged = File::from(nt::create_private_at(
        &dir.handle,
        &temp,
        FILE_GENERIC_WRITE | DELETE,
    )?);
    let publication = (|| {
        staged.write_all(&bytes)?;
        nt::flush(&staged)?;
        require_current_writer(dir)?;
        if !publication_needed(dir, &name, replace)? {
            return Ok(false);
        }
        // A single-component rename with no RootDirectory stays in the staging file's
        // directory. The stage was created relative to the held .gobby handle.
        match nt::rename(&staged, None, &name, replace) {
            Ok(()) => Ok(true),
            Err(error) if !replace && error.kind() == io::ErrorKind::AlreadyExists => {
                if let Some(file) = open_marker(dir, &name, 0, nt::SHARE_ALL)? {
                    check_regular(&file)?;
                    Ok(false)
                } else {
                    Err(error)
                }
            }
            Err(error) => Err(error),
        }
    })();
    match publication {
        Ok(true) => {
            drop(staged);
            flush_changed_directory(dir)?;
            Ok(true)
        }
        outcome => {
            let cleanup = nt::delete(&staged);
            drop(staged);
            match (outcome, cleanup) {
                (result, Ok(())) => result,
                (Ok(_), Err(cleanup)) => Err(cleanup),
                (Err(error), Err(cleanup)) => Err(io::Error::other(format!(
                    "{error}; project marker staging cleanup failed: {cleanup}"
                ))),
            }
        }
    }
}

pub(super) fn remove_metadata(dir: &Dir) -> io::Result<()> {
    require_current_writer(dir)?;
    let name = nt::entry_name(OsStr::new(METADATA))?;
    let marker = open_marker(dir, &name, DELETE, HELD_SHARE)?.ok_or(io::ErrorKind::NotFound)?;
    check_regular(&marker)?;
    require_current_writer(dir)?;
    nt::delete(&marker)?;
    drop(marker);
    flush_changed_directory(dir)
}

fn open_marker(dir: &Dir, name: &[u16], access: u32, share: u32) -> io::Result<Option<File>> {
    match nt::open_at(&dir.handle, name, access, share, FILE_OPEN, 0) {
        Ok(handle) => Ok(Some(File::from(handle))),
        Err(error) if not_found(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

fn publication_needed(dir: &Dir, name: &[u16], replace: bool) -> io::Result<bool> {
    match open_marker(dir, name, 0, nt::SHARE_ALL)? {
        Some(marker) => {
            check_regular(&marker)?;
            Ok(replace)
        }
        None if replace => Err(io::ErrorKind::NotFound.into()),
        None => Ok(true),
    }
}

fn check_regular(file: &File) -> io::Result<()> {
    let info = nt::info(file)?;
    if info.is_reparse() || info.is_directory() || info.links != 1 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "project metadata requires a regular file with one link",
        ));
    }
    Ok(())
}

fn require_current_writer(dir: &Dir) -> io::Result<()> {
    if !dir.still_held() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "project metadata directory has moved",
        ));
    }
    authority::require_private_writer(&dir.handle)
}

fn flush_changed_directory(dir: &Dir) -> io::Result<()> {
    nt::open_at(
        &dir.handle,
        &[],
        GENERIC_WRITE,
        nt::SHARE_ALL,
        FILE_OPEN,
        FILE_DIRECTORY_FILE,
    )
    .and_then(|directory| nt::flush(&directory))
    .map_err(|error| {
        io::Error::other(format!(
            "project marker changed, but directory durability is uncertain: {error}"
        ))
    })
}

impl Dir {
    /// Whether the held handle still resolves to the final path taken at admission.
    fn still_held(&self) -> bool {
        final_path(&self.handle).is_ok_and(|path| path == self.held)
    }

    /// Whether `child`'s final path sits directly in the held directory.
    fn is_parent_of(&self, child: &File) -> bool {
        final_path(child).is_ok_and(|path| path.parent() == Some(self.held.as_path()))
    }
}

fn not_found(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(code) if code == ERROR_FILE_NOT_FOUND as i32 || code == ERROR_PATH_NOT_FOUND as i32
    )
}

/// The handle's kind from `FileAttributeTagInfo`; a reparse point wins over the other bits.
fn kind(file: &File) -> io::Result<Kind> {
    let mut info = FILE_ATTRIBUTE_TAG_INFO {
        FileAttributes: 0,
        ReparseTag: 0,
    };
    // SAFETY: the handle is open and `info` is writable storage of the size passed.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileAttributeTagInfo,
            (&raw mut info).cast(),
            size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(if info.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        Kind::Reparse
    } else if info.FileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
        Kind::Directory
    } else {
        Kind::File
    })
}

/// The handle's link count from `GetFileInformationByHandle`.
fn links(file: &File) -> io::Result<u32> {
    // SAFETY: the structure is plain data for which all-zero bytes are valid.
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: the handle is open and `info` is writable storage for the structure.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(info.nNumberOfLinks)
}

/// `GetFinalPathNameByHandleW(handle, FILE_NAME_NORMALIZED | VOLUME_NAME_DOS)`.
fn final_path(file: &File) -> io::Result<PathBuf> {
    let mut buffer = vec![0u16; 512];
    loop {
        let capacity = u32::try_from(buffer.len()).map_err(io::Error::other)?;
        // SAFETY: the handle is open and `buffer` holds `capacity` writable UTF-16 units.
        let written = unsafe {
            GetFinalPathNameByHandleW(
                file.as_raw_handle(),
                buffer.as_mut_ptr(),
                capacity,
                FILE_NAME_NORMALIZED | VOLUME_NAME_DOS,
            )
        };
        if written == 0 {
            return Err(io::Error::last_os_error());
        }
        let written = written as usize;
        if written < buffer.len() {
            return Ok(PathBuf::from(OsString::from_wide(&buffer[..written])));
        }
        // Too small: `written` is the size needed, terminating NUL included.
        buffer.resize(written, 0);
    }
}
