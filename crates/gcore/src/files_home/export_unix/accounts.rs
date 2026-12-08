//! Reentrant passwd and group lookups for the export walk and the home resolver.

use std::ffi::{CStr, CString};

/// The buffer size to start with when `sysconf` gives none.
const START: usize = 1024;

/// Runs a reentrant lookup with a growing buffer: `call` returns the error number, and `ERANGE`
/// retries with twice the buffer. Any other error, a size that overflows, or an allocation that
/// fails finds nothing.
fn with_buffer<T>(
    hint: libc::c_int,
    mut call: impl FnMut(&mut [libc::c_char]) -> Result<Option<T>, libc::c_int>,
) -> Option<T> {
    // SAFETY: sysconf has no memory-safety preconditions.
    let suggested = unsafe { libc::sysconf(hint) };
    let mut size = usize::try_from(suggested)
        .ok()
        .filter(|size| *size > 0)
        .unwrap_or(START);
    loop {
        let mut buffer: Vec<libc::c_char> = Vec::new();
        buffer.try_reserve_exact(size).ok()?;
        buffer.resize(size, 0);
        match call(&mut buffer) {
            Ok(found) => return found,
            Err(libc::ERANGE) => size = size.checked_mul(2)?,
            Err(_) => return None,
        }
    }
}

/// Copies a NUL-terminated string out of the lookup buffer.
fn owned(pointer: *const libc::c_char) -> Option<Vec<u8>> {
    if pointer.is_null() {
        return None;
    }
    // SAFETY: the lookup set `pointer` to a NUL-terminated string inside the live buffer.
    Some(unsafe { CStr::from_ptr(pointer) }.to_bytes().to_vec())
}

/// Which passwd entry to read.
enum User<'a> {
    Uid(libc::uid_t),
    Name(&'a CStr),
}

/// Reads one passwd entry and maps it while its buffer is alive.
fn passwd<T>(user: User<'_>, map: impl Fn(&libc::passwd) -> Option<T>) -> Option<T> {
    with_buffer(libc::_SC_GETPW_R_SIZE_MAX, |buffer| {
        // SAFETY: an all-zero passwd is a valid value for the lookup to overwrite.
        let mut entry: libc::passwd = unsafe { std::mem::zeroed() };
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        // SAFETY: `entry`, `buffer` and `result` are valid for writes for the call's duration,
        // and the length passed is the buffer's own; a name is NUL-terminated.
        let code = unsafe {
            match user {
                User::Uid(uid) => libc::getpwuid_r(
                    uid,
                    &mut entry,
                    buffer.as_mut_ptr(),
                    buffer.len(),
                    &mut result,
                ),
                User::Name(name) => libc::getpwnam_r(
                    name.as_ptr(),
                    &mut entry,
                    buffer.as_mut_ptr(),
                    buffer.len(),
                    &mut result,
                ),
            }
        };
        match code {
            0 if result.is_null() => Ok(None),
            0 => Ok(map(&entry)),
            code => Err(code),
        }
    })
}

/// The name and primary gid of the account `uid` runs as.
pub(super) fn passwd_by_uid(uid: libc::uid_t) -> Option<(Vec<u8>, libc::gid_t)> {
    passwd(User::Uid(uid), |entry| {
        owned(entry.pw_name).map(|name| (name, entry.pw_gid))
    })
}

/// The home directory of the real uid's account (`None`) or of the named account.
pub(super) fn home(name: Option<&[u8]>) -> Option<Vec<u8>> {
    let read = |entry: &libc::passwd| owned(entry.pw_dir);
    match name {
        // SAFETY: getuid has no memory-safety preconditions.
        None => passwd(User::Uid(unsafe { libc::getuid() }), read),
        Some(name) => {
            let name = CString::new(name).ok()?;
            passwd(User::Name(&name), read)
        }
    }
}

/// The group entry of `gid`.
pub(super) fn group_by_gid(gid: libc::gid_t) -> Option<super::GroupEntry> {
    with_buffer(libc::_SC_GETGR_R_SIZE_MAX, |buffer| {
        // SAFETY: an all-zero group is a valid value for the lookup to overwrite.
        let mut entry: libc::group = unsafe { std::mem::zeroed() };
        let mut result: *mut libc::group = std::ptr::null_mut();
        // SAFETY: `entry`, `buffer` and `result` are valid for writes for the call's duration,
        // and the length passed is the buffer's own.
        let code = unsafe {
            libc::getgrgid_r(
                gid,
                &mut entry,
                buffer.as_mut_ptr(),
                buffer.len(),
                &mut result,
            )
        };
        match code {
            0 if result.is_null() => Ok(None),
            0 => Ok(read_group(&entry)),
            code => Err(code),
        }
    })
}

/// Copies a group entry, members included, out of its lookup buffer.
fn read_group(entry: &libc::group) -> Option<super::GroupEntry> {
    let mut members = Vec::new();
    let mut cursor = entry.gr_mem;
    if !cursor.is_null() {
        loop {
            // SAFETY: `gr_mem` is a NULL-terminated array of string pointers inside the live
            // buffer, and `cursor` has not passed its terminator.
            let member = unsafe { *cursor };
            if member.is_null() {
                break;
            }
            members.push(owned(member)?);
            // SAFETY: the element at `cursor` was not the terminator, so the next one exists.
            cursor = unsafe { cursor.add(1) };
        }
    }
    Some(super::GroupEntry {
        gid: entry.gr_gid,
        name: owned(entry.gr_name)?,
        members,
    })
}
