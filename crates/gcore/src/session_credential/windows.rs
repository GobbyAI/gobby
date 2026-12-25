//! Owner-only credential records on Windows.
//!
//! A parent DACL does not govern access to children, and access is granted at open, so each
//! record is protected when it is created and verified every time it is opened. A record is used
//! only when a read handle that shares nothing but reading finds it a plain file with one link,
//! owned by this user, with exactly the protected owner-only DACL. Existing records are never
//! deleted or re-ACL'd: one that fails the check stays unavailable until the normal per-key store
//! replaces it. The store directory is admitted once per store, through one held handle used for
//! admission, repair, temp creation, cleanup and publication, and repaired on that handle alone.

use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::os::windows::io::OwnedHandle;
use std::path::Path;

use windows_sys::Wdk::Storage::FileSystem::{
    FILE_CREATE, FILE_DIRECTORY_FILE, FILE_NON_DIRECTORY_FILE, FILE_OPEN,
};
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_ADD_FILE, FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_LIST_DIRECTORY,
    FILE_SHARE_READ, FILE_TRAVERSE, READ_CONTROL,
};
use windows_sys::Win32::System::SystemServices::MAXIMUM_ALLOWED;

use super::{STORE_DIR, SessionCredential, record_name};
use crate::files_home::windows::nt::{self, SHARE_ALL};
use crate::windows_security::{
    OwnerOnlySecurity, ParentAccess, open_parent, repair_owner_only, require_granted,
    require_user_owner, verify_owner_only,
};

/// What the store handle must be granted for any use.
const STORE_USE: u32 = FILE_LIST_DIRECTORY | FILE_TRAVERSE | FILE_ADD_FILE | READ_CONTROL;

pub(super) fn store(
    home: &Path,
    keys: &[String],
    credential: &SessionCredential,
) -> anyhow::Result<()> {
    std::fs::create_dir_all(home)?;
    // Names this user as owner: a token's default owner can be a group, which the owner check
    // refuses.
    let security = OwnerOnlySecurity::for_process_user()?;
    let parent = open_parent(home, ParentAccess::Create)?;
    let store = admit_store(&parent, &security)?;
    let bytes = serde_json::to_vec(credential)?;
    for key in keys {
        write_record(&store, &record_name(key), &bytes, &security)?;
    }
    Ok(())
}

pub(super) fn load(home: &Path, key: &str) -> Option<SessionCredential> {
    let bytes = read_record(home, key).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Creates the store protected from the start, or admits the existing one and repairs its DACL.
fn admit_store(parent: &File, security: &OwnerOnlySecurity) -> io::Result<OwnedHandle> {
    let name = nt::entry_name(OsStr::new(STORE_DIR))?;
    let created = nt::open_at_with_security(
        parent,
        &name,
        STORE_USE | DELETE,
        SHARE_ALL,
        FILE_CREATE,
        FILE_DIRECTORY_FILE,
        Some(security),
    );
    match created {
        Ok(store) => match verify_owner_only(&store) {
            Ok(()) => Ok(store),
            Err(cause) => Err(with_cleanup(cause, nt::delete(&store))),
        },
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let store = open_store(parent)?;
            if verify_owner_only(&store).is_err() {
                repair_owner_only(&store)?;
            }
            Ok(store)
        }
        Err(error) => Err(error),
    }
}

/// Opens the existing store with `MAXIMUM_ALLOWED`, never following a reparse point, and admits
/// it: a plain directory owned by this user, granted everything a store needs.
pub(super) fn open_store(parent: &File) -> io::Result<OwnedHandle> {
    let name = nt::entry_name(OsStr::new(STORE_DIR))?;
    let store = nt::open_at(
        parent,
        &name,
        MAXIMUM_ALLOWED,
        SHARE_ALL,
        FILE_OPEN,
        FILE_DIRECTORY_FILE,
    )?;
    require_plain(&store, true)?;
    require_user_owner(&store)?;
    require_granted(&store, STORE_USE)?;
    Ok(store)
}

/// Writes one record through an owner-only temp file in the held store, renamed into place.
fn write_record(
    store: &OwnedHandle,
    record: &str,
    bytes: &[u8],
    security: &OwnerOnlySecurity,
) -> io::Result<()> {
    let target = nt::entry_name(OsStr::new(record))?;
    let temp = format!(".{}.tmp", uuid::Uuid::new_v4());
    let temp = nt::entry_name(OsStr::new(&temp))?;
    let mut file = File::from(nt::open_at_with_security(
        store,
        &temp,
        FILE_GENERIC_WRITE | DELETE | READ_CONTROL,
        0,
        FILE_CREATE,
        FILE_NON_DIRECTORY_FILE,
        Some(security),
    )?);
    let published = (|| {
        verify_owner_only(&file)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        nt::rename(&file, Some(store), &target, true)
    })();
    published.map_err(|cause| with_cleanup(cause, nt::delete(&file)))
}

/// Reads one record. The parent is opened read-only, and nothing is repaired.
fn read_record(home: &Path, key: &str) -> io::Result<Vec<u8>> {
    let parent = open_parent(home, ParentAccess::Read)?;
    let store = nt::open_at(
        &parent,
        &nt::entry_name(OsStr::new(STORE_DIR))?,
        FILE_LIST_DIRECTORY | FILE_TRAVERSE | READ_CONTROL,
        SHARE_ALL,
        FILE_OPEN,
        FILE_DIRECTORY_FILE,
    )?;
    require_plain(&store, true)?;
    require_user_owner(&store)?;
    let record = nt::open_at(
        &store,
        &nt::entry_name(OsStr::new(&record_name(key)))?,
        FILE_GENERIC_READ,
        FILE_SHARE_READ,
        FILE_OPEN,
        FILE_NON_DIRECTORY_FILE,
    )?;
    require_plain(&record, false)?;
    if nt::info(&record)?.links != 1 {
        return Err(denied("the credential record has more than one link"));
    }
    verify_owner_only(&record)?;
    let mut bytes = Vec::new();
    File::from(record).read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// Refuses a reparse point, and an object that is not a directory when `directory` (or is one
/// when not).
fn require_plain(handle: &OwnedHandle, directory: bool) -> io::Result<()> {
    let info = nt::info(handle)?;
    if info.is_reparse() || info.is_directory() != directory {
        return Err(denied("the credential store entry is not a plain object"));
    }
    Ok(())
}

/// The cause, joined with the failure to remove this attempt's own object when there was one.
fn with_cleanup(cause: io::Error, cleanup: io::Result<()>) -> io::Error {
    match cleanup {
        Ok(()) => cause,
        Err(cleanup) => io::Error::new(cause.kind(), format!("{cause}; cleanup failed: {cleanup}")),
    }
}

fn denied(check: &str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, check.to_owned())
}
