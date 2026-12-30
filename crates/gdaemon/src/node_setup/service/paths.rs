//! Validate the paths that the node installer and OS user manager will open.

use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

use gobby_core::durable_file::durable_replace;

pub(super) fn replace_definition(
    unit_path: &Path,
    contents: &[u8],
    log_dir: Option<&Path>,
) -> io::Result<()> {
    // SAFETY: geteuid takes no arguments and reads the process credentials.
    let uid = unsafe { libc::geteuid() };
    let parent = unit_path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    prepare_directory(parent, uid)?;
    if let Some(log_dir) = log_dir {
        prepare_directory(log_dir, uid)?;
        check_existing_file(&log_dir.join("node.log"), uid)?;
    }
    check_existing_file(unit_path, uid)?;
    durable_replace(unit_path, contents, 0o644)
}

fn prepare_directory(path: &Path, uid: u32) -> io::Result<()> {
    let mut components = path.components().peekable();
    if components.next() != Some(Component::RootDir) || components.peek().is_none() {
        return Err(protected_path_required(path));
    }

    let mut current = PathBuf::from("/");
    while let Some(component) = components.next() {
        let Component::Normal(name) = component else {
            return Err(protected_path_required(path));
        };
        current.push(name);
        let metadata = match fs::symlink_metadata(&current) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // The parent has already been admitted. A concurrent creation
                // still has to pass all the checks below.
                match fs::create_dir(&current) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(error),
                }
                fs::symlink_metadata(&current)?
            }
            result => result?,
        };
        let user_directory = metadata.uid() == uid;
        let final_directory = components.peek().is_none();
        let protected_ancestor = metadata.mode() & 0o022 == 0 || metadata.mode() & 0o1000 != 0;
        if !metadata.is_dir()
            || (!user_directory && metadata.uid() != 0)
            || !protected_ancestor
            || (final_directory && (!user_directory || metadata.mode() & 0o022 != 0))
        {
            return Err(protected_path_required(&current));
        }
    }
    Ok(())
}

fn check_existing_file(path: &Path, uid: u32) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata)
            if metadata.is_file()
                && metadata.uid() == uid
                && metadata.nlink() == 1
                && metadata.mode() & 0o022 == 0 =>
        {
            Ok(())
        }
        Ok(_) => Err(protected_path_required(path)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn protected_path_required(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!(
            "node service path requires secure ownership and permissions: {}",
            path.display()
        ),
    )
}
