//! Starting a child in a directory that is held open, whatever its name leads to by then.

use std::fs::{self, File, OpenOptions};
use std::io;
#[cfg(target_os = "macos")]
use std::os::fd::{AsFd, BorrowedFd};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;

#[cfg(target_os = "macos")]
mod acl;

/// Open the directory itself. Refuse a final symlink or a non-directory.
pub fn open(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
}

/// Check that a registered path still names the held directory.
pub fn still_names(path: &Path, directory: &File) -> bool {
    let Ok(opened) = directory.metadata() else {
        return false;
    };
    fs::symlink_metadata(path).is_ok_and(|named| {
        opened.is_dir()
            && named.is_dir()
            && opened.dev() == named.dev()
            && opened.ino() == named.ino()
    })
}

/// Inspect the extended ACL on an already-open directory.
#[cfg(target_os = "macos")]
pub fn has_extended_acl(directory: &File) -> io::Result<bool> {
    crate::files_home::sys::has_extended_acl(directory.as_fd())
}

/// Check an open file or directory for any extended ACL allow entry.
#[cfg(target_os = "macos")]
pub fn acl_allows_access(fd: BorrowedFd<'_>) -> io::Result<bool> {
    acl::grants_access(fd, false)
}

/// Check an open directory for an ACL entry allowing mutation or removal.
#[cfg(target_os = "macos")]
pub fn acl_allows_write(fd: BorrowedFd<'_>) -> io::Result<bool> {
    acl::grants_access(fd, true)
}

/// Makes `command` start in `directory`. It overrides [`Command::current_dir`], and the command
/// keeps the descriptor open until it is dropped.
pub fn start_in(command: &mut Command, directory: OwnedFd) {
    // SAFETY: the closure runs only in the fork child before exec. It calls only `fchdir`, which is
    // async-signal-safe, on a descriptor it owns, and reading `errno` allocates nothing.
    unsafe {
        command.pre_exec(move || {
            if libc::fchdir(directory.as_raw_fd()) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[cfg(test)]
mod tests {
    use std::fs::{self, File};

    use super::*;

    #[test]
    fn a_child_starts_in_the_held_directory_after_its_name_is_taken() {
        let root = tempfile::tempdir().unwrap();
        let (name, moved) = (root.path().join("name"), root.path().join("moved"));
        fs::create_dir(&name).unwrap();
        fs::write(name.join("held"), "").unwrap();
        let held = File::open(&name).unwrap();
        fs::rename(&name, &moved).unwrap();
        fs::create_dir(&name).unwrap();
        fs::write(name.join("other"), "").unwrap();

        let mut command = Command::new("/bin/ls");
        command.current_dir(&name);
        start_in(&mut command, held.into());
        let output = command.output().unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stdout, b"held\n");
    }

    #[test]
    fn a_descriptor_that_is_no_directory_fails_the_spawn() {
        let file = tempfile::tempfile().unwrap();
        let mut command = Command::new("/bin/ls");
        start_in(&mut command, file.into());
        let error = command.output().unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::ENOTDIR));
    }
}
