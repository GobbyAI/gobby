//! Check writer authority on the held metadata directory.

use std::fs::File;
use std::io;
use std::mem::{offset_of, size_of};
use std::os::windows::io::AsRawHandle as _;
use std::ptr;

use windows_sys::Win32::Foundation::{ERROR_SUCCESS, GENERIC_ALL, GENERIC_WRITE};
use windows_sys::Win32::Security::Authorization::{GetSecurityInfo, SE_FILE_OBJECT};
use windows_sys::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, DACL_SECURITY_INFORMATION, EqualSid, GetAce,
    INHERIT_ONLY_ACE, IsValidAcl, IsValidSid, IsWellKnownSid, OWNER_SECURITY_INFORMATION, PSID,
    SID, TOKEN_USER, WinBuiltinAdministratorsSid, WinCreatorOwnerRightsSid, WinLocalSystemSid,
};
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_ADD_FILE, FILE_ADD_SUBDIRECTORY, FILE_DELETE_CHILD, FILE_WRITE_ATTRIBUTES,
    FILE_WRITE_EA, WRITE_DAC, WRITE_OWNER,
};
use windows_sys::Win32::System::SystemServices::{ACCESS_ALLOWED_ACE_TYPE, ACCESS_DENIED_ACE_TYPE};

use crate::windows_security::{SecurityDescriptor, process_user};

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
