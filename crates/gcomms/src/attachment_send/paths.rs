//! Caller paths resolved as Python resolves them: `Path(file_path).expanduser().absolute()`
//! ([`expand_requested`]), `Path.resolve(strict=True)` ([`resolve_strict`], a port of
//! `posixpath.realpath(strict=True)`), `_is_within` ([`within`]) and the public OSError text
//! a failed resolution answers ([`caller_failure_text`], named divergence D9).

use std::io;
use std::path::{Component, Path, PathBuf};

use unicode_properties::{GeneralCategory, UnicodeGeneralCategory};

/// `ENOTDIR`, the same on every Unix Gobby runs on.
#[cfg(unix)]
const ENOTDIR: i32 = 20;

/// `ELOOP`: 40 on Linux, 62 on macOS and the BSDs.
#[cfg(any(target_os = "linux", target_os = "android"))]
const ELOOP: i32 = 40;
#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
const ELOOP: i32 = 62;

/// Why strict resolution failed: the OS error and where. `depth` counts the `Normal`
/// components of the requested path through the one whose resolution failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolveFailure {
    pub errno: i32,
    /// The C library's message for `errno`, as Python's `OSError.strerror` gives it.
    pub strerror: String,
    pub depth: usize,
}

impl ResolveFailure {
    fn of_errno(errno: i32, depth: usize) -> Self {
        Self {
            errno,
            strerror: strerror(errno),
            depth,
        }
    }

    fn of_io(error: &io::Error, depth: usize) -> Self {
        match error.raw_os_error() {
            Some(errno) => Self::of_errno(errno, depth),
            None => Self {
                errno: 0,
                strerror: error.kind().to_string(),
                depth,
            },
        }
    }
}

/// `os.strerror(errno)`: std renders the C library's message with an ` (os error N)` suffix.
fn strerror(errno: i32) -> String {
    let rendered = io::Error::from_raw_os_error(errno).to_string();
    match rendered.strip_suffix(&format!(" (os error {errno})")) {
        Some(message) => message.to_owned(),
        None => rendered,
    }
}

/// `PurePosixPath` parsing: the root (`//` kept when exactly two leading slashes), and the
/// parts with empty and `.` parts dropped.
fn normalize(text: &str) -> (&'static str, Vec<&str>) {
    let root = if text.starts_with("//") && !text.starts_with("///") {
        "//"
    } else if text.starts_with('/') {
        "/"
    } else {
        ""
    };
    let parts = text
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    (root, parts)
}

/// `str(PurePosixPath(...))` of a root and parts: `.` when both are empty.
fn render(root: &str, parts: &[&str]) -> String {
    let text = format!("{root}{}", parts.join("/"));
    if text.is_empty() {
        ".".to_owned()
    } else {
        text
    }
}

/// Python's `str(Path(file_path))`.
pub(super) fn path_text(file_path: &str) -> String {
    let (root, parts) = normalize(file_path);
    render(root, &parts)
}

/// Python's `Path(file_path).expanduser().absolute()`: the path normalized as `PurePosixPath`
/// normalizes it (repeated separators and `.` components dropped, `..` kept), a leading `~`
/// expanded with `home`, and a relative path joined onto `cwd`.
///
/// Python expands `~user` from the password database and falls back to it when `HOME` is
/// unset; here both stay unexpanded and resolve as relative names.
pub fn expand_requested(file_path: &str, cwd: &Path, home: Option<&Path>) -> PathBuf {
    let (mut root, mut parts) = normalize(file_path);
    let home_text = home.and_then(Path::to_str);
    if root.is_empty()
        && parts.first() == Some(&"~")
        && let Some(home_text) = home_text
    {
        let (home_root, home_parts) = normalize(home_text);
        // `os.path.expanduser` answers the root for an empty home.
        root = if home_root.is_empty() && home_parts.is_empty() {
            "/"
        } else {
            home_root
        };
        parts = home_parts
            .into_iter()
            .chain(parts.into_iter().skip(1))
            .collect();
    }
    if root.is_empty() {
        if parts.is_empty() {
            cwd.to_path_buf()
        } else {
            cwd.join(parts.join("/"))
        }
    } else {
        PathBuf::from(render(root, &parts))
    }
}

/// One entry of the resolution stack: a name still to resolve (from the caller's path, or
/// from a symlink's target), or the marker that the symlink at this path is resolved.
enum Part {
    Name(Vec<u8>, bool),
    Resolved(PathBuf),
}

fn split_parts(bytes: &[u8], caller: bool) -> Vec<Part> {
    bytes
        .split(|&byte| byte == b'/')
        .rev()
        .map(|part| Part::Name(part.to_vec(), caller))
        .collect()
}

/// Python's `Path.resolve(strict=True)` of an absolute path: every symlink followed, `..`
/// applied to the resolved prefix, a symlink loop answered as `ELOOP` and a non-directory with
/// parts left after it as `ENOTDIR`. A failure carries no path.
#[cfg(unix)]
pub fn resolve_strict(requested: &Path) -> Result<PathBuf, ResolveFailure> {
    use std::collections::HashMap;
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let bytes = requested.as_os_str().as_bytes();
    let mut path = if bytes.starts_with(b"/") {
        PathBuf::from("/")
    } else {
        std::env::current_dir().map_err(|error| ResolveFailure::of_io(&error, 0))?
    };
    let mut rest = split_parts(bytes, true);
    let mut remaining = rest.len();
    let mut depth = 0;
    let mut seen: HashMap<PathBuf, Option<PathBuf>> = HashMap::new();
    while remaining > 0 {
        let Some(part) = rest.pop() else {
            break;
        };
        let (name, caller) = match part {
            Part::Resolved(link) => {
                seen.insert(link, Some(path.clone()));
                continue;
            }
            Part::Name(name, caller) => (name, caller),
        };
        remaining -= 1;
        if name.is_empty() || name == b"." {
            continue;
        }
        if name == b".." {
            path = path
                .parent()
                .map_or_else(|| PathBuf::from("/"), Path::to_path_buf);
            continue;
        }
        if caller {
            depth += 1;
        }
        let newpath = path.join(OsStr::from_bytes(&name));
        let metadata = std::fs::symlink_metadata(&newpath)
            .map_err(|error| ResolveFailure::of_io(&error, depth))?;
        if !metadata.file_type().is_symlink() {
            if remaining > 0 && !metadata.is_dir() {
                return Err(ResolveFailure::of_errno(ENOTDIR, depth));
            }
            path = newpath;
            continue;
        }
        if let Some(known) = seen.get(&newpath) {
            match known {
                Some(target) => {
                    path = target.clone();
                    continue;
                }
                None => return Err(ResolveFailure::of_errno(ELOOP, depth)),
            }
        }
        let target =
            std::fs::read_link(&newpath).map_err(|error| ResolveFailure::of_io(&error, depth))?;
        let target = target.as_os_str().as_bytes();
        if target.starts_with(b"/") {
            path = PathBuf::from("/");
        }
        seen.insert(newpath.clone(), None);
        rest.push(Part::Resolved(newpath));
        let parts = split_parts(target, false);
        remaining += parts.len();
        rest.extend(parts);
    }
    Ok(path)
}

/// Strict resolution where there are no Unix symlink semantics to port.
#[cfg(not(unix))]
pub fn resolve_strict(requested: &Path) -> Result<PathBuf, ResolveFailure> {
    std::fs::canonicalize(requested).map_err(|error| ResolveFailure::of_io(&error, 0))
}

/// The OSError text the tool answers for a failed resolution (named divergence D9):
/// `[Errno N] <strerror>: <repr>`, where the path is the caller's own `file_path` normalized as
/// `PurePosixPath` normalizes it (repeated separators and `.` dropped, `..` kept, a leading `~`
/// and a relative path kept as written), cut after the caller component at which resolution
/// failed. A failure in the base (the working directory or home) before any caller component
/// names the caller's whole normalized text. It never names a resolved, cwd-joined or
/// symlink-target path. `repr` quoting is Python's: single quotes, or double quotes when the
/// text contains `'` and no `"`. For an absolute caller path without symlinks this is
/// Python's own text.
pub fn caller_failure_text(file_path: &str, requested: &Path, failure: &ResolveFailure) -> String {
    let (root, parts) = normalize(file_path);
    let tilde = root.is_empty() && parts.first() == Some(&"~");
    let own: &[&str] = if tilde { &parts[1..] } else { &parts };
    let own_normal = own.iter().filter(|part| **part != "..").count();
    let requested_normal = requested
        .components()
        .filter(|component| matches!(component, Component::Normal(_)))
        .count();
    let base = requested_normal.saturating_sub(own_normal);
    let shown = if failure.depth <= base {
        render(root, &parts)
    } else {
        let wanted = failure.depth - base;
        let mut end = own.len();
        let mut counted = 0;
        for (index, part) in own.iter().enumerate() {
            if *part != ".." {
                counted += 1;
                if counted == wanted {
                    end = index + 1;
                    break;
                }
            }
        }
        let mut cut: Vec<&str> = Vec::with_capacity(end + 1);
        if tilde {
            cut.push("~");
        }
        cut.extend_from_slice(&own[..end]);
        render(root, &cut)
    };
    format!(
        "[Errno {}] {}: {}",
        failure.errno,
        failure.strerror,
        python_repr(&shown)
    )
}

/// Python's `repr(str)`.
fn python_repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::with_capacity(text.len() + 2);
    out.push(quote);
    for character in text.chars() {
        match character {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            _ if character == quote => {
                out.push('\\');
                out.push(character);
            }
            _ if printable(character) => out.push(character),
            _ => {
                let code = u32::from(character);
                if code < 0x100 {
                    out.push_str(&format!("\\x{code:02x}"));
                } else if code < 0x1_0000 {
                    out.push_str(&format!("\\u{code:04x}"));
                } else {
                    out.push_str(&format!("\\U{code:08x}"));
                }
            }
        }
    }
    out.push(quote);
    out
}

/// Python's `str.isprintable` for one character: not a control, format, surrogate,
/// private-use, unassigned or separator character, the ASCII space excepted.
fn printable(character: char) -> bool {
    character == ' '
        || !matches!(
            character.general_category(),
            GeneralCategory::Control
                | GeneralCategory::Format
                | GeneralCategory::Surrogate
                | GeneralCategory::PrivateUse
                | GeneralCategory::Unassigned
                | GeneralCategory::LineSeparator
                | GeneralCategory::ParagraphSeparator
                | GeneralCategory::SpaceSeparator
        )
}

/// The process's working directory and `HOME`, as Python's daemon reads them.
pub(crate) struct ProcessBase {
    pub(crate) cwd: Result<PathBuf, ResolveFailure>,
    pub(crate) home: Option<PathBuf>,
}

impl ProcessBase {
    pub(crate) fn current() -> Self {
        Self {
            cwd: std::env::current_dir().map_err(|error| ResolveFailure::of_io(&error, 0)),
            home: std::env::var_os("HOME").map(PathBuf::from),
        }
    }

    /// `Path(text).expanduser().absolute()`, or the working directory's failure when a
    /// relative text needs it.
    pub(crate) fn expand(&self, text: &str) -> Result<PathBuf, ResolveFailure> {
        let home = self.home.as_deref();
        match &self.cwd {
            Ok(cwd) => Ok(expand_requested(text, cwd, home)),
            Err(failure) => {
                let absolute = expand_requested(text, Path::new("/"), home);
                let relative = expand_requested(text, Path::new(""), home);
                if absolute == relative {
                    Ok(absolute)
                } else {
                    Err(failure.clone())
                }
            }
        }
    }
}

/// Python's `_is_within`: whether `resolved` lies under `root` once `root` resolves strictly.
/// A root that does not resolve contains nothing.
pub fn within(resolved: &Path, root: &Path) -> bool {
    within_from(&ProcessBase::current(), resolved, root)
}

pub(crate) fn within_from(base: &ProcessBase, resolved: &Path, root: &Path) -> bool {
    let expanded = match root.to_str() {
        Some(text) => base.expand(text),
        None => Ok(root.to_path_buf()),
    };
    expanded
        .and_then(|root| resolve_strict(&root))
        .is_ok_and(|root| resolved.starts_with(root))
}
