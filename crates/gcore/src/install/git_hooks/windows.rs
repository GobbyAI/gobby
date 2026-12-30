use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::io;
use std::mem::size_of;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, OwnedHandle};
use std::path::Path;

use windows_sys::Wdk::Storage::FileSystem::{
    FILE_CREATE, FILE_DIRECTORY_FILE, FILE_NON_DIRECTORY_FILE, FILE_OPEN,
};
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_READ,
    FILE_GENERIC_WRITE, FILE_ID_INFO, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_READ,
    FILE_TRAVERSE, FileIdInfo, GetFileInformationByHandleEx, READ_CONTROL,
};

use crate::files_home::windows::nt;

const READ_DIRECTORY: u32 =
    FILE_LIST_DIRECTORY | FILE_TRAVERSE | FILE_READ_ATTRIBUTES | READ_CONTROL;

pub(super) type FileId = (u64, [u8; 16]);

pub(super) fn id(file: &File) -> io::Result<FileId> {
    let mut info = FILE_ID_INFO::default();
    // SAFETY: the file remains open and the correctly sized structure is writable.
    let success = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileIdInfo,
            (&raw mut info).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    };
    if success == 0 {
        return Err(io::Error::last_os_error());
    }
    if info.FileId.Identifier == [0; 16] {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "the file system reports no file identity",
        ));
    }
    Ok((info.VolumeSerialNumber, info.FileId.Identifier))
}

pub(super) fn require_owner(file: &File) -> io::Result<()> {
    crate::windows_security::require_user_owner(file)
}

fn check_type(file: File, directory: bool) -> io::Result<File> {
    let info = nt::info(&file)?;
    if info.is_reparse() || info.is_directory() != directory {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unexpected file type",
        ));
    }
    Ok(file)
}

pub(super) fn directory(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .access_mode(READ_DIRECTORY)
        .share_mode(nt::SHARE_ALL)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    check_type(file, true)
}

pub(super) fn child_directory(parent: &File, name: &OsStr) -> io::Result<File> {
    let file = nt::open_at(
        parent,
        &nt::entry_name(name)?,
        READ_DIRECTORY,
        nt::SHARE_ALL,
        FILE_OPEN,
        FILE_DIRECTORY_FILE,
    )?;
    check_type(file.into(), true)
}

pub(super) fn make_child_directory(parent: &File, name: &OsStr) -> io::Result<()> {
    nt::open_at(
        parent,
        &nt::entry_name(name)?,
        READ_DIRECTORY,
        nt::SHARE_ALL,
        FILE_CREATE,
        FILE_DIRECTORY_FILE,
    )?;
    Ok(())
}

fn open_file(parent: &File, name: &OsStr, access: u32, disposition: u32) -> io::Result<File> {
    let file = nt::open_at(
        parent,
        &nt::entry_name(name)?,
        access,
        nt::SHARE_ALL,
        disposition,
        FILE_NON_DIRECTORY_FILE,
    )?;
    check_type(file.into(), false)
}

pub(super) fn read_file(parent: &File, name: &OsStr) -> io::Result<File> {
    open_file(parent, name, FILE_GENERIC_READ, FILE_OPEN)
}

pub(super) fn create_file(parent: &File, name: &OsStr, mode: u32) -> io::Result<File> {
    let private = if mode == 0o600 {
        Some(crate::windows_security::OwnerOnlySecurity::for_process_user()?)
    } else {
        None
    };
    let file = nt::open_at_with_security(
        parent,
        &nt::entry_name(name)?,
        FILE_GENERIC_WRITE | FILE_GENERIC_READ | DELETE,
        nt::SHARE_ALL,
        FILE_CREATE,
        FILE_NON_DIRECTORY_FILE,
        private.as_ref(),
    )?;
    check_type(file.into(), false)
}

pub(super) fn lock_for_update(parent: &File, name: &OsStr, expected: &File) -> io::Result<File> {
    let file = nt::open_at(
        parent,
        &nt::entry_name(name)?,
        FILE_GENERIC_READ | FILE_GENERIC_WRITE,
        FILE_SHARE_READ,
        FILE_OPEN,
        FILE_NON_DIRECTORY_FILE,
    )?;
    let file = check_type(file.into(), false)?;
    require_owner(&file)?;
    if id(&file)? != id(expected)? || nt::info(&file)?.links != 1 {
        return Err(io::Error::other("file changed or has multiple hard links"));
    }
    Ok(file)
}

pub(super) fn rename(
    parent: &File,
    staged: &File,
    _stage_name: &OsStr,
    name: &OsStr,
    replace: bool,
) -> io::Result<()> {
    let root: OwnedHandle = parent.try_clone()?.into();
    nt::rename(staged, Some(&root), &nt::entry_name(name)?, replace)
}

pub(super) fn remove(parent: &File, name: &OsStr, expected: &File) -> io::Result<()> {
    let file = open_file(parent, name, FILE_GENERIC_READ | DELETE, FILE_OPEN)?;
    if id(&file)? != id(expected)? {
        return Err(io::Error::other("file changed before deletion"));
    }
    nt::delete(&file)
}
