use std::ffi::{OsStr, OsString};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::Duration;

use tokio::process::Command;

use super::Backend;

pub(super) enum ManagerRoute {
    Launchd,
    Systemd { directory: PathBuf, uid: u32 },
}

impl ManagerRoute {
    pub(super) fn admit(backend: Backend) -> io::Result<Self> {
        Self::admit_with_env(backend, |name| std::env::var_os(name))
    }

    pub(super) fn admit_with_env(
        backend: Backend,
        getenv: impl Fn(&str) -> Option<OsString>,
    ) -> io::Result<Self> {
        if matches!(backend, Backend::Launchd) {
            return Ok(Self::Launchd);
        }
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
        Ok(Self::Systemd { directory, uid })
    }

    pub(super) fn verify(&self) -> io::Result<()> {
        if let Self::Systemd { directory, uid } = self {
            check_runtime_directory(directory, *uid)?;
        }
        Ok(())
    }

    pub(super) fn configure(&self, command: &mut Command) -> io::Result<()> {
        self.verify()?;
        command.env_clear().env("LC_ALL", "C");
        if let Self::Systemd { directory, .. } = self {
            command.env("XDG_RUNTIME_DIR", directory);
        }
        Ok(())
    }

    pub(super) async fn output(&self, program: &Path, args: &[&OsStr]) -> io::Result<Output> {
        let mut command = Command::new(program);
        self.configure(&mut command)?;
        command.args(args).stdin(Stdio::null()).kill_on_drop(true);
        tokio::time::timeout(Duration::from_secs(15), command.output())
            .await
            .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))?
    }
}

pub(super) fn systemd_runtime_dir(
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

pub(super) fn check_runtime_directory(path: &Path, uid: u32) -> io::Result<()> {
    if std::fs::symlink_metadata(path)
        .is_ok_and(|info| info.is_dir() && info.uid() == uid && info.mode() & 0o7777 == 0o700)
    {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!(
            "Could not verify a private systemd runtime directory at {}.",
            path.display()
        ),
    ))
}
