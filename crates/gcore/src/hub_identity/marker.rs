//! The `_personal/.gobby/project.json` marker: kept when valid, else published below files_home.
//! Both the read and the publish refuse a symlink at any component and never follow one.

#[cfg(unix)]
use std::fs;
#[cfg(unix)]
use std::io::ErrorKind;
use std::path::Path;

use serde::Serialize;

use super::{IdentityError, IdentityNotice, NoticeLevel, PERSONAL_PROJECT_NAME};
#[cfg(unix)]
use crate::files_home::sys::{DIRECTORY_FLAGS, c_name, open_at};
use crate::project::PERSONAL_PROJECT_ID;

/// The `_personal/.gobby/project.json` payload, in Python's key order.
#[derive(Serialize)]
struct PersonalMarker<'a> {
    id: &'a str,
    name: &'a str,
    created_at: &'a str,
}

/// Python's `ensure_personal_project_identity`: keeps a valid marker, else publishes one. Python's
/// chmod and repair lines are pushed onto `notices` before the publish they precede.
pub(super) fn ensure_personal_marker(
    files_home: &Path,
    created_at: &str,
    notices: &mut Vec<IdentityNotice>,
) -> Result<(), IdentityError> {
    require_files_home(files_home)?;
    let personal_dir = files_home.join(PERSONAL_PROJECT_NAME);
    #[cfg(unix)]
    restrict_personal_directory(files_home, &personal_dir, notices)?;
    let marker = personal_dir.join(".gobby").join("project.json");
    let shown = marker.display();
    let mut warn = |text: String| notices.push(IdentityNotice::new(NoticeLevel::Warn, text));
    if let Some(read) = read_marker(files_home)? {
        match read {
            Ok(data) if is_valid_personal_identity(&data) => return Ok(()),
            Ok(_) => {}
            Err(error) => warn(format!(
                "Rewriting corrupt personal project.json {shown}: {error}"
            )),
        }
        let expected = format!("expected id {PERSONAL_PROJECT_ID} and name _personal");
        warn(format!(
            "Repairing personal project.json {shown}: {expected}"
        ));
    }
    let payload = PersonalMarker {
        id: PERSONAL_PROJECT_ID,
        name: PERSONAL_PROJECT_NAME,
        created_at,
    };
    let mut content = serde_json::to_vec_pretty(&payload)
        .map_err(|error| IdentityError::Other(error.to_string()))?;
    content.push(b'\n');
    publish_marker(files_home, &content)?;
    if !matches!(read_marker(files_home)?, Some(Ok(data)) if is_valid_personal_identity(&data)) {
        return Err(IdentityError::Other(format!(
            "Failed to establish personal project identity at {shown}"
        )));
    }
    Ok(())
}

/// What a marker read found: `None` when the marker or a directory on its path is absent, else
/// the decoded JSON or why it could not be read or decoded.
type MarkerRead = Option<Result<serde_json::Value, String>>;

/// Reads `_personal/.gobby/project.json` through held descriptors: files_home, `_personal` and
/// `.gobby` are each opened `O_DIRECTORY | O_NOFOLLOW`, the two descendants by `openat` on their
/// parent's descriptor, and `project.json` is opened `O_NOFOLLOW | O_NONBLOCK` below `.gobby`
/// and must be a regular file. A symlink at any component, or a marker that is not a regular
/// file, is refused before anything is read through it. Python reads the marker by path, which
/// follows a symlink; that is not ported.
#[cfg(unix)]
fn read_marker(files_home: &Path) -> Result<MarkerRead, IdentityError> {
    use std::io::Read as _;
    use std::os::fd::AsRawFd as _;

    let refused = |error: std::io::Error| {
        IdentityError::Other(format!("cannot open files_home descendant: {error}"))
    };
    let mut parent = open_files_home(files_home)?;
    for component in [PERSONAL_PROJECT_NAME, ".gobby"] {
        let name = c_name(component.as_bytes()).map_err(refused)?;
        parent = match open_at(parent.as_raw_fd(), &name, DIRECTORY_FLAGS, 0) {
            Ok(directory) => directory,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(refused(error)),
        };
    }
    let name = c_name(b"project.json").map_err(refused)?;
    let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
    let mut file = match open_at(parent.as_raw_fd(), &name, flags, 0) {
        Ok(descriptor) => fs::File::from(descriptor),
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) if error.raw_os_error() == Some(libc::ELOOP) => return Err(refused(error)),
        Err(error) => return Ok(Some(Err(error.to_string()))),
    };
    let metadata = file.metadata().map_err(refused)?;
    if !metadata.file_type().is_file() {
        return Err(IdentityError::Other(
            "cannot open files_home descendant: project.json is not a regular file".to_owned(),
        ));
    }
    let mut bytes = Vec::new();
    Ok(Some(match file.read_to_end(&mut bytes) {
        Ok(_) => serde_json::from_slice(&bytes).map_err(|error| error.to_string()),
        Err(error) => Err(error.to_string()),
    }))
}

/// Unreachable on native Windows, where `require_files_home` refuses first.
#[cfg(not(unix))]
fn read_marker(_files_home: &Path) -> Result<MarkerRead, IdentityError> {
    Err(unsupported())
}

/// Python's `require_files_home` check: files_home is a directory and not a symlink.
#[cfg(unix)]
fn require_files_home(files_home: &Path) -> Result<(), IdentityError> {
    match fs::symlink_metadata(files_home) {
        Ok(metadata) if metadata.is_dir() => Ok(()),
        _ => Err(IdentityError::Other(format!(
            "files_home is missing or not a directory: {}",
            files_home.display()
        ))),
    }
}

/// Python refuses files_home descendant I/O on native Windows (`require_files_home`), with the
/// text of [`crate::files_home::FilesHomeError::Unsupported`].
#[cfg(not(unix))]
fn unsupported() -> IdentityError {
    IdentityError::Other(crate::files_home::FilesHomeError::Unsupported.to_string())
}

/// Python's `require_files_home` on native Windows: a refusal.
#[cfg(not(unix))]
fn require_files_home(_files_home: &Path) -> Result<(), IdentityError> {
    Err(unsupported())
}

/// Python's `publish_files_home_descendant` on native Windows: the same refusal, so nothing is
/// written below files_home.
#[cfg(not(unix))]
fn publish_marker(_files_home: &Path, _content: &[u8]) -> Result<(), IdentityError> {
    Err(unsupported())
}

/// Python's `publish_files_home_descendant`. files_home, `_personal` and `.gobby` are each opened
/// with `O_DIRECTORY | O_NOFOLLOW`, the two descendants by `openat` on the descriptor held for
/// their parent and created 0700 by `mkdirat` when absent, so a symlink at any component is
/// refused and never followed. A fresh 0600 temp file is then created in `.gobby` the same way,
/// written and fsynced, renamed over `project.json` by `renameat`, and the directory fsynced.
#[cfg(unix)]
fn publish_marker(files_home: &Path, content: &[u8]) -> Result<(), IdentityError> {
    let root = open_files_home(files_home)?;
    let personal = open_or_create_directory(&root, PERSONAL_PROJECT_NAME)?;
    let directory = open_or_create_directory(&personal, ".gobby")?;
    durable_replace_at(&directory, "project.json", content)
}

/// files_home itself, opened without following a symlink.
#[cfg(unix)]
fn open_files_home(files_home: &Path) -> Result<std::os::fd::OwnedFd, IdentityError> {
    use std::os::unix::ffi::OsStrExt as _;

    c_name(files_home.as_os_str().as_bytes())
        .and_then(|path| open_at(libc::AT_FDCWD, &path, DIRECTORY_FLAGS, 0))
        .map_err(|error| IdentityError::Other(format!("cannot open files_home: {error}")))
}

/// Sets an existing `_personal` to 0700 without following a symlink. It is looked up below the
/// descriptor held for files_home, and one that is a symlink or not a directory is refused before
/// anything is changed or read through it; the chmod itself does not follow a symlink either, so
/// one swapped in after the lookup is not followed. Python chmods the path, which follows a
/// symlink to its target; that is not ported. A `_personal` the owner cannot read is still
/// repaired, as Python repairs it. An absent `_personal` is left for the publish to create, and a
/// failed chmod is only a debug line on `notices`, as Python logs it.
#[cfg(unix)]
fn restrict_personal_directory(
    files_home: &Path,
    personal_dir: &Path,
    notices: &mut Vec<IdentityNotice>,
) -> Result<(), IdentityError> {
    use std::os::fd::AsRawFd as _;

    let root = open_files_home(files_home)?;
    let refused = |error: std::io::Error| {
        IdentityError::Other(format!("cannot open files_home descendant: {error}"))
    };
    let name = c_name(PERSONAL_PROJECT_NAME.as_bytes()).map_err(refused)?;
    let status = match crate::files_home::sys::stat_at(root.as_raw_fd(), &name) {
        Ok(status) => status,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(refused(error)),
    };
    let kind = crate::files_home::sys::kind(&status);
    if kind != libc::S_IFDIR {
        let code = if kind == libc::S_IFLNK {
            libc::ELOOP
        } else {
            libc::ENOTDIR
        };
        return Err(refused(std::io::Error::from_raw_os_error(code)));
    }
    // SAFETY: as for `fstatat` above.
    let changed = unsafe {
        libc::fchmodat(
            root.as_raw_fd(),
            name.as_ptr(),
            0o700,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if changed != 0 {
        let error = std::io::Error::last_os_error();
        let shown = personal_dir.display();
        notices.push(IdentityNotice::new(
            NoticeLevel::Debug,
            format!("Failed to chmod personal project path {shown}: {error}"),
        ));
    }
    Ok(())
}

/// Python's `_open_descendant_dir` for one component: opened no-follow below `parent`, and
/// created 0700 first when it is absent.
#[cfg(unix)]
fn open_or_create_directory(
    parent: &std::os::fd::OwnedFd,
    name: &str,
) -> Result<std::os::fd::OwnedFd, IdentityError> {
    use std::os::fd::AsRawFd as _;

    let refused = |error: std::io::Error| {
        IdentityError::Other(format!("cannot open files_home descendant: {error}"))
    };
    let name = c_name(name.as_bytes()).map_err(refused)?;
    crate::files_home::sys::open_or_create_directory(parent.as_raw_fd(), &name).map_err(refused)
}

/// Python's `_durable_replace_at`: a fresh temp file in `directory`, fsynced and renamed over
/// `name`, then the directory fsynced. The temp file is removed when any step fails.
#[cfg(unix)]
fn durable_replace_at(
    directory: &std::os::fd::OwnedFd,
    name: &str,
    content: &[u8],
) -> Result<(), IdentityError> {
    crate::files_home::sys::durable_replace_at(directory, name, content).map_err(|error| {
        IdentityError::Other(format!("cannot publish files_home descendant: {error}"))
    })
}

fn is_valid_personal_identity(data: &serde_json::Value) -> bool {
    let text = |key: &str| data.get(key).and_then(serde_json::Value::as_str);
    text("id") == Some(PERSONAL_PROJECT_ID)
        && text("name") == Some(PERSONAL_PROJECT_NAME)
        && text("created_at").is_some_and(is_iso_datetime)
}

/// Whether `value` reads as an aware datetime of the shape Python's `isoformat()` writes,
/// `YYYY-MM-DDTHH:MM:SS[.ffffff]±HH:MM`, every field in range. Python's `fromisoformat` reads
/// more shapes; a marker in one of them is rewritten, which Python's own writer never leaves.
fn is_iso_datetime(value: &str) -> bool {
    let shape = |template: &str| {
        value.len() == template.len()
            && value
                .bytes()
                .zip(template.bytes())
                .all(|(byte, slot)| match slot {
                    b'd' => byte.is_ascii_digit(),
                    b'+' => byte == b'+' || byte == b'-',
                    _ => byte == slot,
                })
    };
    if !shape("dddd-dd-ddTdd:dd:dd+dd:dd") && !shape("dddd-dd-ddTdd:dd:dd.dddddd+dd:dd") {
        return false;
    }
    let field = |range: std::ops::Range<usize>| value[range].parse::<u32>().unwrap_or(u32::MAX);
    let offset = value.len() - 6;
    let (year, month, day) = (field(0..4), field(5..7), field(8..10));
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days = match month {
        2 if leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    year >= 1
        && (1..=12).contains(&month)
        && (1..=days).contains(&day)
        && field(11..13) <= 23
        && field(14..16) <= 59
        && field(17..19) <= 59
        && field(offset + 1..offset + 3) <= 23
        && field(offset + 4..offset + 6) <= 59
}
