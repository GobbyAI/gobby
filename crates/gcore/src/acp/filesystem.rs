//! ACP client filesystem requests (`acp_filesystem.py`), confined to caller roots.

use std::fs;
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};

use serde_json::Value;

use super::content::py_splitlines_keepends;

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

/// `normalize_roots`: usable local roots, resolved and deduplicated in order.
pub(crate) fn normalize_roots<'a>(values: impl IntoIterator<Item = &'a str>) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    for root in values.into_iter().filter_map(root_path_from_value) {
        if !roots.contains(&root) {
            roots.push(root);
        }
    }
    roots
}

fn is_git_component(name: &std::ffi::OsStr) -> bool {
    if cfg!(any(target_os = "macos", windows)) {
        name.to_str()
            .is_some_and(|name| name.eq_ignore_ascii_case(".git"))
    } else {
        name == ".git"
    }
}

/// Confine an already-resolved target to the roots, or to the session cwd when no
/// root is usable. The `.git` refusal checks every component of the resolved path.
pub(crate) fn resolve_contained(
    target: &Path,
    roots: &[PathBuf],
    cwd: Option<&Path>,
) -> Result<PathBuf, (i64, &'static str)> {
    let fallback;
    let roots = if roots.is_empty() {
        fallback = cwd
            .and_then(|cwd| cwd.to_str())
            .map(|cwd| normalize_roots([cwd]))
            .unwrap_or_default();
        &fallback
    } else {
        roots
    };
    if roots.is_empty() {
        return Err((SERVER_ERROR, "No ACP session roots are available"));
    }
    if !roots.iter().any(|root| target.starts_with(root)) {
        return Err((INVALID_PARAMS, "path is outside the ACP session root"));
    }
    let touches_git = target.components().any(|component| match component {
        Component::Normal(name) => is_git_component(name),
        _ => false,
    });
    if touches_git {
        return Err((INVALID_PARAMS, "access to .git paths is not allowed"));
    }
    Ok(target.to_path_buf())
}

fn resolve_file_path(
    path: &Value,
    roots: &[PathBuf],
    cwd: Option<&Path>,
) -> Result<PathBuf, FsError> {
    let path = path
        .as_str()
        .filter(|path| !path.trim().is_empty())
        .ok_or_else(|| invalid("path must be a non-empty string"))?;
    let target = Path::new(path);
    if !target.is_absolute() {
        return Err(invalid("path must be absolute"));
    }
    resolve_contained(&resolve_lenient(target), roots, cwd)
        .map_err(|(code, message)| (code, message.into()))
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

/// `read_text_file` with Python universal-newline decoding and line slicing.
pub(crate) fn read_text_file(
    path: &Value,
    roots: &[PathBuf],
    cwd: Option<&Path>,
    line: &Value,
    limit: &Value,
) -> Result<String, FsError> {
    let target = resolve_file_path(path, roots, cwd)?;
    let start = optional_int(line, "line", 1)?;
    let limit = optional_int(limit, "limit", 0)?;
    let bytes = fs::read(&target).map_err(|error| match error.kind() {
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
    roots: &[PathBuf],
    cwd: Option<&Path>,
    content: &Value,
) -> Result<usize, FsError> {
    let target = resolve_file_path(path, roots, cwd)?;
    let content = content
        .as_str()
        .ok_or_else(|| invalid("content must be a string"))?;
    let parent = target
        .parent()
        .filter(|parent| parent.is_dir())
        .ok_or_else(|| server("parent directory does not exist"))?;
    let existing = match fs::metadata(&target) {
        Ok(metadata) => Some(metadata.permissions()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(_) => return Err(server("failed to inspect target file")),
    };
    let name = target
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let staged = parent.join(format!(".{name}.{}.tmp", uuid::Uuid::new_v4().simple()));
    let mut file =
        create_private(&staged).map_err(|_| server("failed to create temporary file"))?;
    commit_atomic_write(
        || {
            file.write_all(content.as_bytes())?;
            file.sync_all()?;
            drop(file);
            install(&staged, &target, existing)
        },
        || fs::remove_file(&staged),
    )
    .map_err(|_| server("failed to write file"))?;
    Ok(content.len())
}

/// A new staging file readable only by its owner (mode 0600 on POSIX).
#[cfg(not(windows))]
fn create_private(path: &Path) -> io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

/// Keep an existing target's mode, then rename over it.
#[cfg(not(windows))]
fn install(staged: &Path, target: &Path, existing: Option<fs::Permissions>) -> io::Result<()> {
    if let Some(permissions) = existing {
        fs::set_permissions(staged, permissions)?;
    }
    fs::rename(staged, target)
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
fn install(staged: &Path, target: &Path, existing: Option<fs::Permissions>) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{REPLACEFILE_IGNORE_MERGE_ERRORS, ReplaceFileW};

    if existing.is_none() {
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
