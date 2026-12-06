//! ACP client filesystem requests (`acp_filesystem.py`), confined to caller roots.
//!
//! A root's directory identity is pinned when it is admitted. Every request opens that
//! directory again, checks the identity and walks from the handle without following links,
//! so a path swapped after the containment check cannot redirect the read or the write.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(unix)]
use std::os::fd::{AsRawFd, RawFd};
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;

use serde_json::Value;

use super::content::py_splitlines_keepends;
#[cfg(unix)]
use crate::files_home::sys;

/// A JSON-RPC error returned to the provider: (code, message).
pub(crate) type FsError = (i64, String);

const INVALID_PARAMS: i64 = -32602;
const SERVER_ERROR: i64 = -32000;

fn invalid(message: impl Into<String>) -> FsError {
    (INVALID_PARAMS, message.into())
}

fn server(message: impl Into<String>) -> FsError {
    (SERVER_ERROR, message.into())
}

/// Python `str(OSError)`: `[Errno N] description: 'path'`.
pub(crate) fn py_os_error(error: &io::Error, path: &Path) -> String {
    let text = error.to_string();
    match error.raw_os_error() {
        Some(code) => {
            let description = text
                .strip_suffix(&format!(" (os error {code})"))
                .unwrap_or(&text);
            format!("[Errno {code}] {description}: '{}'", path.display())
        }
        None => text,
    }
}

/// Python `Path.resolve(strict=False)`: resolve the longest existing prefix and
/// append the rest lexically.
pub(crate) fn resolve_lenient(path: &Path) -> PathBuf {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    if let Ok(resolved) = absolute.canonicalize() {
        return resolved;
    }
    let mut pending = Vec::new();
    let mut prefix = absolute.as_path();
    loop {
        match (prefix.parent(), prefix.file_name()) {
            (Some(parent), Some(name)) => {
                pending.push(name.to_os_string());
                prefix = parent;
                if let Ok(resolved) = prefix.canonicalize() {
                    let mut resolved = resolved;
                    for name in pending.iter().rev() {
                        resolved.push(name);
                    }
                    return lexical_normalize(&resolved);
                }
            }
            _ => return lexical_normalize(&absolute),
        }
    }
}

/// Drop `.` components and apply `..` without touching the filesystem.
pub(crate) fn lexical_normalize(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other),
        }
    }
    normalized
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && let Some(hex) = text.get(index + 1..index + 3)
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            decoded.push(byte);
            index += 3;
            continue;
        }
        decoded.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

/// `_root_path_from_value`: local `file:` URIs and plain paths; other schemes are ignored.
fn root_path_from_value(value: &str) -> Option<PathBuf> {
    let path_text = match url_scheme(value) {
        Some((scheme, rest)) if !Path::new(value).is_absolute() => {
            if !scheme.eq_ignore_ascii_case("file") {
                return None;
            }
            let rest = rest.split(['#', '?']).next().unwrap_or("");
            let (netloc, path) = match rest.strip_prefix("//") {
                Some(authority) => match authority.find('/') {
                    Some(slash) => (&authority[..slash], &authority[slash..]),
                    None => (authority, ""),
                },
                None => ("", rest),
            };
            if !matches!(netloc, "" | "localhost") {
                return None;
            }
            percent_decode(path)
        }
        _ => value.to_owned(),
    };
    if path_text.trim().is_empty() {
        return None;
    }
    Some(resolve_lenient(Path::new(&path_text)))
}

fn url_scheme(value: &str) -> Option<(&str, &str)> {
    let (scheme, rest) = value.split_once(':')?;
    let mut chars = scheme.chars();
    let valid = chars.next().is_some_and(|ch| ch.is_ascii_alphabetic())
        && chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '.'));
    valid.then_some((scheme, rest))
}

/// What a directory is, whatever its path: (device, inode).
#[cfg(unix)]
type Identity = (u64, u64);
/// What a directory is, whatever its path: (volume serial number, 128-bit file ID).
#[cfg(windows)]
type Identity = (u64, [u8; 16]);

/// What a replaced target passes on to its replacement.
#[cfg(unix)]
type Existing = fs::Permissions;

/// An open directory that no link was followed to reach.
#[derive(Clone, Debug)]
struct Directory {
    handle: Arc<File>,
}

impl Directory {
    /// Open an already-resolved absolute path from its filesystem root. A component that
    /// is a link, or has become one since the path was resolved, is refused.
    fn open(path: &Path) -> io::Result<Self> {
        let mut anchor = PathBuf::new();
        let mut names = Vec::new();
        for component in path.components() {
            match component {
                Component::Prefix(_) | Component::RootDir => anchor.push(component),
                Component::Normal(name) => names.push(name),
                Component::CurDir | Component::ParentDir => {
                    return Err(io::ErrorKind::InvalidInput.into());
                }
            }
        }
        Self::anchor(&anchor)?.descend(names)
    }

    fn descend<'a>(self, names: impl IntoIterator<Item = &'a OsStr>) -> io::Result<Self> {
        names
            .into_iter()
            .try_fold(self, |directory, name| directory.child(name))
    }

    fn is_same(&self, other: &Self) -> io::Result<bool> {
        Ok(self.identity()? == other.identity()?)
    }
}

/// Directories are only searched, so they need no read permission where the platform
/// can say so.
#[cfg(target_vendor = "apple")]
const SEARCH_FLAGS: libc::c_int = libc::O_SEARCH | libc::O_NOFOLLOW | libc::O_CLOEXEC;
#[cfg(any(target_os = "linux", target_os = "android"))]
const SEARCH_FLAGS: libc::c_int =
    libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
#[cfg(all(
    unix,
    not(any(target_vendor = "apple", target_os = "linux", target_os = "android"))
))]
const SEARCH_FLAGS: libc::c_int = sys::DIRECTORY_FLAGS;

#[cfg(unix)]
impl Directory {
    fn anchor(path: &Path) -> io::Result<Self> {
        Self::open_at(libc::AT_FDCWD, path.as_os_str())
    }

    fn child(&self, name: &OsStr) -> io::Result<Self> {
        Self::open_at(self.handle.as_raw_fd(), name)
    }

    fn open_at(directory: RawFd, name: &OsStr) -> io::Result<Self> {
        let opened = sys::open_at(directory, &sys::c_name(name.as_bytes())?, SEARCH_FLAGS, 0)?;
        Ok(Self {
            handle: Arc::new(File::from(opened)),
        })
    }

    fn identity(&self) -> io::Result<Identity> {
        use std::os::unix::fs::MetadataExt;

        let metadata = self.handle.metadata()?;
        Ok((metadata.dev(), metadata.ino()))
    }

    /// Open a file for reading. A link here is dangling, because the target was resolved.
    fn open_file(&self, name: &OsStr) -> io::Result<File> {
        let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        sys::open_at(
            self.handle.as_raw_fd(),
            &sys::c_name(name.as_bytes())?,
            flags,
            0,
        )
        .map(File::from)
        .map_err(|error| match error.raw_os_error() {
            Some(libc::ELOOP) => io::ErrorKind::NotFound.into(),
            _ => error,
        })
    }

    /// The target's permissions, or `None` for an absent target or a dangling link.
    // `mode_t` is `u16` on macOS and `u32` on Linux, so the cast is a no-op on one.
    #[allow(clippy::unnecessary_cast)]
    fn existing(&self, name: &OsStr) -> io::Result<Option<Existing>> {
        use std::os::unix::fs::PermissionsExt;

        match sys::stat_at(self.handle.as_raw_fd(), &sys::c_name(name.as_bytes())?) {
            Ok(status) if sys::kind(&status) == libc::S_IFLNK => Ok(None),
            Ok(status) => Ok(Some(fs::Permissions::from_mode(status.st_mode as u32))),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// A new staging file readable only by its owner (mode 0600).
    fn create_private(&self, name: &OsStr) -> io::Result<File> {
        let name = sys::c_name(name.as_bytes())?;
        sys::open_at(self.handle.as_raw_fd(), &name, sys::TEMP_FLAGS, 0o600).map(File::from)
    }

    /// Rename the staged file over the target.
    fn install(
        &self,
        file: File,
        staged: &OsStr,
        target: &OsStr,
        _replaces: bool,
    ) -> io::Result<()> {
        drop(file);
        let directory = self.handle.as_raw_fd();
        sys::rename_at(
            directory,
            &sys::c_name(staged.as_bytes())?,
            directory,
            &sys::c_name(target.as_bytes())?,
        )
    }

    fn remove(&self, name: &OsStr) -> io::Result<()> {
        sys::unlink_at(self.handle.as_raw_fd(), &sys::c_name(name.as_bytes())?, 0)
    }
}

/// Every entry is opened relative to its directory's handle. Only a volume root is opened
/// by path. Type-checked for Windows but never run there; see the record.
#[cfg(windows)]
impl Directory {
    fn anchor(path: &Path) -> io::Result<Self> {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TRAVERSE, SYNCHRONIZE,
        };

        let handle = fs::OpenOptions::new()
            .access_mode(FILE_TRAVERSE | FILE_READ_ATTRIBUTES | SYNCHRONIZE)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        refuse_reparse_point(&handle)?;
        Ok(Self {
            handle: Arc::new(handle),
        })
    }

    fn child(&self, name: &OsStr) -> io::Result<Self> {
        use windows_sys::Wdk::Storage::FileSystem::FILE_DIRECTORY_FILE;
        use windows_sys::Win32::Storage::FileSystem::FILE_TRAVERSE;

        let handle = self.open_entry(name, FILE_TRAVERSE, FILE_DIRECTORY_FILE)?;
        Ok(Self {
            handle: Arc::new(handle),
        })
    }

    /// A filesystem that cannot supply the 128-bit ID fails the check.
    fn identity(&self) -> io::Result<Identity> {
        use windows_sys::Win32::Storage::FileSystem::{FILE_ID_INFO, FileIdInfo};

        // SAFETY: `FileIdInfo` fills a `FILE_ID_INFO`.
        let id: FILE_ID_INFO = unsafe { handle_information(&self.handle, FileIdInfo)? };
        Ok((id.VolumeSerialNumber, id.FileId.Identifier))
    }

    /// Open a file for reading, refusing a link or any other reparse point.
    fn open_file(&self, name: &OsStr) -> io::Result<File> {
        use windows_sys::Win32::Foundation::GENERIC_READ;

        self.open_entry(name, GENERIC_READ, 0)
    }

    /// The target's metadata, read from one handle, or `None` for an absent target. A link
    /// or any other reparse point is refused.
    fn existing(&self, name: &OsStr) -> io::Result<Option<Existing>> {
        use windows_sys::Win32::Storage::FileSystem::READ_CONTROL;

        match self.open_entry(name, READ_CONTROL, 0) {
            Ok(file) => Existing::read(&file).map(Some),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// A new staging file, shared with nobody, whose protected DACL grants only its owner.
    fn create_private(&self, name: &OsStr) -> io::Result<File> {
        use windows_sys::Wdk::Storage::FileSystem::{FILE_CREATE, FILE_NON_DIRECTORY_FILE};
        use windows_sys::Win32::Foundation::GENERIC_WRITE;
        use windows_sys::Win32::Storage::FileSystem::{DELETE, WRITE_DAC};

        let security = super::supervisor::OwnerOnlySecurity::new()?;
        self.nt_create(
            name,
            GENERIC_WRITE | DELETE | WRITE_DAC,
            0,
            FILE_CREATE,
            FILE_NON_DIRECTORY_FILE,
            Some(&security),
        )
    }

    /// Rename the staged file through its handle. A simple name with no root directory
    /// renames within the file's own directory. A target that was absent must still be absent.
    fn install(
        &self,
        file: File,
        _staged: &OsStr,
        target: &OsStr,
        replaces: bool,
    ) -> io::Result<()> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Wdk::Storage::FileSystem::{
            FILE_RENAME_INFORMATION, FileRenameInformation, NtSetInformationFile,
        };
        use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

        let name = entry_name(target)?;
        let name_bytes = name.len() * 2;
        let size = size_of::<FILE_RENAME_INFORMATION>() + name_bytes;
        let mut buffer = vec![0u64; size.div_ceil(8)];
        let information = buffer.as_mut_ptr().cast::<FILE_RENAME_INFORMATION>();
        let mut status_block = IO_STATUS_BLOCK::default();
        // SAFETY: the buffer is zeroed, aligned for the structure and large enough for it and
        // the name, and it and the handle outlive the call. `entry_name` bounds the sizes.
        let status = unsafe {
            (*information).Anonymous.ReplaceIfExists = replaces;
            (*information).FileNameLength = name_bytes as u32;
            std::ptr::copy_nonoverlapping(
                name.as_ptr(),
                (&raw mut (*information).FileName).cast::<u16>(),
                name.len(),
            );
            NtSetInformationFile(
                file.as_raw_handle(),
                &mut status_block,
                information.cast(),
                size as u32,
                FileRenameInformation,
            )
        };
        nt_result(status)
    }

    fn remove(&self, name: &OsStr) -> io::Result<()> {
        use windows_sys::Wdk::Storage::FileSystem::FILE_DELETE_ON_CLOSE;
        use windows_sys::Win32::Storage::FileSystem::DELETE;

        self.open_entry(name, DELETE, FILE_DELETE_ON_CLOSE)
            .map(drop)
    }

    /// Open an existing entry itself, without delete sharing, and refuse a reparse point.
    fn open_entry(&self, name: &OsStr, access: u32, options: u32) -> io::Result<File> {
        use windows_sys::Wdk::Storage::FileSystem::FILE_OPEN;
        use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};

        let share = FILE_SHARE_READ | FILE_SHARE_WRITE;
        let file = self.nt_create(name, access, share, FILE_OPEN, options, None)?;
        refuse_reparse_point(&file)?;
        Ok(file)
    }

    /// `NtCreateFile` on one name in this directory. Win32 has no handle-relative open.
    fn nt_create(
        &self,
        name: &OsStr,
        access: u32,
        share: u32,
        disposition: u32,
        options: u32,
        security: Option<&super::supervisor::OwnerOnlySecurity>,
    ) -> io::Result<File> {
        use std::os::windows::io::{AsRawHandle, FromRawHandle};
        use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
        use windows_sys::Wdk::Storage::FileSystem::{
            FILE_OPEN_REPARSE_POINT, FILE_SYNCHRONOUS_IO_NONALERT, NtCreateFile,
        };
        use windows_sys::Win32::Foundation::{OBJ_CASE_INSENSITIVE, UNICODE_STRING};
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_NORMAL, FILE_READ_ATTRIBUTES, SYNCHRONIZE,
        };
        use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

        let mut name = entry_name(name)?;
        let name_bytes = (name.len() * 2) as u16;
        let object_name = UNICODE_STRING {
            Length: name_bytes,
            MaximumLength: name_bytes,
            Buffer: name.as_mut_ptr(),
        };
        let attributes = OBJECT_ATTRIBUTES {
            Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
            RootDirectory: self.handle.as_raw_handle(),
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
        // SAFETY: the directory handle, name, descriptor and out-parameters outlive the call.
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
        Ok(unsafe { File::from_raw_handle(handle) })
    }
}

/// A refusal whose reason is passed on to the provider.
#[cfg(windows)]
fn refused(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, reason)
}

/// One name for a handle-relative call. A separator would name an entry elsewhere, and a
/// colon would name a stream of another file. The length fits a `UNICODE_STRING`.
#[cfg(windows)]
fn entry_name(name: &OsStr) -> io::Result<Vec<u16>> {
    use std::os::windows::ffi::OsStrExt;

    let wide: Vec<u16> = name.encode_wide().collect();
    if wide.contains(&u16::from(b':')) {
        return Err(refused("a name that contains ':' is refused"));
    }
    let separator = |unit: &u16| [u16::from(b'\\'), u16::from(b'/'), 0].contains(unit);
    if wide.is_empty()
        || name == "."
        || name == ".."
        || wide.iter().any(separator)
        || wide.len() > usize::from(u16::MAX / 2)
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(wide)
}

#[cfg(windows)]
fn nt_result(status: windows_sys::Win32::Foundation::NTSTATUS) -> io::Result<()> {
    use windows_sys::Win32::Foundation::RtlNtStatusToDosError;

    if status >= 0 {
        return Ok(());
    }
    // SAFETY: a pure conversion of the status value.
    let code = unsafe { RtlNtStatusToDosError(status) };
    Err(io::Error::from_raw_os_error(code as i32))
}

#[cfg(windows)]
fn refuse_reparse_point(file: &File) -> io::Result<()> {
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

    if file.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(refused("a link or other reparse point is refused"));
    }
    Ok(())
}

/// One fixed-size information class, read from an open handle.
///
/// # Safety
/// `class` must fill a `T`, and `T` must be valid when zeroed.
#[cfg(windows)]
unsafe fn handle_information<T>(
    file: &File,
    class: windows_sys::Win32::Storage::FileSystem::FILE_INFO_BY_HANDLE_CLASS,
) -> io::Result<T> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::GetFileInformationByHandleEx;

    // SAFETY: the caller promises that a zeroed `T` is valid.
    let mut information: T = unsafe { std::mem::zeroed() };
    // SAFETY: an open handle and writable storage of the size the class fills.
    let read = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            class,
            (&raw mut information).cast(),
            size_of::<T>() as u32,
        )
    };
    if read == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(information)
}

/// The DACL, attributes and creation time that a replaced target passes on.
#[cfg(windows)]
struct Existing {
    /// A self-relative security descriptor, in units that keep it aligned.
    security: Vec<u64>,
    basic: windows_sys::Win32::Storage::FileSystem::FILE_BASIC_INFO,
}

#[cfg(windows)]
impl Existing {
    /// Read everything from one verified handle. A read-only target is refused, and so is an
    /// encrypted one, because its replacement would be written unencrypted.
    fn read(file: &File) -> io::Result<Self> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Security::{DACL_SECURITY_INFORMATION, GetKernelObjectSecurity};
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_ENCRYPTED, FILE_ATTRIBUTE_READONLY, FILE_BASIC_INFO, FileBasicInfo,
        };

        // SAFETY: `FileBasicInfo` fills a `FILE_BASIC_INFO`.
        let basic: FILE_BASIC_INFO = unsafe { handle_information(file, FileBasicInfo)? };
        if basic.FileAttributes & FILE_ATTRIBUTE_READONLY != 0 {
            return Err(refused("a read-only file is not replaced"));
        }
        if basic.FileAttributes & FILE_ATTRIBUTE_ENCRYPTED != 0 {
            return Err(refused("an encrypted file is not replaced"));
        }
        let mut security: Vec<u64> = Vec::new();
        let mut needed = 0;
        // The first call only reports the size.
        for _ in 0..2 {
            // SAFETY: an open handle and writable storage of the stated size.
            let read = unsafe {
                GetKernelObjectSecurity(
                    file.as_raw_handle(),
                    DACL_SECURITY_INFORMATION,
                    security.as_mut_ptr().cast(),
                    (security.len() * 8) as u32,
                    &mut needed,
                )
            };
            if read != 0 {
                return Ok(Self { security, basic });
            }
            security.resize((needed as usize).div_ceil(8), 0);
        }
        Err(io::Error::last_os_error())
    }

    fn apply(&self, file: &File) -> io::Result<()> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Security::{DACL_SECURITY_INFORMATION, SetKernelObjectSecurity};
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_ARCHIVE, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_NORMAL,
            FILE_ATTRIBUTE_NOT_CONTENT_INDEXED, FILE_ATTRIBUTE_SYSTEM, FILE_BASIC_INFO,
            FileBasicInfo, SetFileInformationByHandle,
        };

        let settable = FILE_ATTRIBUTE_ARCHIVE
            | FILE_ATTRIBUTE_HIDDEN
            | FILE_ATTRIBUTE_NOT_CONTENT_INDEXED
            | FILE_ATTRIBUTE_SYSTEM;
        // Zero leaves a time as it is, and zero attributes would leave those too.
        let basic = FILE_BASIC_INFO {
            CreationTime: self.basic.CreationTime,
            FileAttributes: match self.basic.FileAttributes & settable {
                0 => FILE_ATTRIBUTE_NORMAL,
                attributes => attributes,
            },
            ..Default::default()
        };
        // SAFETY: an open handle, one `FILE_BASIC_INFO` of the stated size and the descriptor
        // that `read` filled, all of which outlive the calls.
        let applied = unsafe {
            SetFileInformationByHandle(
                file.as_raw_handle(),
                FileBasicInfo,
                (&raw const basic).cast(),
                size_of::<FILE_BASIC_INFO>() as u32,
            ) != 0
                && SetKernelObjectSecurity(
                    file.as_raw_handle(),
                    DACL_SECURITY_INFORMATION,
                    self.security.as_ptr().cast_mut().cast(),
                ) != 0
        };
        if !applied {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

/// A filesystem root pinned when it was admitted.
#[derive(Clone, Debug)]
pub(crate) struct Root {
    path: PathBuf,
    /// `None` when the root could not be opened at admission. It then stays unusable,
    /// and stays listed so that the session cwd does not take its place.
    identity: Option<Identity>,
    /// Windows only: set for every clone by the first failed check, and never cleared.
    revoked: Option<Arc<AtomicBool>>,
    /// Keeps the inode from being reused. Windows holds no handle between requests, because
    /// it would block renaming or deleting directories there.
    #[cfg(unix)]
    _pinned: Option<Directory>,
}

impl Root {
    /// `current` (what the root's path names now), if it is the directory that was admitted.
    fn verify<T>(&self, current: io::Result<(Identity, T)>) -> io::Result<T> {
        let admitted = matches!(&current, Ok((identity, _)) if Some(*identity) == self.identity);
        let revoked = self.revoked.as_ref();
        let revoked = revoked.is_some_and(|flag| flag.fetch_or(!admitted, Ordering::SeqCst));
        let (_, directory) = current?;
        if revoked || !admitted {
            return Err(io::Error::other("the ACP root was replaced"));
        }
        Ok(directory)
    }

    fn directory(&self) -> io::Result<Directory> {
        self.verify(
            Directory::open(&self.path).and_then(|current| Ok((current.identity()?, current))),
        )
    }
}

/// Resolve and pin one root. `None` for a value that names no local path. This is
/// filesystem I/O, so only blocking work calls it.
pub(crate) fn admit_root(value: &str) -> Option<Root> {
    admit(value, cfg!(windows))
}

fn admit(value: &str, revocable: bool) -> Option<Root> {
    let path = root_path_from_value(value)?;
    let directory = Directory::open(&path).ok();
    let identity = directory
        .as_ref()
        .and_then(|directory| directory.identity().ok());
    Some(Root {
        path,
        identity,
        revoked: revocable.then(Arc::default),
        #[cfg(unix)]
        _pinned: directory,
    })
}

/// The directory that holds a request's target, reached from a pinned root.
struct Parent<'a> {
    root: &'a Root,
    names: Vec<&'a OsStr>,
    directory: Directory,
    /// The target's name in `directory`.
    name: &'a OsStr,
}

impl<'a> Parent<'a> {
    fn open(root: &'a Root, target: &'a Path) -> io::Result<Self> {
        let relative = target
            .strip_prefix(&root.path)
            .map_err(|_| io::ErrorKind::InvalidInput)?;
        let mut names: Vec<&OsStr> = relative.iter().collect();
        // The root itself is not a file. `.` fails as one without leaving the root.
        let name = names.pop().unwrap_or(OsStr::new("."));
        let directory = root.directory()?.descend(names.iter().copied())?;
        let parent = Self {
            root,
            names,
            directory,
            name,
        };
        parent.check()?;
        Ok(parent)
    }

    /// Refuse when the root's path or the way from the root no longer leads here.
    fn check(&self) -> io::Result<()> {
        let reached = self.root.directory()?.descend(self.names.iter().copied())?;
        if !reached.is_same(&self.directory)? {
            return Err(io::Error::other("the directory was replaced"));
        }
        Ok(())
    }
}

fn is_git_component(name: &OsStr) -> bool {
    if cfg!(any(target_os = "macos", windows)) {
        name.to_str()
            .is_some_and(|name| name.eq_ignore_ascii_case(".git"))
    } else {
        name == ".git"
    }
}

/// The caller and session roots, or the session cwd when there are none.
fn effective_roots<'a>(roots: &'a [Root], cwd: Option<&'a Root>) -> &'a [Root] {
    if roots.is_empty() {
        cwd.map(std::slice::from_ref).unwrap_or_default()
    } else {
        roots
    }
}

/// Confine an already-resolved target to the effective roots and return the index of the
/// one that holds it. A root that is unusable or was replaced holds nothing. The `.git`
/// refusal checks every component of the resolved path.
pub(crate) fn resolve_contained(
    target: &Path,
    roots: &[Root],
    cwd: Option<&Root>,
) -> Result<usize, (i64, &'static str)> {
    let roots = effective_roots(roots, cwd);
    if roots.is_empty() {
        return Err((SERVER_ERROR, "No ACP session roots are available"));
    }
    let index = roots
        .iter()
        .position(|root| target.starts_with(&root.path) && root.directory().is_ok())
        .ok_or((INVALID_PARAMS, "path is outside the ACP session root"))?;
    let touches_git = target.components().any(|component| match component {
        Component::Normal(name) => is_git_component(name),
        _ => false,
    });
    if touches_git {
        return Err((INVALID_PARAMS, "access to .git paths is not allowed"));
    }
    Ok(index)
}

fn resolve_file_path<'a>(
    path: &Value,
    roots: &'a [Root],
    cwd: Option<&'a Root>,
) -> Result<(PathBuf, &'a Root), FsError> {
    let path = path
        .as_str()
        .filter(|path| !path.trim().is_empty())
        .ok_or_else(|| invalid("path must be a non-empty string"))?;
    let target = Path::new(path);
    if !target.is_absolute() {
        return Err(invalid("path must be absolute"));
    }
    let target = resolve_lenient(target);
    let index =
        resolve_contained(&target, roots, cwd).map_err(|(code, message)| (code, message.into()))?;
    Ok((target, &effective_roots(roots, cwd)[index]))
}

fn optional_int(value: &Value, name: &str, minimum: i64) -> Result<Option<i64>, FsError> {
    let number = match value {
        Value::Null => return Ok(None),
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_u64().map(|_| i64::MAX))
            .or_else(|| {
                number
                    .as_f64()
                    .filter(|float| float.fract() == 0.0 && float.is_finite())
                    .map(|float| float as i64)
            }),
        _ => None,
    }
    .ok_or_else(|| invalid(format!("{name} must be an integer")))?;
    if number < minimum {
        return Err(invalid(format!("{name} must be >= {minimum}")));
    }
    Ok(Some(number))
}

/// Read the target through its pinned root. Nothing is returned when the directory was
/// replaced during the read.
fn read_contained(root: &Root, target: &Path) -> io::Result<Vec<u8>> {
    let parent = Parent::open(root, target)?;
    let mut bytes = Vec::new();
    parent
        .directory
        .open_file(parent.name)?
        .read_to_end(&mut bytes)?;
    parent.check()?;
    Ok(bytes)
}

/// `read_text_file` with Python universal-newline decoding and line slicing.
pub(crate) fn read_text_file(
    path: &Value,
    roots: &[Root],
    cwd: Option<&Root>,
    line: &Value,
    limit: &Value,
) -> Result<String, FsError> {
    let (target, root) = resolve_file_path(path, roots, cwd)?;
    let start = optional_int(line, "line", 1)?;
    let limit = optional_int(limit, "limit", 0)?;
    let bytes = read_contained(root, &target).map_err(|error| match error.kind() {
        io::ErrorKind::NotFound => server("file does not exist"),
        _ => server(format!(
            "failed to read file: {}",
            py_os_error(&error, &target)
        )),
    })?;
    let text = String::from_utf8(bytes).map_err(|_| server("file is not valid UTF-8 text"))?;
    let content = text.replace("\r\n", "\n").replace('\r', "\n");
    if start.is_none() && limit.is_none() {
        return Ok(content);
    }
    let lines = py_splitlines_keepends(&content);
    let skip = usize::try_from(start.unwrap_or(1) - 1).unwrap_or(usize::MAX);
    let take = limit.map_or(usize::MAX, |limit| {
        usize::try_from(limit).unwrap_or(usize::MAX)
    });
    Ok(lines.into_iter().skip(skip).take(take).collect())
}

/// Install the staged file, or run cleanup and keep the install error.
pub(crate) fn commit_atomic_write(
    install: impl FnOnce() -> io::Result<()>,
    cleanup: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    install().inspect_err(|_| {
        let _ = cleanup();
    })
}

/// `message`, with the reason when the error is a refusal of our own rather than the
/// operating system's.
fn with_refusal(message: &str, error: &io::Error) -> FsError {
    if error.kind() == io::ErrorKind::Unsupported && error.raw_os_error().is_none() {
        server(format!("{message}: {error}"))
    } else {
        server(message)
    }
}

/// `write_text_file`: stage beside the target, fsync, keep the existing mode
/// (new files are private), then replace atomically. Returns the byte count.
pub(crate) fn write_text_file(
    path: &Value,
    roots: &[Root],
    cwd: Option<&Root>,
    content: &Value,
) -> Result<usize, FsError> {
    let (target, root) = resolve_file_path(path, roots, cwd)?;
    let content = content
        .as_str()
        .ok_or_else(|| invalid("content must be a string"))?;
    let parent = Parent::open(root, &target)
        .map_err(|error| with_refusal("parent directory does not exist", &error))?;
    let directory = &parent.directory;
    let existing = directory
        .existing(parent.name)
        .map_err(|error| with_refusal("failed to inspect target file", &error))?;
    let mut staged = OsString::from(".");
    staged.push(parent.name);
    staged.push(format!(".{}.tmp", uuid::Uuid::new_v4().simple()));
    let mut file = directory
        .create_private(&staged)
        .map_err(|_| server("failed to create temporary file"))?;
    commit_atomic_write(
        || {
            file.write_all(content.as_bytes())?;
            file.sync_all()?;
            if let Some(existing) = &existing {
                #[cfg(unix)]
                file.set_permissions(existing.clone())?;
                #[cfg(windows)]
                existing.apply(&file)?;
            }
            parent.check()?;
            directory.install(file, &staged, parent.name, existing.is_some())?;
            parent.check()
        },
        || directory.remove(&staged),
    )
    .map_err(|_| server("failed to write file"))?;
    Ok(content.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_admitted_root_accepts_only_the_directory_it_pinned() {
        let admitted = tempfile::tempdir().unwrap();
        let root = admit(admitted.path().to_str().unwrap(), false).unwrap();
        let other = admit_root(tempfile::tempdir().unwrap().path().to_str().unwrap()).unwrap();

        root.directory().unwrap();
        let error = root.verify(Ok((other.identity.unwrap(), ()))).unwrap_err();
        assert_eq!(error.to_string(), "the ACP root was replaced");
        // A root whose directory is held open stays usable after a mismatch.
        root.directory().unwrap();
    }

    #[test]
    fn a_failed_check_revokes_every_clone_until_a_new_admission() {
        let directory = tempfile::tempdir().unwrap();
        let admit = || admit(directory.path().to_str().unwrap(), true).unwrap();
        let failures: [fn(&Root) -> io::Result<()>; 3] = [
            |root| root.verify(Ok((Identity::default(), ()))),
            |root| root.verify(Err(io::Error::other("no file ID"))),
            |root| {
                let aside = root.path.with_extension("aside");
                fs::rename(&root.path, &aside).unwrap();
                let opened = root.directory().map(drop);
                fs::rename(&aside, &root.path).unwrap();
                opened
            },
        ];
        let refused = failures.map(|fail| {
            let root = admit();
            let clone = root.clone();
            clone.directory().unwrap();
            fail(&root).unwrap_err();
            [root, clone].map(|root| root.directory().is_err())
        });
        assert_eq!(refused, [[true; 2]; 3]);
        admit().directory().unwrap();
    }
}
