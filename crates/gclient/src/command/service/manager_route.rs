use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::Duration;

use gobby_core::service_manager::{check_runtime_directory, local_systemd_runtime};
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
        let (directory, uid) = local_systemd_runtime(getenv)?;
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
