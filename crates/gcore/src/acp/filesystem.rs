//! ACP client filesystem requests (`acp_filesystem.py`), confined to caller roots.
//!
//! A root is pinned as an open directory when it is admitted. Every request walks from
//! that handle without following links, so a path swapped after the containment check
//! cannot redirect the read or the write.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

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

/// An open directory that no link was followed to reach.
#[derive(Clone, Debug)]
struct Directory {
    handle: Arc<File>,
    /// Windows calls take paths. Neither this directory nor one above it can be renamed
    /// or replaced while these handles are held without delete sharing.
    #[cfg(windows)]
    path: PathBuf,
    #[cfg(windows)]
    _above: Option<Arc<Directory>>,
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

    /// (device, inode), which stays unique while the handle is open.
    fn identity(&self) -> io::Result<(u64, u64)> {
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
    fn existing(&self, name: &OsStr) -> io::Result<Option<fs::Permissions>> {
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

    /// Rename the staged file, whose mode is already set, over the target.
    fn install(&self, staged: &OsStr, target: &OsStr, _replaces: bool) -> io::Result<()> {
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

/// NEVER COMPILED on any Windows target; see the record.
#[cfg(windows)]
impl Directory {
    fn anchor(path: &Path) -> io::Result<Self> {
        Self::open_held(path.to_path_buf(), None)
    }

    fn child(&self, name: &OsStr) -> io::Result<Self> {
        Self::open_held(self.path.join(name), Some(Arc::new(self.clone())))
    }

    /// Listing access takes part in share checks; attribute-only access does not.
    fn open_held(path: PathBuf, above: Option<Arc<Self>>) -> io::Result<Self> {
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_LIST_DIRECTORY,
        };

        let handle = open_no_reparse(&path, FILE_LIST_DIRECTORY, FILE_FLAG_BACKUP_SEMANTICS)?;
        if !handle.metadata()?.is_dir() {
            return Err(io::ErrorKind::NotADirectory.into());
        }
        Ok(Self {
            handle: Arc::new(handle),
            path,
            _above: above,
        })
    }

    /// (volume serial number, file index), which stays unique while the handle is open.
    fn identity(&self) -> io::Result<(u64, u64)> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
        };

        let mut information = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: an open handle and writable storage for one result.
        let read =
            unsafe { GetFileInformationByHandle(self.handle.as_raw_handle(), &mut information) };
        if read == 0 {
            return Err(io::Error::last_os_error());
        }
        let index =
            (u64::from(information.nFileIndexHigh) << 32) | u64::from(information.nFileIndexLow);
        Ok((u64::from(information.dwVolumeSerialNumber), index))
    }

    /// Open a file for reading, refusing a link or any other reparse point.
    fn open_file(&self, name: &OsStr) -> io::Result<File> {
        use windows_sys::Win32::Foundation::GENERIC_READ;

        open_no_reparse(&self.path.join(name), GENERIC_READ, 0)
    }

    /// The target's permissions, or `None` for an absent target or a dangling link.
    fn existing(&self, name: &OsStr) -> io::Result<Option<fs::Permissions>> {
        match fs::symlink_metadata(self.path.join(name)) {
            Ok(metadata) if metadata.is_symlink() => Ok(None),
            Ok(metadata) => Ok(Some(metadata.permissions())),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn create_private(&self, name: &OsStr) -> io::Result<File> {
        create_private(&self.path.join(name))
    }

    fn install(&self, staged: &OsStr, target: &OsStr, replaces: bool) -> io::Result<()> {
        install(&self.path.join(staged), &self.path.join(target), replaces)
    }

    fn remove(&self, name: &OsStr) -> io::Result<()> {
        fs::remove_file(self.path.join(name))
    }
}

/// Open an entry itself, without delete sharing, and refuse it when it is a reparse point.
/// NEVER COMPILED on any Windows target; see the record.
#[cfg(windows)]
fn open_no_reparse(path: &Path, access: u32, flags: u32) -> io::Result<File> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
        FILE_SHARE_WRITE,
    };

    let file = fs::OpenOptions::new()
        .access_mode(access)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | flags)
        .open(path)?;
    if file.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::ErrorKind::NotFound.into());
    }
    Ok(file)
}

/// A filesystem root pinned when it was admitted.
#[derive(Clone, Debug)]
pub(crate) struct Root {
    path: PathBuf,
    /// `None` when the root could not be opened at admission. It then stays unusable,
    /// and stays listed so that the session cwd does not take its place.
    directory: Option<Directory>,
}

impl Root {
    /// The pinned directory, if `current` (what the root's path names now) is still it.
    fn verify(&self, current: io::Result<Directory>) -> io::Result<&Directory> {
        let pinned = self.directory.as_ref().ok_or(io::ErrorKind::NotFound)?;
        if !current?.is_same(pinned)? {
            return Err(io::Error::other("the ACP root was replaced"));
        }
        Ok(pinned)
    }

    fn directory(&self) -> io::Result<&Directory> {
        self.verify(Directory::open(&self.path))
    }
}

/// Resolve and pin one root. `None` for a value that names no local path. This is
/// filesystem I/O, so only blocking work calls it.
pub(crate) fn admit_root(value: &str) -> Option<Root> {
    let path = root_path_from_value(value)?;
    let directory = Directory::open(&path).ok();
    Some(Root { path, directory })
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
        let directory = root.directory()?.clone().descend(names.iter().copied())?;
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
        let reached = self
            .root
            .directory()?
            .clone()
            .descend(self.names.iter().copied())?;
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
    let parent =
        Parent::open(root, &target).map_err(|_| server("parent directory does not exist"))?;
    let directory = &parent.directory;
    let existing = directory
        .existing(parent.name)
        .map_err(|_| server("failed to inspect target file"))?;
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
            #[cfg(unix)]
            if let Some(permissions) = &existing {
                file.set_permissions(permissions.clone())?;
            }
            drop(file);
            parent.check()?;
            directory.install(&staged, parent.name, existing.is_some())?;
            parent.check()
        },
        || directory.remove(&staged),
    )
    .map_err(|_| server("failed to write file"))?;
    Ok(content.len())
}

/// A new staging file whose protected DACL grants only its owner.
/// NEVER COMPILED on any Windows target; see the record.
#[cfg(windows)]
fn create_private(path: &Path) -> io::Result<fs::File> {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::FromRawHandle;
    use windows_sys::Win32::Foundation::{GENERIC_WRITE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{CREATE_NEW, CreateFileW, FILE_ATTRIBUTE_NORMAL};

    let security = super::supervisor::OwnerOnlySecurity::new()?;
    let attributes = security.attributes();
    let name: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: a NUL-terminated path and attributes that outlive the call.
    let handle = unsafe {
        CreateFileW(
            name.as_ptr(),
            GENERIC_WRITE,
            0,
            &attributes,
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a valid handle this function exclusively owns.
    Ok(unsafe { fs::File::from_raw_handle(handle) })
}

/// ReplaceFileW keeps an existing target's ACL and attributes; a new target is
/// renamed into place with the owner-only staging ACL.
/// NEVER COMPILED on any Windows target; see the record.
#[cfg(windows)]
fn install(staged: &Path, target: &Path, replaces: bool) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{REPLACEFILE_IGNORE_MERGE_ERRORS, ReplaceFileW};

    if !replaces {
        return fs::rename(staged, target);
    }
    let wide =
        |path: &Path| -> Vec<u16> { path.as_os_str().encode_wide().chain(Some(0)).collect() };
    let (target, staged) = (wide(target), wide(staged));
    // SAFETY: NUL-terminated paths; no backup file and no reserved arguments.
    let replaced = unsafe {
        ReplaceFileW(
            target.as_ptr(),
            staged.as_ptr(),
            std::ptr::null(),
            REPLACEFILE_IGNORE_MERGE_ERRORS,
            std::ptr::null(),
            std::ptr::null(),
        )
    };
    if replaced == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_admitted_root_accepts_only_the_directory_it_pinned() {
        let admitted = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let open = |directory: &tempfile::TempDir| {
            Directory::open(&directory.path().canonicalize().unwrap())
        };
        let root = admit_root(admitted.path().to_str().unwrap()).unwrap();

        let pinned = root.verify(open(&admitted)).unwrap();
        assert!(pinned.is_same(&open(&admitted).unwrap()).unwrap());
        assert_eq!(
            root.verify(open(&other)).unwrap_err().to_string(),
            "the ACP root was replaced"
        );
    }
}
