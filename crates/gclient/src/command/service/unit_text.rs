use std::ffi::OsStr;
use std::io;
use std::path::Path;

use super::{Backend, ServicePaths};

pub(super) fn render(
    _backend: Backend,
    _paths: &ServicePaths,
    _daemon: &Path,
    _search_path: &OsStr,
) -> io::Result<String> {
    Ok(String::new())
}
