use std::fs::File;
use std::io;

#[cfg(target_os = "macos")]
pub(super) fn has_extended_acl(file: &File) -> io::Result<bool> {
    use std::os::fd::AsRawFd;
    use std::ptr;

    const ACL_TYPE_EXTENDED: libc::c_int = 0x100;
    const ACL_FIRST_ENTRY: libc::c_int = 0;

    unsafe extern "C" {
        fn acl_get_fd_np(fd: libc::c_int, kind: libc::c_int) -> *mut libc::c_void;
        fn acl_get_entry(
            acl: *mut libc::c_void,
            id: libc::c_int,
            entry: *mut *mut libc::c_void,
        ) -> libc::c_int;
        fn acl_free(acl: *mut libc::c_void) -> libc::c_int;
    }

    // SAFETY: The file keeps the descriptor valid throughout the call.
    let acl = unsafe { acl_get_fd_np(file.as_raw_fd(), ACL_TYPE_EXTENDED) };
    if acl.is_null() {
        let error = io::Error::last_os_error();
        return match error.raw_os_error() {
            Some(libc::ENOENT | libc::ENOATTR) => Ok(false),
            _ => Err(error),
        };
    }

    let mut entry = ptr::null_mut();
    // SAFETY: The ACL is owned and live. The output pointer is valid for one write.
    let result = unsafe { acl_get_entry(acl, ACL_FIRST_ENTRY, &mut entry) };
    let error = (result != 0).then(io::Error::last_os_error);
    // SAFETY: acl_get_fd_np returned this allocation, and no entry pointer escapes.
    unsafe { acl_free(acl) };
    match error {
        None => Ok(true),
        // With a valid ACL and ACL_FIRST_ENTRY, these errors indicate an empty ACL.
        Some(error) if matches!(error.raw_os_error(), Some(libc::EINVAL | libc::ENOENT)) => {
            Ok(false)
        }
        Some(error) => Err(error),
    }
}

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
