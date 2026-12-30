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
    FILE_TRAVERSE, FileIdInfo, FileStreamInfo, GetFileInformationByHandleEx, READ_CONTROL,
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

pub(super) fn create_file(parent: &File, name: &OsStr, _mode: u32) -> io::Result<File> {
    open_file(
        parent,
        name,
        FILE_GENERIC_WRITE | FILE_GENERIC_READ | DELETE,
        FILE_CREATE,
    )
}

pub(super) fn lock_for_removal(parent: &File, name: &OsStr, expected: &File) -> io::Result<File> {
    let file = nt::open_at(
        parent,
        &nt::entry_name(name)?,
        FILE_GENERIC_READ | DELETE,
        FILE_SHARE_READ,
        FILE_OPEN,
        FILE_NON_DIRECTORY_FILE,
    )?;
    let file = check_type(file.into(), false)?;
    require_owner(&file)?;
    if id(&file)? != id(expected)? {
        return Err(io::Error::other("file changed before delete admission"));
    }
    Ok(file)
}

#[repr(C)]
#[derive(Default)]
struct UnnamedStream {
    next_entry: u32,
    name_length: u32,
    size: i64,
    allocation_size: i64,
    name: [u16; 8],
}

pub(super) fn require_unnamed_stream(file: &File) -> io::Result<()> {
    const DATA: [u16; 7] = [58, 58, 36, 68, 65, 84, 65]; // ::$DATA
    let mut stream = UnnamedStream::default();
    // SAFETY: the live handle and buffer match FILE_STREAM_INFO, with space for the unnamed stream.
    let result = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileStreamInfo,
            (&raw mut stream).cast(),
            size_of::<UnnamedStream>() as u32,
        )
    };
    if result == 0 {
        let error = io::Error::last_os_error();
        return Err(io::Error::other(format!(
            "could not prove a single unnamed data stream: {error}"
        )));
    }
    if stream.next_entry != 0
        || stream.name_length as usize != size_of::<[u16; 7]>()
        || stream.name[..DATA.len()] != DATA
    {
        return Err(io::Error::other("expected only the unnamed data stream"));
    }
    Ok(())
}

pub(super) fn rename(
    parent: &File,
    staged: &File,
    _stage_name: &OsStr,
    name: &OsStr,
    replace: bool,
) -> io::Result<()> {
    if replace {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "replacing an existing Windows hook requires a verified conditional rename",
        ));
    }
    let root: OwnedHandle = parent.try_clone()?.into();
    nt::rename(staged, Some(&root), &nt::entry_name(name)?, false)
}

pub(super) fn remove(parent: &File, name: &OsStr, expected: &File) -> io::Result<()> {
    let file = open_file(parent, name, FILE_GENERIC_READ | DELETE, FILE_OPEN)?;
    if id(&file)? != id(expected)? {
        return Err(io::Error::other("file changed before deletion"));
    }
    nt::delete(&file)
}
