use std::ffi::{c_int, c_void};
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd};
use std::ptr;

// Values from the macOS SDK's sys/acl.h.
const ACL_TYPE_EXTENDED: c_int = 0x0000_0100;
const ACL_FIRST_ENTRY: c_int = 0;
const ACL_NEXT_ENTRY: c_int = -1;
const ACL_EXTENDED_ALLOW: c_int = 1;
const ACL_EXTENDED_DENY: c_int = 2;
const WRITE_PERMS: [c_int; 8] = [
    1 << 2,  // ACL_WRITE_DATA / ACL_ADD_FILE
    1 << 4,  // ACL_DELETE
    1 << 5,  // ACL_APPEND_DATA / ACL_ADD_SUBDIRECTORY
    1 << 6,  // ACL_DELETE_CHILD
    1 << 8,  // ACL_WRITE_ATTRIBUTES
    1 << 10, // ACL_WRITE_EXTATTRIBUTES
    1 << 12, // ACL_WRITE_SECURITY
    1 << 13, // ACL_CHANGE_OWNER
];

unsafe extern "C" {
    fn acl_get_fd_np(fd: c_int, acl_type: c_int) -> *mut c_void;
    fn acl_get_entry(acl: *mut c_void, entry_id: c_int, entry: *mut *mut c_void) -> c_int;
    fn acl_get_tag_type(entry: *mut c_void, tag: *mut c_int) -> c_int;
    fn acl_get_permset(entry: *mut c_void, permset: *mut *mut c_void) -> c_int;
    fn acl_get_perm_np(permset: *mut c_void, perm: c_int) -> c_int;
    fn acl_free(object: *mut c_void) -> c_int;
}

struct Acl(*mut c_void);

impl Drop for Acl {
    fn drop(&mut self) {
        // SAFETY: `self.0` came from acl_get_fd_np and is released only here.
        unsafe { acl_free(self.0) };
    }
}

pub(super) fn grants_access(fd: BorrowedFd<'_>, writes_only: bool) -> io::Result<bool> {
    // SAFETY: the borrowed descriptor stays open for the duration of the call.
    let raw = unsafe { acl_get_fd_np(fd.as_raw_fd(), ACL_TYPE_EXTENDED) };
    if raw.is_null() {
        let error = io::Error::last_os_error();
        // Darwin reports ENOENT when the open object has no extended ACL.
        return match error.raw_os_error() {
            Some(libc::ENOENT) => Ok(false),
            _ => Err(error),
        };
    }
    let acl = Acl(raw);
    let mut entry_id = ACL_FIRST_ENTRY;
    loop {
        let mut entry = ptr::null_mut();
        // SAFETY: `acl.0` is a live ACL and `entry` is writable storage for one entry.
        if unsafe { acl_get_entry(acl.0, entry_id, &mut entry) } != 0 {
            let error = io::Error::last_os_error();
            // Darwin ends the entry list with EINVAL.
            return match error.raw_os_error() {
                Some(libc::EINVAL) => Ok(false),
                _ => Err(error),
            };
        }
        entry_id = ACL_NEXT_ENTRY;
        if entry.is_null() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        if entry_grants_access(entry, writes_only)? {
            return Ok(true);
        }
    }
}

fn entry_grants_access(entry: *mut c_void, writes_only: bool) -> io::Result<bool> {
    let mut tag = 0;
    // SAFETY: `entry` belongs to the live ACL and `tag` is writable storage.
    if unsafe { acl_get_tag_type(entry, &mut tag) } != 0 {
        return Err(io::Error::last_os_error());
    }
    match tag {
        ACL_EXTENDED_DENY => return Ok(false),
        ACL_EXTENDED_ALLOW if !writes_only => return Ok(true),
        ACL_EXTENDED_ALLOW => {}
        _ => return Err(io::ErrorKind::PermissionDenied.into()),
    }
    let mut permset = ptr::null_mut();
    // SAFETY: `permset` is writable storage and remains borrowed from the live ACL entry.
    if unsafe { acl_get_permset(entry, &mut permset) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if permset.is_null() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    for perm in WRITE_PERMS {
        // SAFETY: `permset` belongs to the live ACL entry.
        match unsafe { acl_get_perm_np(permset, perm) } {
            0 => {}
            1 => return Ok(true),
            _ => return Err(io::Error::last_os_error()),
        }
    }
    Ok(false)
}
