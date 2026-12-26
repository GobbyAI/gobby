//! `paths.py:103-108`, the Gobby home Python resolves, over injected home inputs so both
//! platforms' rules are pure and testable anywhere.
//!
//! Python: a missing or blank (`str.strip()`) `GOBBY_HOME` is `Path.home() / ".gobby"`; any
//! other value is `Path(value).expanduser()`. A tilde Python cannot expand raises
//! `RuntimeError` (CPython 3.14.3 `pathlib/__init__.py:1240-1250`); here it is
//! `HomeUnresolved`.

use std::ffi::OsStr;
use std::path::PathBuf;

#[derive(Debug, thiserror::Error)]
#[error("could not determine the home directory")]
pub struct HomeUnresolved;

/// The home directory of the real uid's account (`None`) or of a named account
/// (`Some(name)`), or `None` when there is no such passwd entry.
#[cfg(any(unix, test))]
pub(crate) type AccountHome<'a> = &'a dyn Fn(Option<&[u8]>) -> Option<Vec<u8>>;

/// The home inputs Python's `posixpath.expanduser` reads: `HOME` and the passwd lookup.
#[cfg(any(unix, test))]
pub(crate) struct PosixHomeInputs<'a> {
    pub home: Option<&'a [u8]>,
    pub account: AccountHome<'a>,
}

/// The home inputs Python's `ntpath.expanduser` reads, as UTF-16.
#[derive(Default)]
#[cfg(any(windows, test))]
pub(crate) struct WindowsHomeInputs<'a> {
    pub userprofile: Option<&'a [u16]>,
    pub homedrive: Option<&'a [u16]>,
    pub homepath: Option<&'a [u16]>,
    pub username: Option<&'a [u16]>,
}

/// Python's `str.strip()` whitespace: Unicode White_Space plus the separators U+001C-U+001F.
fn python_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// Whether a configured value is blank to `str.strip()`. Undecodable bytes are not blank.
fn blank(text: Option<String>) -> bool {
    text.is_some_and(|text| text.chars().all(python_space))
}

/// `posixpath.expanduser` (CPython 3.14.3): `None` where Python returns the path unchanged.
#[cfg(any(unix, test))]
fn posix_expand(path: &[u8], inputs: &PosixHomeInputs<'_>) -> Option<Vec<u8>> {
    let end = path[1..]
        .iter()
        .position(|byte| *byte == b'/')
        .map_or(path.len(), |at| at + 1);
    let home = if end == 1 {
        match inputs.home {
            Some(home) => home.to_vec(),
            None => (inputs.account)(None)?,
        }
    } else {
        (inputs.account)(Some(&path[1..end]))?
    };
    let trimmed = home.len() - home.iter().rev().take_while(|byte| **byte == b'/').count();
    let mut expanded = home[..trimmed].to_vec();
    expanded.extend_from_slice(&path[end..]);
    if expanded.is_empty() {
        expanded.push(b'/');
    }
    Some(expanded)
}

/// The first component pathlib parses from an unrooted path, as a range: separators and `.`
/// components before it are skipped. `None` when the path starts with a separator or has no
/// component.
fn first_component<T: Copy + PartialEq>(
    path: &[T],
    is_sep: impl Fn(T) -> bool,
    dot: T,
) -> Option<(usize, usize)> {
    if path.first().copied().is_some_and(&is_sep) {
        return None;
    }
    let mut start = 0;
    loop {
        start += path[start..]
            .iter()
            .take_while(|unit| is_sep(**unit))
            .count();
        if start == path.len() {
            return None;
        }
        let end = path[start..]
            .iter()
            .position(|unit| is_sep(*unit))
            .map_or(path.len(), |at| start + at);
        if path[start..end] != [dot] {
            return Some((start, end));
        }
        start = end;
    }
}

/// The components after the first, without their leading separators.
fn tail<T: Copy>(path: &[T], end: usize, is_sep: impl Fn(T) -> bool) -> &[T] {
    let rest = &path[end..];
    &rest[rest.iter().take_while(|unit| is_sep(**unit)).count()..]
}

/// `home / tail` as pathlib joins parsed POSIX parts.
#[cfg(any(unix, test))]
fn posix_join(mut home: Vec<u8>, tail: &[u8]) -> Vec<u8> {
    if !tail.is_empty() {
        if !home.is_empty() && home.last() != Some(&b'/') {
            home.push(b'/');
        }
        home.extend_from_slice(tail);
    }
    home
}

/// pathlib's `expanduser` over POSIX inputs (CPython 3.14.3 `pathlib/__init__.py`): an unrooted
/// path whose first component starts with `~` has that component expanded and the rest joined
/// below it; an expansion that still starts with `~` is refused.
#[cfg(any(unix, test))]
fn posix_expanduser(path: &[u8], inputs: &PosixHomeInputs<'_>) -> Result<Vec<u8>, HomeUnresolved> {
    let is_sep = |byte: u8| byte == b'/';
    match first_component(path, is_sep, b'.') {
        Some((start, end)) if path[start] == b'~' => {
            let home = posix_expand(&path[start..end], inputs)
                .filter(|home| home.first() != Some(&b'~'))
                .ok_or(HomeUnresolved)?;
            Ok(posix_join(home, tail(path, end, is_sep)))
        }
        _ => Ok(path.to_vec()),
    }
}

/// `paths.py:103-108` over POSIX inputs. The default is `Path.home() / ".gobby"`, and
/// `Path.home()` refuses only an expansion of `~` that is exactly `~`.
#[cfg(any(unix, test))]
pub(crate) fn posix_gobby_home(
    configured: Option<&[u8]>,
    inputs: &PosixHomeInputs<'_>,
) -> Result<Vec<u8>, HomeUnresolved> {
    match configured {
        Some(value) if !blank(std::str::from_utf8(value).ok().map(str::to_owned)) => {
            posix_expanduser(value, inputs)
        }
        _ => {
            let home = posix_expand(b"~", inputs)
                .filter(|home| home.as_slice() != b"~")
                .ok_or(HomeUnresolved)?;
            Ok(posix_join(home, b".gobby"))
        }
    }
}

#[cfg(any(windows, test))]
const BACKSLASH: u16 = b'\\' as u16;
#[cfg(any(windows, test))]
const SLASH: u16 = b'/' as u16;
#[cfg(any(windows, test))]
const COLON: u16 = b':' as u16;
#[cfg(any(windows, test))]
const TILDE: u16 = b'~' as u16;

#[cfg(any(windows, test))]
fn is_sep(unit: u16) -> bool {
    unit == BACKSLASH || unit == SLASH
}

/// `ntpath.join(head, tail)` for a relative `tail` without a drive; an empty `tail` leaves
/// `head` as it is, as pathlib's join of parsed parts does.
#[cfg(any(windows, test))]
fn windows_join(head: &[u16], tail: &[u16]) -> Vec<u16> {
    let mut joined = head.to_vec();
    if tail.is_empty() {
        return joined;
    }
    if tail.first().copied().is_some_and(is_sep) || head.is_empty() {
        joined.extend_from_slice(tail);
        return joined;
    }
    if head
        .last()
        .is_some_and(|last| !is_sep(*last) && *last != COLON)
    {
        joined.push(BACKSLASH);
    }
    joined.extend_from_slice(tail);
    joined
}

/// `ntpath.expanduser` (CPython 3.14.3, `ntpath.py:345-390`): `None` where Python returns the
/// path unchanged.
#[cfg(any(windows, test))]
fn windows_expand(path: &[u16], inputs: &WindowsHomeInputs<'_>) -> Option<Vec<u16>> {
    let end = path[1..]
        .iter()
        .position(|unit| is_sep(*unit))
        .map_or(path.len(), |at| at + 1);
    let mut home = match (inputs.userprofile, inputs.homepath) {
        (Some(profile), _) => profile.to_vec(),
        (None, Some(homepath)) => windows_join(inputs.homedrive.unwrap_or_default(), homepath),
        (None, None) => return None,
    };
    if end != 1 {
        let target = &path[1..end];
        if inputs.username != Some(target) {
            let split = home
                .iter()
                .rposition(|unit| is_sep(*unit))
                .map_or(0, |at| at + 1);
            let (parent, base) = home.split_at(split);
            if inputs.username != Some(base) {
                return None;
            }
            let kept = parent.len() - parent.iter().rev().take_while(|u| is_sep(**u)).count();
            let parent = match (kept, parent) {
                (0, _) => parent,
                // A drive root keeps its first separator, as in ntpath.dirname.
                (2, [_, COLON, root, ..]) if is_sep(*root) => &parent[..3],
                _ => &parent[..kept],
            };
            home = windows_join(parent, target);
        }
    }
    home.extend_from_slice(&path[end..]);
    Some(home)
}

/// pathlib's `expanduser` over Windows inputs: as on POSIX, for a path with neither a drive
/// (`X:`) nor a root.
#[cfg(any(windows, test))]
fn windows_expanduser(
    path: &[u16],
    inputs: &WindowsHomeInputs<'_>,
) -> Result<Vec<u16>, HomeUnresolved> {
    let drive = path.get(1) == Some(&COLON);
    match first_component(path, is_sep, u16::from(b'.')) {
        Some((start, end)) if !drive && path[start] == TILDE => {
            let home = windows_expand(&path[start..end], inputs)
                .filter(|home| home.first() != Some(&TILDE))
                .ok_or(HomeUnresolved)?;
            Ok(windows_join(&home, tail(path, end, is_sep)))
        }
        _ => Ok(path.to_vec()),
    }
}

/// `paths.py:103-108` over Windows inputs; `Path.home()` refuses only an exact `~`.
#[cfg(any(windows, test))]
pub(crate) fn windows_gobby_home(
    configured: Option<&[u16]>,
    inputs: &WindowsHomeInputs<'_>,
) -> Result<Vec<u16>, HomeUnresolved> {
    match configured {
        Some(value) if !blank(String::from_utf16(value).ok()) => windows_expanduser(value, inputs),
        _ => {
            let home = windows_expand(&[TILDE], inputs)
                .filter(|home| home.as_slice() != [TILDE])
                .ok_or(HomeUnresolved)?;
            Ok(windows_join(
                &home,
                &".gobby".encode_utf16().collect::<Vec<_>>(),
            ))
        }
    }
}

#[cfg(unix)]
pub fn python_gobby_home(configured: Option<&OsStr>) -> Result<PathBuf, HomeUnresolved> {
    use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
    let home = std::env::var_os("HOME");
    let account = |name: Option<&[u8]>| crate::files_home::export_unix::account_home(name);
    let inputs = PosixHomeInputs {
        home: home.as_deref().map(OsStr::as_bytes),
        account: &account,
    };
    let resolved = posix_gobby_home(configured.map(OsStr::as_bytes), &inputs)?;
    Ok(PathBuf::from(std::ffi::OsString::from_vec(resolved)))
}

#[cfg(windows)]
pub fn python_gobby_home(configured: Option<&OsStr>) -> Result<PathBuf, HomeUnresolved> {
    use std::os::windows::ffi::{OsStrExt as _, OsStringExt as _};
    let wide = |value: &OsStr| value.encode_wide().collect::<Vec<u16>>();
    let read = |name: &str| std::env::var_os(name).map(|value| wide(&value));
    let (userprofile, homedrive, homepath, username) = (
        read("USERPROFILE"),
        read("HOMEDRIVE"),
        read("HOMEPATH"),
        read("USERNAME"),
    );
    let inputs = WindowsHomeInputs {
        userprofile: userprofile.as_deref(),
        homedrive: homedrive.as_deref(),
        homepath: homepath.as_deref(),
        username: username.as_deref(),
    };
    let resolved = windows_gobby_home(configured.map(wide).as_deref(), &inputs)?;
    Ok(PathBuf::from(std::ffi::OsString::from_wide(&resolved)))
}

#[cfg(not(any(unix, windows)))]
pub fn python_gobby_home(configured: Option<&OsStr>) -> Result<PathBuf, HomeUnresolved> {
    let _ = configured;
    Err(HomeUnresolved)
}
