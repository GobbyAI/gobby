use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};

pub(super) fn systemd_runtime_dir(
    _uid: u32,
    _getenv: impl Fn(&str) -> Option<OsString>,
) -> io::Result<PathBuf> {
    Err(io::ErrorKind::Unsupported.into())
}

pub(super) fn check_runtime_directory(_path: &Path, _uid: u32) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}
