//! Fixed local service-manager routes shared by the operator and daemon.

use std::ffi::{OsStr, OsString};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

pub const LAUNCHCTL: &str = "/bin/launchctl";
pub const SYSTEMCTL: &str = "/usr/bin/systemctl";
pub const SYSTEMD_UNIT: &str = "gobby-daemon.service";

pub fn launchd_domain() -> String {
    // SAFETY: getuid takes no arguments and has no caller preconditions.
    format!("gui/{}", unsafe { libc::getuid() })
}

pub fn launchd_target() -> String {
    format!("{}/com.gobby.daemon", launchd_domain())
}

pub fn local_systemd_runtime(
    getenv: impl Fn(&str) -> Option<OsString>,
) -> io::Result<(PathBuf, u32)> {
    // SAFETY: These libc functions take no arguments and read process credentials.
    let (uid, effective_uid) = unsafe { (libc::getuid(), libc::geteuid()) };
    if uid != effective_uid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "The systemd user manager requires matching real and effective user IDs.",
        ));
    }
    let directory = systemd_runtime_dir(uid, getenv)?;
    check_runtime_directory(&directory, uid)?;
    Ok((directory, uid))
}

pub fn systemd_runtime_dir(
    uid: u32,
    getenv: impl Fn(&str) -> Option<OsString>,
) -> io::Result<PathBuf> {
    let directory = format!("/run/user/{uid}");
    let standard_bus = format!("unix:path={directory}/bus");
    for (name, allowed) in [
        ("XDG_RUNTIME_DIR", Some(directory.as_str())),
        ("DBUS_SESSION_BUS_ADDRESS", Some(standard_bus.as_str())),
        ("SYSTEMCTL_FORCE_BUS", None),
    ] {
        if getenv(name).is_some_and(|value| allowed.map(OsStr::new) != Some(value.as_os_str())) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("To use the local systemd user manager, unset {name} and retry."),
            ));
        }
    }
    Ok(directory.into())
}

pub fn check_runtime_directory(path: &Path, uid: u32) -> io::Result<()> {
    if std::fs::symlink_metadata(path)
        .is_ok_and(|info| info.is_dir() && info.uid() == uid && info.mode() & 0o7777 == 0o700)
    {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!(
            "Could not verify a private systemd runtime directory at {}.",
            path.display(),
        ),
    ))
}
