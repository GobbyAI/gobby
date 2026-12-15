//! Check writer authority on the held metadata directory.

use std::fs::File;
use std::io;
use std::mem::{offset_of, size_of};
use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};
use std::ptr;

use windows_sys::Win32::Foundation::{
    ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, GENERIC_ALL, GENERIC_WRITE, LocalFree,
};
use windows_sys::Win32::Security::Authorization::{GetSecurityInfo, SE_FILE_OBJECT};
use windows_sys::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, DACL_SECURITY_INFORMATION, EqualSid, GetAce,
    GetTokenInformation, INHERIT_ONLY_ACE, IsValidAcl, IsValidSid, IsWellKnownSid,
    OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SID, TOKEN_QUERY, TOKEN_USER,
    TokenUser, WinBuiltinAdministratorsSid, WinCreatorOwnerRightsSid, WinLocalSystemSid,
};
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_ADD_FILE, FILE_ADD_SUBDIRECTORY, FILE_DELETE_CHILD, FILE_WRITE_ATTRIBUTES,
    FILE_WRITE_EA, WRITE_DAC, WRITE_OWNER,
};
use windows_sys::Win32::System::SystemServices::{ACCESS_ALLOWED_ACE_TYPE, ACCESS_DENIED_ACE_TYPE};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

const MUTATE: u32 = GENERIC_ALL
    | GENERIC_WRITE
    | DELETE
    | FILE_ADD_FILE
    | FILE_ADD_SUBDIRECTORY
    | FILE_DELETE_CHILD
    | FILE_WRITE_ATTRIBUTES
    | FILE_WRITE_EA
    | WRITE_DAC
    | WRITE_OWNER;

struct SecurityDescriptor(PSECURITY_DESCRIPTOR);

impl Drop for SecurityDescriptor {
    fn drop(&mut self) {
        // SAFETY: GetSecurityInfo returned this allocation for the caller to free.
        unsafe { LocalFree(self.0) };
    }
}

pub(super) fn require_private_writer(directory: &File) -> io::Result<()> {
    let mut descriptor = ptr::null_mut();
    let mut owner = ptr::null_mut();
    let mut dacl = ptr::null_mut();
    // SAFETY: the handle and writable out-parameters are valid throughout the call.
    let status = unsafe {
        GetSecurityInfo(
            directory.as_raw_handle(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            ptr::null_mut(),
            &mut dacl,
            ptr::null_mut(),
            &mut descriptor,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    let _descriptor = SecurityDescriptor(descriptor);
    let process_user = process_user()?;
    // SAFETY: the buffer holds TOKEN_USER and owns the SID returned inside it.
    let user_sid = unsafe { (*process_user.as_ptr().cast::<TOKEN_USER>()).User.Sid };
    // SAFETY: the nonnull owner/DACL live in the returned descriptor, and user_sid
    // remains valid while process_user is in scope.
    if owner.is_null()
        || dacl.is_null()
        || unsafe { EqualSid(owner, user_sid) == 0 || IsValidAcl(dacl) == 0 }
    {
        return Err(untrusted_directory());
    }

    // SAFETY: dacl has been validated and remains live via _descriptor.
    let count = unsafe { (*dacl).AceCount };
    for index in 0..u32::from(count) {
        check_ace(dacl, index, owner)?;
    }
    Ok(())
}

fn process_user() -> io::Result<Vec<usize>> {
    let mut raw_token = ptr::null_mut();
    // SAFETY: this call borrows the current-process pseudohandle and fills raw_token.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw_token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: OpenProcessToken succeeded and returned an owned handle.
    let token = unsafe { OwnedHandle::from_raw_handle(raw_token) };
    let mut size = 0;
    // SAFETY: a null buffer with length zero queries the required size.
    unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            ptr::null_mut(),
            0,
            &mut size,
        )
    };
    let error = io::Error::last_os_error();
    if error.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32)
        || (size as usize) < size_of::<TOKEN_USER>()
    {
        return Err(error);
    }
    let mut buffer = vec![0usize; (size as usize).div_ceil(size_of::<usize>())];
    let mut written = 0;
    // SAFETY: buffer has the size requested by Windows and TOKEN_USER alignment.
    let ok = unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            buffer.as_mut_ptr().cast(),
            size,
            &mut written,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(buffer)
}

fn check_ace(dacl: *const ACL, index: u32, owner: PSID) -> io::Result<()> {
    let mut ace = ptr::null_mut();
    // SAFETY: the caller keeps the validated ACL alive for this call.
    if unsafe { GetAce(dacl, index, &mut ace) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a successful GetAce returns an aligned entry with an ACE_HEADER.
    let header = unsafe { &*ace.cast::<ACE_HEADER>() };
    if u32::from(header.AceFlags) & INHERIT_ONLY_ACE != 0
        || u32::from(header.AceType) == ACCESS_DENIED_ACE_TYPE
    {
        return Ok(());
    }
    let sid_offset = offset_of!(ACCESS_ALLOWED_ACE, SidStart);
    let sid_header = offset_of!(SID, SubAuthority);
    let ace_size = usize::from(header.AceSize);
    if u32::from(header.AceType) != ACCESS_ALLOWED_ACE_TYPE || ace_size < sid_offset + sid_header {
        return Err(untrusted_directory());
    }
    let entry = ace.cast::<ACCESS_ALLOWED_ACE>();
    // SAFETY: the validated ACE type and length establish the aligned mask field.
    if unsafe { (&raw const (*entry).Mask).read() } & MUTATE == 0 {
        return Ok(());
    }
    let sid = entry.cast::<u8>().wrapping_add(sid_offset).cast::<SID>();
    // SAFETY: the SID header is in the validated ACE buffer.
    let authorities = usize::from(unsafe { (&raw const (*sid).SubAuthorityCount).read() });
    if ace_size < sid_offset + sid_header + authorities * size_of::<u32>() {
        return Err(untrusted_directory());
    }
    let sid = sid.cast();
    // SAFETY: sid is bounded by the ACE and owner is kept alive by the caller.
    if unsafe {
        IsValidSid(sid) != 0
            && (EqualSid(sid, owner) != 0
                || IsWellKnownSid(sid, WinCreatorOwnerRightsSid) != 0
                || IsWellKnownSid(sid, WinLocalSystemSid) != 0
                || IsWellKnownSid(sid, WinBuiltinAdministratorsSid) != 0)
    } {
        return Ok(());
    }
    Err(untrusted_directory())
}

fn untrusted_directory() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "project metadata directory grants untrusted write authority or is not owned by this user",
    )
}
