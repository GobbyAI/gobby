use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::io;
use std::mem::size_of;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, OwnedHandle};
use std::path::Path;

use windows_sys::Wdk::Storage::FileSystem::{
    FILE_CREATE, FILE_DIRECTORY_FILE, FILE_NON_DIRECTORY_FILE, FILE_OPEN, FILE_RENAME_INFORMATION,
    FILE_RENAME_POSIX_SEMANTICS, FILE_RENAME_REPLACE_IF_EXISTS, FileRenameInformationEx,
    NtSetInformationFile,
};
use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, RtlNtStatusToDosError};
use windows_sys::Win32::Security::{
    ATTRIBUTE_SECURITY_INFORMATION, DACL_SECURITY_INFORMATION, GROUP_SECURITY_INFORMATION,
    GetKernelObjectSecurity, LABEL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION,
    SCOPE_SECURITY_INFORMATION,
};
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_ATTRIBUTE_ENCRYPTED, FILE_BASIC_INFO, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_ID_INFO,
    FILE_INFO_BY_HANDLE_CLASS, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE,
    FILE_SHARE_READ, FILE_TRAVERSE, FileBasicInfo, FileIdInfo, FileStreamInfo,
    GetFileInformationByHandleEx, READ_CONTROL,
};
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

use crate::files_home::windows::nt;

const READ_DIRECTORY: u32 =
    FILE_LIST_DIRECTORY | FILE_TRAVERSE | FILE_READ_ATTRIBUTES | READ_CONTROL;

pub(super) type FileId = (u64, [u8; 16]);

pub(super) fn id(file: &File) -> io::Result<FileId> {
    // SAFETY: FileIdInfo returns a FILE_ID_INFO.
    let info: FILE_ID_INFO = unsafe { information(file, FileIdInfo) }?;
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
        FILE_SHARE_READ | FILE_SHARE_DELETE,
        FILE_OPEN,
        FILE_NON_DIRECTORY_FILE,
    )?;
    let file = check_type(file.into(), false)?;
    require_owner(&file)?;
    if id(&file)? != id(expected)? {
        return Err(io::Error::other("file changed before write exclusion"));
    }
    Ok(file)
}

pub(super) fn stage_for_update(parent: &File, name: &OsStr) -> io::Result<File> {
    let stage = nt::open_at(
        parent,
        &nt::entry_name(name)?,
        FILE_GENERIC_WRITE | FILE_GENERIC_READ | DELETE,
        0,
        FILE_CREATE,
        FILE_NON_DIRECTORY_FILE,
    )?;
    check_type(stage.into(), false)
}

unsafe fn information<T: Default>(file: &File, class: FILE_INFO_BY_HANDLE_CLASS) -> io::Result<T> {
    let mut result = T::default();
    // SAFETY: the caller selects the structure for this class. The handle and buffer stay live.
    let success = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            class,
            (&raw mut result).cast(),
            size_of::<T>() as u32,
        )
    };
    if success == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(result)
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

fn require_unnamed_stream(file: &File) -> io::Result<()> {
    const DATA: [u16; 7] = [58, 58, 36, 68, 65, 84, 65]; // ::$DATA
    // SAFETY: the structure matches FILE_STREAM_INFO with room for the unnamed stream's name.
    let stream: UnnamedStream = unsafe { information(file, FileStreamInfo) }.map_err(|error| {
        io::Error::other(format!(
            "could not prove a single unnamed data stream: {error}"
        ))
    })?;
    if stream.next_entry != 0
        || stream.name_length as usize != size_of::<[u16; 7]>()
        || stream.name[..DATA.len()] != DATA
    {
        return Err(io::Error::other("expected only the unnamed data stream"));
    }
    // SAFETY: FileBasicInfo returns a FILE_BASIC_INFO.
    let basic: FILE_BASIC_INFO = unsafe { information(file, FileBasicInfo) }?;
    if basic.FileAttributes & FILE_ATTRIBUTE_ENCRYPTED != 0 {
        return Err(io::Error::other(
            "could not preserve an encrypted hook by replacement",
        ));
    }
    Ok(())
}

fn access_policy(file: &File) -> io::Result<Vec<u64>> {
    // These two SECURITY_INFORMATION bits are exposed by the SDK under SystemServices.
    const PROCESS_TRUST_LABEL: u32 = 0x80;
    const ACCESS_FILTER: u32 = 0x100;
    const POLICY: u32 = OWNER_SECURITY_INFORMATION
        | GROUP_SECURITY_INFORMATION
        | DACL_SECURITY_INFORMATION
        | LABEL_SECURITY_INFORMATION
        | ATTRIBUTE_SECURITY_INFORMATION
        | SCOPE_SECURITY_INFORMATION
        | PROCESS_TRUST_LABEL
        | ACCESS_FILTER;
    let mut needed = 0;
    // SAFETY: a null buffer and zero size request the byte count for the live file handle.
    let probe = unsafe {
        GetKernelObjectSecurity(
            file.as_raw_handle(),
            POLICY,
            std::ptr::null_mut(),
            0,
            &mut needed,
        )
    };
    if probe != 0 {
        return Err(io::Error::other("no access policy was returned"));
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32) || needed == 0 {
        return Err(error);
    }
    let mut descriptor = vec![0_u64; (needed as usize).div_ceil(size_of::<u64>())];
    // SAFETY: the storage is aligned and at least the required size.
    let success = unsafe {
        GetKernelObjectSecurity(
            file.as_raw_handle(),
            POLICY,
            descriptor.as_mut_ptr().cast(),
            needed,
            &mut needed,
        )
    };
    if success == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(descriptor)
}

pub(super) fn verify_replacement(source: &File, staged: &File) -> io::Result<()> {
    require_unnamed_stream(source)?;
    require_unnamed_stream(staged)?;
    // The entire returned self-relative descriptor includes protection and inheritance flags.
    if access_policy(source)? != access_policy(staged)? {
        return Err(io::Error::other(
            "the staged hook does not have the original access policy",
        ));
    }
    Ok(())
}

pub(super) fn publish_replacement(parent: &File, staged: &File, name: &OsStr) -> io::Result<()> {
    let name = nt::entry_name(name)?;
    let length =
        u32::try_from(name.len() * size_of::<u16>()).map_err(|_| io::ErrorKind::InvalidInput)?;
    let size = size_of::<FILE_RENAME_INFORMATION>() + length as usize;
    let size_field = u32::try_from(size).map_err(|_| io::ErrorKind::InvalidInput)?;
    let mut buffer = vec![0_u64; size.div_ceil(size_of::<u64>())];
    let rename = buffer.as_mut_ptr().cast::<FILE_RENAME_INFORMATION>();
    let mut status = IO_STATUS_BLOCK::default();
    // SAFETY: the aligned buffer fits the header and name, and both live handles outlast the call.
    let result = unsafe {
        (*rename).Anonymous.Flags = FILE_RENAME_REPLACE_IF_EXISTS | FILE_RENAME_POSIX_SEMANTICS;
        (*rename).RootDirectory = parent.as_raw_handle();
        (*rename).FileNameLength = length;
        std::ptr::copy_nonoverlapping(
            name.as_ptr(),
            (&raw mut (*rename).FileName).cast::<u16>(),
            name.len(),
        );
        NtSetInformationFile(
            staged.as_raw_handle(),
            &mut status,
            rename.cast(),
            size_field,
            FileRenameInformationEx,
        )
    };
    if result < 0 {
        // SAFETY: this maps the NTSTATUS value returned by the kernel.
        return Err(io::Error::from_raw_os_error(
            unsafe { RtlNtStatusToDosError(result) } as i32,
        ));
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
