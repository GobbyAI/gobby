//! The native calls the Windows carrier makes. Every child is opened by one component relative
//! to a held directory handle with reparse processing disabled (`NtCreateFile`, as
//! `acp/filesystem.rs` does). Identity is the full `FILE_ID_INFO`; renames name their target
//! relative to a handle; deletion is by disposition on a checked handle; enumeration reads
//! literal names from an independent handle (`NtQueryDirectoryFile`, `FileNamesInformation`).

use std::ffi::{OsStr, OsString};
use std::io;
use std::os::windows::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::windows::io::{AsRawHandle, FromRawHandle as _, OwnedHandle};
use std::path::Path;

use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
use windows_sys::Wdk::Storage::FileSystem::{
    FILE_CREATE, FILE_DIRECTORY_FILE, FILE_NON_DIRECTORY_FILE, FILE_OPEN, FILE_OPEN_REPARSE_POINT,
    FILE_RENAME_INFORMATION, FILE_SYNCHRONOUS_IO_NONALERT, FileNamesInformation,
    FileRenameInformation, NtCreateFile, NtQueryDirectoryFile, NtSetInformationFile,
};
use windows_sys::Win32::Foundation::{
    INVALID_HANDLE_VALUE, NTSTATUS, OBJ_CASE_INSENSITIVE, RtlNtStatusToDosError,
    STATUS_NO_MORE_FILES, UNICODE_STRING,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, DELETE, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_BASIC_INFO, FILE_DISPOSITION_INFO,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_INFO, FILE_LIST_DIRECTORY,
    FILE_NAME_NORMALIZED, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, FILE_STANDARD_INFO, FILE_TRAVERSE, FileBasicInfo, FileDispositionInfo,
    FileIdInfo, FileStandardInfo, FlushFileBuffers, GetFileInformationByHandleEx,
    GetFinalPathNameByHandleW, GetFullPathNameW, OPEN_EXISTING, SYNCHRONIZE,
    SetFileInformationByHandle, VOLUME_NAME_NONE,
};
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

use super::super::windows_grammar::FileId;

/// Sharing that lets others read and write but never rename or delete while the handle is open.
pub(crate) const SHARE_NO_DELETE: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE;
/// Sharing that admits everything, for handles that pin nothing.
pub(crate) const SHARE_ALL: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
/// The access a held or descended directory handle needs.
pub(super) const DIRECTORY_ACCESS: u32 = FILE_LIST_DIRECTORY | FILE_TRAVERSE;

/// What an open handle names.
pub(crate) struct Info {
    pub(super) identity: FileId,
    attributes: u32,
    pub(super) len: u64,
    pub(crate) links: u32,
}

impl Info {
    pub(crate) fn is_reparse(&self) -> bool {
        self.attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }

    pub(crate) fn is_directory(&self) -> bool {
        self.attributes & FILE_ATTRIBUTE_DIRECTORY != 0
    }
}

/// The status as an `io::Error` through its Win32 code.
fn nt_result(status: NTSTATUS) -> io::Result<()> {
    if status >= 0 {
        return Ok(());
    }
    // SAFETY: a pure conversion of the status value.
    let code = unsafe { RtlNtStatusToDosError(status) };
    Err(io::Error::from_raw_os_error(code as i32))
}

/// One literal entry name in UTF-16: no separator, NUL, `:` (no stream alias), `.` or `..`.
pub(crate) fn entry_name(name: &OsStr) -> io::Result<Vec<u16>> {
    let wide: Vec<u16> = name.encode_wide().collect();
    let refused =
        |unit: &u16| [u16::from(b'\\'), u16::from(b'/'), u16::from(b':'), 0].contains(unit);
    if wide.is_empty()
        || name == "."
        || name == ".."
        || wide.iter().any(refused)
        || wide.len() > usize::from(u16::MAX / 2)
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(wide)
}

/// `path` made absolute as Win32 does: a drive-relative path against that drive's current
/// directory, a relative one against the process's.
pub(super) fn full_path(path: &Path) -> io::Result<Vec<u16>> {
    let mut input: Vec<u16> = path.as_os_str().encode_wide().collect();
    if input.contains(&0) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    input.push(0);
    let mut buffer = vec![0u16; 512];
    loop {
        let capacity = u32::try_from(buffer.len()).map_err(|_| io::ErrorKind::InvalidInput)?;
        // SAFETY: `input` is NUL-terminated and `buffer` holds `capacity` units; both outlive
        // the call, and no file part is requested.
        let length = unsafe {
            GetFullPathNameW(
                input.as_ptr(),
                capacity,
                buffer.as_mut_ptr(),
                std::ptr::null_mut(),
            )
        } as usize;
        if length == 0 {
            return Err(io::Error::last_os_error());
        }
        if length < buffer.len() {
            buffer.truncate(length);
            return Ok(buffer);
        }
        buffer.resize(length, 0);
    }
}

/// Opens the volume or share root `prefix` itself, never following a reparse point.
pub(super) fn open_prefix(prefix: &[u16]) -> io::Result<OwnedHandle> {
    let mut path = prefix.to_vec();
    path.push(0);
    // SAFETY: `path` is NUL-terminated and outlives the call; no security attributes or
    // template are passed.
    let handle = unsafe {
        CreateFileW(
            path.as_ptr(),
            DIRECTORY_ACCESS | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            SHARE_ALL,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a valid handle this function exclusively owns.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

/// Opens a local volume root with security-read access and without delete sharing.
pub(super) fn open_cache_prefix(prefix: &[u16]) -> io::Result<OwnedHandle> {
    use windows_sys::Win32::Storage::FileSystem::READ_CONTROL;

    let mut path = prefix.to_vec();
    path.push(0);
    // SAFETY: `path` is NUL-terminated and outlives this call. The handle is noninheritable.
    let handle = unsafe {
        CreateFileW(
            path.as_ptr(),
            DIRECTORY_ACCESS | FILE_READ_ATTRIBUTES | READ_CONTROL | SYNCHRONIZE,
            SHARE_NO_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: CreateFileW returned a valid handle uniquely owned here.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

/// Opens `name` (one component; empty reopens `directory` itself) relative to `directory`,
/// with reparse processing disabled.
pub(crate) fn open_at(
    directory: &impl AsRawHandle,
    name: &[u16],
    access: u32,
    share: u32,
    disposition: u32,
    options: u32,
) -> io::Result<OwnedHandle> {
    open_at_with_security(directory, name, access, share, disposition, options, None)
}

pub(crate) fn create_private_at(
    directory: &impl AsRawHandle,
    name: &[u16],
    access: u32,
) -> io::Result<OwnedHandle> {
    let security = crate::windows_security::OwnerOnlySecurity::new()?;
    open_at_with_security(
        directory,
        name,
        access,
        0,
        FILE_CREATE,
        FILE_NON_DIRECTORY_FILE,
        Some(&security),
    )
}

/// Creates the owner-only folder `name` in `directory`. A taken name is refused. The handle
/// shares deletion, as every held folder's does.
pub(crate) fn create_private_folder_at(
    directory: &impl AsRawHandle,
    name: &[u16],
    access: u32,
) -> io::Result<OwnedHandle> {
    let security = crate::windows_security::OwnerOnlySecurity::new()?;
    open_at_with_security(
        directory,
        name,
        access,
        SHARE_ALL,
        FILE_CREATE,
        FILE_DIRECTORY_FILE,
        Some(&security),
    )
}

pub(crate) fn open_at_with_security(
    directory: &impl AsRawHandle,
    name: &[u16],
    access: u32,
    share: u32,
    disposition: u32,
    options: u32,
    security: Option<&crate::windows_security::OwnerOnlySecurity>,
) -> io::Result<OwnedHandle> {
    let mut name = name.to_vec();
    let length = u16::try_from(name.len() * 2).map_err(|_| io::ErrorKind::InvalidInput)?;
    let object_name = UNICODE_STRING {
        Length: length,
        MaximumLength: length,
        Buffer: if name.is_empty() {
            std::ptr::null_mut()
        } else {
            name.as_mut_ptr()
        },
    };
    let attributes = OBJECT_ATTRIBUTES {
        Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: directory.as_raw_handle(),
        ObjectName: &object_name,
        Attributes: OBJ_CASE_INSENSITIVE,
        SecurityDescriptor: security.map_or(std::ptr::null(), |security| {
            security
                .attributes()
                .lpSecurityDescriptor
                .cast_const()
                .cast()
        }),
        SecurityQualityOfService: std::ptr::null(),
    };
    let mut handle = std::ptr::null_mut();
    let mut status_block = IO_STATUS_BLOCK::default();
    // SAFETY: the directory handle, name, optional descriptor and out-parameters outlive the call.
    let status = unsafe {
        NtCreateFile(
            &mut handle,
            access | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            &attributes,
            &mut status_block,
            std::ptr::null(),
            FILE_ATTRIBUTE_NORMAL,
            share,
            disposition,
            options | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
            std::ptr::null(),
            0,
        )
    };
    nt_result(status)?;
    // SAFETY: a valid handle this function exclusively owns.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

/// Compare the native long name of a pinned entry, independent of the spelling used to open it.
pub(super) fn require_exact_leaf(handle: &impl AsRawHandle, name: &[u16]) -> io::Result<()> {
    let mut path = vec![0u16; 32_768];
    // SAFETY: the writable buffer is sized in UTF-16 units and is live through the call.
    let len = unsafe {
        GetFinalPathNameByHandleW(
            handle.as_raw_handle(),
            path.as_mut_ptr(),
            path.len() as u32,
            FILE_NAME_NORMALIZED | VOLUME_NAME_NONE,
        )
    } as usize;
    if len == 0 {
        return Err(io::Error::last_os_error());
    }
    if len >= path.len()
        || path[..len].rsplit(|&unit| unit == u16::from(b'\\')).next() != Some(name)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "cache directory spelling differs",
        ));
    }
    Ok(())
}

/// Reads one fixed-size information class of `handle`.
fn information<T: Default>(handle: &impl AsRawHandle, class: i32) -> io::Result<T> {
    let mut value = T::default();
    // SAFETY: `value` is a plain structure of the class's size and outlives the call.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            handle.as_raw_handle(),
            class,
            (&raw mut value).cast(),
            size_of::<T>() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(value)
}

/// The identity, attributes, length and link count of `handle`. A file system that reports no
/// file ID is refused as unsupported.
pub(crate) fn info(handle: &impl AsRawHandle) -> io::Result<Info> {
    let id: FILE_ID_INFO = information(handle, FileIdInfo)?;
    let basic: FILE_BASIC_INFO = information(handle, FileBasicInfo)?;
    let standard: FILE_STANDARD_INFO = information(handle, FileStandardInfo)?;
    let identity = FileId::admit(id.VolumeSerialNumber, id.FileId.Identifier).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::Unsupported,
            "the file system reports no file identity",
        )
    })?;
    Ok(Info {
        identity,
        attributes: basic.FileAttributes,
        len: u64::try_from(standard.EndOfFile).unwrap_or(0),
        links: standard.NumberOfLinks,
    })
}

/// Renames the object `handle` names to `name`, relative to `root` when given and otherwise
/// within its own directory, replacing an existing target only when `replace`.
pub(crate) fn rename(
    handle: &impl AsRawHandle,
    root: Option<&OwnedHandle>,
    name: &[u16],
    replace: bool,
) -> io::Result<()> {
    let name_bytes = name.len() * 2;
    let length = u32::try_from(name_bytes).map_err(|_| io::ErrorKind::InvalidInput)?;
    let size = size_of::<FILE_RENAME_INFORMATION>() + name_bytes;
    let mut buffer = vec![0u64; size.div_ceil(8)];
    let information = buffer.as_mut_ptr().cast::<FILE_RENAME_INFORMATION>();
    let mut status_block = IO_STATUS_BLOCK::default();
    // SAFETY: the buffer is zeroed, aligned for the structure and large enough for it and the
    // name, and it, the handles and the name outlive the call.
    let status = unsafe {
        (*information).Anonymous.ReplaceIfExists = replace;
        (*information).RootDirectory =
            root.map_or(std::ptr::null_mut(), |root| root.as_raw_handle());
        (*information).FileNameLength = length;
        std::ptr::copy_nonoverlapping(
            name.as_ptr(),
            (&raw mut (*information).FileName).cast::<u16>(),
            name.len(),
        );
        NtSetInformationFile(
            handle.as_raw_handle(),
            &mut status_block,
            information.cast(),
            u32::try_from(size).map_err(|_| io::ErrorKind::InvalidInput)?,
            FileRenameInformation,
        )
    };
    nt_result(status)
}

/// Deletes the object `handle` names when the handle closes. The handle needs `DELETE` access.
pub(crate) fn delete(handle: &impl AsRawHandle) -> io::Result<()> {
    let disposition = FILE_DISPOSITION_INFO { DeleteFile: true };
    // SAFETY: the structure and handle outlive the call.
    let ok = unsafe {
        SetFileInformationByHandle(
            handle.as_raw_handle(),
            FileDispositionInfo,
            (&raw const disposition).cast(),
            size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Deletes the directory `directory` names and everything below it, when the handle closes. The
/// handle needs `DELETE` access. Every entry is opened below its held parent and deleted on that
/// handle, so a renamed or replaced name never redirects it. A reparse point is deleted itself.
/// The open levels are on the heap, so a deep tree cannot exhaust the stack.
pub(crate) fn delete_tree(directory: &impl AsRawHandle) -> io::Result<()> {
    let (mut held, mut names) = open_entries(directory)?;
    // The levels above the current one, each with the current one's `DELETE` handle below it.
    let mut above = Vec::new();
    loop {
        if let Some(name) = names.pop() {
            let child = open_at(&held, &entry_name(&name)?, DELETE, SHARE_ALL, FILE_OPEN, 0)?;
            let info = info(&child)?;
            if info.is_directory() && !info.is_reparse() {
                let (child_held, child_names) = open_entries(&child)?;
                let parent_held = std::mem::replace(&mut held, child_held);
                let parent_names = std::mem::replace(&mut names, child_names);
                above.push((parent_held, parent_names, child));
            } else {
                delete(&child)?;
            }
        } else if let Some((parent_held, parent_names, child)) = above.pop() {
            // Assigning `held` closes the emptied directory's own handle before its deletion.
            held = parent_held;
            names = parent_names;
            delete(&child)?;
        } else {
            drop(held);
            return delete(directory);
        }
    }
}

/// Reopens `directory` from its handle, with the names of its entries.
fn open_entries(directory: &impl AsRawHandle) -> io::Result<(OwnedHandle, Vec<OsString>)> {
    let held = open_at(
        directory,
        &[],
        DIRECTORY_ACCESS,
        SHARE_ALL,
        FILE_OPEN,
        FILE_DIRECTORY_FILE,
    )?;
    let mut names = Vec::new();
    let mut listing = Listing::open(&held)?;
    while let Some(name) = listing.next_name()? {
        names.push(name);
    }
    Ok((held, names))
}

/// Flushes `handle`'s buffers to the device.
pub(crate) fn flush(handle: &impl AsRawHandle) -> io::Result<()> {
    // SAFETY: the handle outlives the call.
    if unsafe { FlushFileBuffers(handle.as_raw_handle()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// An independent enumeration of one directory's literal names, `.` and `..` skipped.
pub(super) struct Listing {
    handle: OwnedHandle,
    buffer: Vec<u64>,
    filled: usize,
    offset: usize,
    done: bool,
}

impl Listing {
    /// Opens an enumeration handle of its own on `directory`, so its cursor is independent.
    pub(super) fn open(directory: &impl AsRawHandle) -> io::Result<Self> {
        let handle = open_at(
            directory,
            &[],
            FILE_LIST_DIRECTORY,
            SHARE_ALL,
            FILE_OPEN,
            FILE_DIRECTORY_FILE,
        )?;
        Ok(Self {
            handle,
            buffer: vec![0; 8 * 1024],
            filled: 0,
            offset: 0,
            done: false,
        })
    }

    /// The next name, or `None` once the directory is exhausted. A malformed entry is an error.
    pub(super) fn next_name(&mut self) -> io::Result<Option<OsString>> {
        let malformed =
            || io::Error::new(io::ErrorKind::InvalidData, "a malformed directory entry");
        loop {
            if self.offset < self.filled {
                // SAFETY: the system wrote `filled` bytes into the buffer, which it still owns.
                let bytes = unsafe {
                    std::slice::from_raw_parts(self.buffer.as_ptr().cast::<u8>(), self.filled)
                };
                let field = |at: usize| -> io::Result<u32> {
                    let raw = bytes.get(at..at + 4).ok_or_else(malformed)?;
                    Ok(u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]))
                };
                let entry = self.offset;
                let next = field(entry)? as usize;
                let length = field(entry + 8)? as usize;
                let start = entry + 12;
                let raw = bytes.get(start..start + length).ok_or_else(malformed)?;
                if length % 2 != 0 || (next != 0 && next < 12 + length) {
                    return Err(malformed());
                }
                self.offset = if next == 0 { self.filled } else { entry + next };
                let units: Vec<u16> = raw
                    .chunks_exact(2)
                    .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
                    .collect();
                let name = OsString::from_wide(&units);
                if name == "." || name == ".." {
                    continue;
                }
                return Ok(Some(name));
            }
            if self.done {
                return Ok(None);
            }
            let mut status_block = IO_STATUS_BLOCK::default();
            let capacity = u32::try_from(self.buffer.len() * 8).map_err(|_| malformed())?;
            // SAFETY: the buffer is 8-byte aligned and holds `capacity` bytes; it, the handle and
            // the status block outlive the synchronous call.
            let status = unsafe {
                NtQueryDirectoryFile(
                    self.handle.as_raw_handle(),
                    std::ptr::null_mut(),
                    None,
                    std::ptr::null(),
                    &mut status_block,
                    self.buffer.as_mut_ptr().cast(),
                    capacity,
                    FileNamesInformation,
                    false,
                    std::ptr::null(),
                    false,
                )
            };
            if status == STATUS_NO_MORE_FILES {
                self.done = true;
                return Ok(None);
            }
            nt_result(status)?;
            self.filled = status_block.Information.min(self.buffer.len() * 8);
            self.offset = 0;
            if self.filled == 0 {
                self.done = true;
            }
        }
    }
}
