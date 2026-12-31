//! Admit the unit and log paths before the user manager opens them.

use std::ffi::OsStr;
use std::io;
use std::path::Path;

use crate::node_setup::operator_paths::OperatorDirectory;

pub(super) fn replace_definition(
    unit_path: &Path,
    contents: &[u8],
    log_dir: Option<&Path>,
) -> io::Result<()> {
    let parent = unit_path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let name = unit_path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
    let unit_dir = OperatorDirectory::create(parent)?;
    let log_dir = log_dir.map(OperatorDirectory::create).transpose()?;
    if let Some(directory) = &log_dir {
        directory.open_file(OsStr::new("node.log"), false)?;
    }
    unit_dir.replace(name, contents, 0o644)?;
    if let Some(directory) = &log_dir {
        directory.verify()?;
    }
    Ok(())
}
