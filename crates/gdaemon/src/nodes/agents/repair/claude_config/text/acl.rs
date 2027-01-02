use std::fs::File;
use std::io;

#[cfg(target_os = "macos")]
pub(super) fn acl_may_grant_write(file: &File) -> io::Result<bool> {
    use std::os::fd::AsFd;

    gobby_core::held_directory::acl_allows_write(file.as_fd())
}

#[cfg(target_os = "macos")]
pub(super) use gobby_core::held_directory::has_extended_acl;

#[cfg(not(target_os = "macos"))]
pub(super) use has_extended_acl as acl_may_grant_write;

#[cfg(target_os = "linux")]
pub(super) fn has_extended_acl(file: &File) -> io::Result<bool> {
    use rustix::{fs, io::Errno};

    for name in ["system.posix_acl_access", "system.nfs4_acl"] {
        let mut buffer = [0_u8; 1];
        match fs::fgetxattr(file, name, &mut buffer[..]) {
            Ok(_) | Err(Errno::RANGE) => return Ok(true),
            Err(Errno::NODATA | Errno::NOTSUP) => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(false)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(super) fn has_extended_acl(_file: &File) -> io::Result<bool> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "config access control inspection is unavailable on this platform",
    ))
}
