//! `gobby service`: the launchd or systemd unit that keeps the daemon running.

use super::operator::OperatorOutput;
use super::operator_dispatch::{not_ported, OperatorContext};

pub async fn run(_arguments: &[String], _context: &OperatorContext) -> OperatorOutput {
    not_ported("service")
}

#[cfg(all(test, unix))]
use std::ffi::OsStr;
#[cfg(all(test, unix))]
use std::io;
#[cfg(all(test, unix))]
use std::path::{Path, PathBuf};
#[cfg(all(test, unix))]
use std::process::Output;

#[cfg(all(test, unix))]
mod tests;
#[cfg(all(test, unix))]
mod unit_text;

#[cfg(all(test, unix))]
#[derive(Clone, Copy)]
enum Backend {
    Launchd,
    Systemd,
}

#[cfg(all(test, unix))]
struct ServicePaths {
    home: PathBuf,
    config_home: Option<PathBuf>,
    gobby_home: PathBuf,
}

#[cfg(all(test, unix))]
impl ServicePaths {
    fn unit(&self, _backend: Backend) -> PathBuf {
        self.config_home
            .as_deref()
            .unwrap_or(&self.home)
            .join("unit")
    }

    fn pid_file(&self) -> PathBuf {
        self.gobby_home.join("gobby.pid")
    }
}

#[cfg(all(test, unix))]
fn run_with(
    _arguments: &[String],
    _context: &OperatorContext,
    _paths: &ServicePaths,
    _backend: Backend,
    _manager: impl FnMut(&Path, &[&OsStr]) -> io::Result<Output>,
) -> OperatorOutput {
    not_ported("service")
}
