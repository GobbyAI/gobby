//! Writer authority for an existing local Windows cache object.

use std::io;
use std::mem::{offset_of, size_of};
use std::os::windows::io::AsRawHandle;
use std::ptr;

use windows_sys::Win32::Foundation::{GENERIC_ALL, GENERIC_WRITE};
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

use super::{process_user, security_info};

#[derive(Clone, Copy)]
pub(crate) enum CacheAuthority {
    Ancestor,
    OwnedCache,
}

const MUTATE_IDENTITY: u32 = GENERIC_ALL
    | GENERIC_WRITE
    | DELETE
    | FILE_DELETE_CHILD
    | FILE_WRITE_ATTRIBUTES
    | FILE_WRITE_EA
    | WRITE_DAC
    | WRITE_OWNER;

pub(crate) fn require_cache_authority(
    handle: &impl AsRawHandle,
    mode: CacheAuthority,
) -> io::Result<()> {
    let (_descriptor, owner, dacl) = security_info(
        handle,
        OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
    )?;
    let user = process_user()?;
    // SAFETY: process_user returns a TOKEN_USER buffer containing the SID for its lifetime.
    let user = unsafe { (*user.as_ptr().cast::<TOKEN_USER>()).User.Sid };
    // SAFETY: the descriptor owns the owner and ACL, which are checked before use.
    if owner.is_null()
        || dacl.is_null()
        || unsafe { IsValidSid(owner) == 0 || IsValidAcl(dacl) == 0 }
    {
        return Err(refused());
    }
    // SAFETY: both SIDs live for this call.
    if unsafe { EqualSid(owner, user) } == 0
        && !(matches!(mode, CacheAuthority::Ancestor) && privileged_sid(owner))
    {
        return Err(refused());
    }
    let mutate = match mode {
        CacheAuthority::Ancestor => MUTATE_IDENTITY,
        CacheAuthority::OwnedCache => MUTATE_IDENTITY | FILE_ADD_FILE | FILE_ADD_SUBDIRECTORY,
    };
    // SAFETY: the ACL was validated above and is held by the descriptor.
    for index in 0..u32::from(unsafe { (*dacl).AceCount }) {
        check_ace(dacl, index, user, mutate)?;
    }
    Ok(())
}

fn check_ace(dacl: *const ACL, index: u32, user: PSID, mutate: u32) -> io::Result<()> {
    let mut ace = ptr::null_mut();
    // SAFETY: the caller keeps a valid ACL alive and index is within its ACE count.
    if unsafe { GetAce(dacl, index, &mut ace) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: GetAce returned the aligned entry in the validated ACL.
    let header = unsafe { &*ace.cast::<ACE_HEADER>() };
    let kind = u32::from(header.AceType);
    let sid_offset = offset_of!(ACCESS_ALLOWED_ACE, SidStart);
    let sid_header = offset_of!(SID, SubAuthority);
    let size = usize::from(header.AceSize);
    // Simple allow and deny ACEs share the same mask and SID layout.
    if !matches!(kind, ACCESS_ALLOWED_ACE_TYPE | ACCESS_DENIED_ACE_TYPE)
        || size < sid_offset + sid_header
    {
        return Err(refused());
    }
    // SAFETY: the entry type and length cover the mask and SID header.
    let mask = unsafe { (&raw const (*ace.cast::<ACCESS_ALLOWED_ACE>()).Mask).read() };
    let sid = ace.cast::<u8>().wrapping_add(sid_offset).cast::<SID>();
    // SAFETY: the fixed SID header is within the validated ACE buffer.
    let count = usize::from(unsafe { (&raw const (*sid).SubAuthorityCount).read() });
    if size != sid_offset + sid_header + count * size_of::<u32>() {
        return Err(refused());
    }
    let sid = sid.cast();
    // SAFETY: the complete SID buffer is bounded by the ACE; user lives through this call.
    if unsafe { IsValidSid(sid) } == 0 {
        return Err(refused());
    }
    if kind == ACCESS_DENIED_ACE_TYPE || u32::from(header.AceFlags) & INHERIT_ONLY_ACE != 0 {
        return Ok(());
    }
    if mask & mutate != 0
        && unsafe { EqualSid(sid, user) == 0 && IsWellKnownSid(sid, WinCreatorOwnerRightsSid) == 0 }
        && !privileged_sid(sid)
    {
        return Err(refused());
    }
    Ok(())
}

fn privileged_sid(sid: PSID) -> bool {
    // SAFETY: callers check the SID is valid and keep its descriptor or ACE live.
    unsafe {
        IsWellKnownSid(sid, WinLocalSystemSid) != 0
            || IsWellKnownSid(sid, WinBuiltinAdministratorsSid) != 0
    }
}

fn refused() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "Windows cache writer authority is unverified",
    )
}
