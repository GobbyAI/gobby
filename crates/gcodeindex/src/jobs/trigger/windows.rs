use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;

use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_BASIC_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_ID_INFO, FILE_READ_ATTRIBUTES,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FileBasicInfo, FileIdInfo,
    GetFileInformationByHandleEx,
};

/// A scheduling hint for a refused checkout, sampled again on a later notice.
#[derive(Debug)]
pub(super) enum FileVersion {
    Present(FileStamp),
    Missing,
    Unavailable,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct FileStamp {
    volume: u64,
    id: [u8; 16],
    len: u64,
    last_write: i64,
    change: i64,
}

impl FileStamp {
    fn new(id: FILE_ID_INFO, basic: FILE_BASIC_INFO, len: u64) -> Self {
        Self {
            volume: id.VolumeSerialNumber,
            id: id.FileId.Identifier,
            len,
            last_write: basic.LastWriteTime,
            // Windows st_ctime in Python 3.13 is creation time. ChangeTime also
            // detects a rewrite that preserves the file length and modification time.
            change: basic.ChangeTime,
        }
    }
}

pub(super) fn same_file_version(before: &FileVersion, after: &FileVersion) -> bool {
    match (before, after) {
        (FileVersion::Present(before), FileVersion::Present(after)) => before == after,
        (FileVersion::Missing, FileVersion::Missing) => true,
        _ => false,
    }
}

pub(super) fn file_version(root: &Path, file: &Path) -> FileVersion {
    // Match metadata's link-following behavior and permit directory observations.
    let file = match OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(root.join(file))
    {
        Ok(file) => file,
        Err(error) => {
            return match error.raw_os_error().map(|code| code as u32) {
                Some(ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND) => FileVersion::Missing,
                _ => FileVersion::Unavailable,
            };
        }
    };
    match read_stamp(&file) {
        Ok(stamp) => FileVersion::Present(stamp),
        Err(_) => FileVersion::Unavailable,
    }
}

#[expect(
    unsafe_code,
    reason = "Win32 exposes the full file ID and change time through FFI"
)]
fn read_stamp(file: &File) -> io::Result<FileStamp> {
    let mut id = FILE_ID_INFO::default();
    let mut basic = FILE_BASIC_INFO::default();
    // SAFETY: `file` owns the live handle for this call and its caller drops it
    // on every return. `id` is an initialized, aligned FILE_ID_INFO buffer of
    // the required byte size. Its result is read only after success.
    let id_ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileIdInfo,
            (&raw mut id).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    };
    if id_ok == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `file` still owns the live handle and its caller drops it on every
    // return. `basic` is an initialized, aligned FILE_BASIC_INFO buffer of the
    // required byte size. Its result is read only after success.
    let basic_ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileBasicInfo,
            (&raw mut basic).cast(),
            size_of::<FILE_BASIC_INFO>() as u32,
        )
    };
    if basic_ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(FileStamp::new(id, basic, file.metadata()?.len()))
}

#[cfg(test)]
#[path = "windows/tests.rs"]
mod tests;
