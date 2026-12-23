//! Windows security descriptors shared by handle-based filesystem and process operations.

use std::fs::File;
use std::io;
use std::mem::{offset_of, size_of};
use std::os::windows::fs::OpenOptionsExt as _;
use std::os::windows::io::{AsRawHandle, FromRawHandle as _, OwnedHandle};
use std::path::Path;
use std::ptr;

use windows_sys::Wdk::Foundation::{NtQueryObject, ObjectBasicInformation};
use windows_sys::Win32::Foundation::{
    ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, LocalFree, RtlNtStatusToDosError,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
    SDDL_REVISION_1, SE_FILE_OBJECT, SetSecurityInfo,
};
use windows_sys::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, DACL_SECURITY_INFORMATION, EqualSid, GetAce,
    GetSecurityDescriptorControl, GetSecurityDescriptorDacl, GetTokenInformation, IsValidAcl,
    IsValidSid, IsWellKnownSid, OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION,
    PSECURITY_DESCRIPTOR, PSID, SE_DACL_PRESENT, SE_DACL_PROTECTED, SECURITY_ATTRIBUTES, SID,
    TOKEN_QUERY, TOKEN_USER, TokenUser, WinCreatorOwnerRightsSid,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ADD_SUBDIRECTORY, FILE_ALL_ACCESS, FILE_FLAG_BACKUP_SEMANTICS, FILE_LIST_DIRECTORY,
    FILE_READ_ATTRIBUTES, FILE_TRAVERSE, READ_CONTROL, SYNCHRONIZE, WRITE_DAC,
};
use windows_sys::Win32::System::SystemServices::ACCESS_ALLOWED_ACE_TYPE;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows_sys::Win32::System::WindowsProgramming::PUBLIC_OBJECT_BASIC_INFORMATION;

pub(crate) mod cache_authority;

const OWNER_ONLY_SDDL: &str = "D:P(A;;GA;;;OW)";

/// A security descriptor that `LocalFree` releases: one from `GetSecurityInfo` or from
/// `ConvertStringSecurityDescriptorToSecurityDescriptorW`.
pub(crate) struct SecurityDescriptor(pub(crate) PSECURITY_DESCRIPTOR);

impl Drop for SecurityDescriptor {
    fn drop(&mut self) {
        // SAFETY: both allocators this type admits return memory the caller frees with LocalFree.
        unsafe { LocalFree(self.0) };
    }
}

/// A protected DACL granting access only to the object's owner (`D:P(A;;GA;;;OW)`).
pub struct OwnerOnlySecurity {
    descriptor: SecurityDescriptor,
}

impl OwnerOnlySecurity {
    /// Builds the owner-only descriptor.
    ///
    /// # Errors
    ///
    /// Returns the platform error when the descriptor cannot be built.
    pub fn new() -> io::Result<Self> {
        Self::from_sddl(OWNER_ONLY_SDDL)
    }

    /// Builds the owner-only descriptor naming this process's user as owner, so a new object is
    /// never owned by the token's default owner, which can be a group.
    pub(crate) fn for_process_user() -> io::Result<Self> {
        let user = process_user()?;
        // SAFETY: the buffer holds TOKEN_USER and owns the SID returned inside it.
        let sid = unsafe { (*user.as_ptr().cast::<TOKEN_USER>()).User.Sid };
        Self::from_sddl(&format!("O:{}{OWNER_ONLY_SDDL}", sid_string(sid)?))
    }

    fn from_sddl(sddl: &str) -> io::Result<Self> {
        let sddl: Vec<_> = sddl.encode_utf16().chain([0]).collect();
        let mut descriptor = ptr::null_mut();
        // SAFETY: `sddl` is NUL-terminated; the descriptor is freed by SecurityDescriptor's Drop.
        let converted = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                ptr::null_mut(),
            )
        };
        if converted == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            descriptor: SecurityDescriptor(descriptor),
        })
    }

    /// Non-inheritable attributes that borrow this descriptor.
    #[must_use]
    pub fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.descriptor.0,
            bInheritHandle: 0,
        }
    }

    /// The descriptor's DACL, borrowed for as long as `self` lives. An absent, defaulted or null
    /// DACL is refused, since setting it would grant everyone access.
    pub(crate) fn dacl(&self) -> io::Result<*const ACL> {
        let (mut present, mut defaulted, mut dacl) = (0, 0, ptr::null_mut());
        // SAFETY: the descriptor is live for `self`, and the out-parameters are writable.
        let ok = unsafe {
            GetSecurityDescriptorDacl(self.descriptor.0, &mut present, &mut dacl, &mut defaulted)
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        if present == 0 || defaulted != 0 || dacl.is_null() {
            return Err(denied("the owner-only descriptor carries no explicit DACL"));
        }
        Ok(dacl.cast_const())
    }
}

/// The access a parent directory handle is opened with.
#[derive(Clone, Copy)]
pub(crate) enum ParentAccess {
    /// List and traverse.
    Read,
    /// List and traverse, and create a subdirectory.
    Create,
}

/// Opens the directory `path` as a parent for handle-relative opens. The path is trusted.
pub(crate) fn open_parent(path: &Path, access: ParentAccess) -> io::Result<File> {
    // FILE_READ_ATTRIBUTES serves the directory check below.
    let read = FILE_TRAVERSE | FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES | SYNCHRONIZE;
    let mask = match access {
        ParentAccess::Read => read,
        ParentAccess::Create => read | FILE_ADD_SUBDIRECTORY,
    };
    let parent = std::fs::OpenOptions::new()
        .access_mode(mask)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    if !crate::files_home::windows::nt::info(&parent)?.is_directory() {
        return Err(io::ErrorKind::NotADirectory.into());
    }
    Ok(parent)
}

/// The access rights `handle` was granted when it was opened.
fn granted_access(handle: &impl AsRawHandle) -> io::Result<u32> {
    let mut information = PUBLIC_OBJECT_BASIC_INFORMATION::default();
    let mut returned = 0;
    // SAFETY: `information` is the class's structure, its size is passed, and it, the handle
    // and `returned` outlive the call.
    let status = unsafe {
        NtQueryObject(
            handle.as_raw_handle(),
            ObjectBasicInformation,
            (&raw mut information).cast(),
            size_of::<PUBLIC_OBJECT_BASIC_INFORMATION>() as u32,
            &mut returned,
        )
    };
    if status < 0 {
        // SAFETY: a pure conversion of the status value.
        let code = unsafe { RtlNtStatusToDosError(status) };
        return Err(io::Error::from_raw_os_error(code as i32));
    }
    Ok(information.GrantedAccess)
}

/// Refuses a handle that was not granted every right in `access`.
pub(crate) fn require_granted(handle: &impl AsRawHandle, access: u32) -> io::Result<()> {
    if granted_access(handle)? & access != access {
        return Err(denied("the handle lacks access this operation needs"));
    }
    Ok(())
}

/// Refuses an object whose owner is not this process's user. The handle needs `READ_CONTROL`.
pub(crate) fn require_user_owner(handle: &impl AsRawHandle) -> io::Result<()> {
    let (_descriptor, owner, _) = security_info(handle, OWNER_SECURITY_INFORMATION)?;
    if !owned_by_process_user(owner)? {
        return Err(denied("the object is not owned by this user"));
    }
    Ok(())
}

/// Refuses an object unless this user owns it and its DACL is exactly the protected owner-only
/// one: a single non-inherited entry granting full access to OWNER RIGHTS. The handle needs
/// `READ_CONTROL`.
pub(crate) fn verify_owner_only(handle: &impl AsRawHandle) -> io::Result<()> {
    let (descriptor, owner, dacl) = security_info(
        handle,
        OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
    )?;
    if !owned_by_process_user(owner)? {
        return Err(denied("the object is not owned by this user"));
    }
    let (mut control, mut revision) = (0, 0);
    // SAFETY: the descriptor is live, and the out-parameters are writable.
    if unsafe { GetSecurityDescriptorControl(descriptor.0, &mut control, &mut revision) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let required = SE_DACL_PRESENT | SE_DACL_PROTECTED;
    if control & required != required {
        return Err(denied("the DACL is not present and protected"));
    }
    // SAFETY: a nonnull DACL lives in the descriptor, and validity is checked before AceCount.
    if dacl.is_null() || unsafe { IsValidAcl(dacl) == 0 || (*dacl).AceCount != 1 } {
        return Err(denied("the DACL does not hold exactly one entry"));
    }
    let mut ace = ptr::null_mut();
    // SAFETY: the validated DACL holds entry 0 and stays live through `descriptor`.
    if unsafe { GetAce(dacl, 0, &mut ace) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a successful GetAce returns an aligned entry that starts with an ACE_HEADER.
    let header = unsafe { &*ace.cast::<ACE_HEADER>() };
    let sid_offset = offset_of!(ACCESS_ALLOWED_ACE, SidStart);
    let sid_header = offset_of!(SID, SubAuthority);
    let ace_size = usize::from(header.AceSize);
    if u32::from(header.AceType) != ACCESS_ALLOWED_ACE_TYPE
        || header.AceFlags != 0
        || ace_size < sid_offset + sid_header
    {
        return Err(denied("the entry is not a plain non-inherited allow entry"));
    }
    let entry = ace.cast::<ACCESS_ALLOWED_ACE>();
    // SAFETY: the checked type and length establish the aligned mask field.
    let mask = unsafe { (&raw const (*entry).Mask).read() };
    let sid = entry.cast::<u8>().wrapping_add(sid_offset).cast::<SID>();
    // SAFETY: the SID header lies inside the checked entry.
    let authorities = usize::from(unsafe { (&raw const (*sid).SubAuthorityCount).read() });
    // SAFETY: the SID is bounded by the entry, checked just before IsValidSid reads it.
    if ace_size < sid_offset + sid_header + authorities * size_of::<u32>()
        || mask != FILE_ALL_ACCESS
        || unsafe {
            IsValidSid(sid.cast()) == 0 || IsWellKnownSid(sid.cast(), WinCreatorOwnerRightsSid) == 0
        }
    {
        return Err(denied(
            "the entry does not grant full access to OWNER RIGHTS alone",
        ));
    }
    Ok(())
}

/// Sets the protected owner-only DACL on the directory `handle`, then verifies it.
///
/// `handle` must have been opened with `MAXIMUM_ALLOWED`: `SetSecurityInfo` on such a handle does
/// not propagate entries to existing children, so their DACLs and contents are left as they were.
/// A handle not granted `WRITE_DAC | READ_CONTROL` is refused before anything changes.
pub(crate) fn repair_owner_only(handle: &impl AsRawHandle) -> io::Result<()> {
    require_granted(handle, WRITE_DAC | READ_CONTROL)?;
    let owner_only = OwnerOnlySecurity::new()?;
    let dacl = owner_only.dacl()?;
    // SAFETY: the handle and `dacl` (borrowed from `owner_only`, alive until return) outlive
    // the call; owner, group and SACL are not set.
    let status = unsafe {
        SetSecurityInfo(
            handle.as_raw_handle(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            dacl,
            ptr::null(),
        )
    };
    if status != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    verify_owner_only(handle)
}

/// The requested parts of `handle`'s security, borrowed from the returned descriptor. The DACL
/// is null unless `information` asks for it.
fn security_info(
    handle: &impl AsRawHandle,
    information: u32,
) -> io::Result<(SecurityDescriptor, PSID, *mut ACL)> {
    let (mut descriptor, mut owner, mut dacl) = (ptr::null_mut(), ptr::null_mut(), ptr::null_mut());
    let dacl_out = if information & DACL_SECURITY_INFORMATION != 0 {
        &raw mut dacl
    } else {
        ptr::null_mut()
    };
    // SAFETY: the handle and the out-parameters are valid throughout the call.
    let status = unsafe {
        GetSecurityInfo(
            handle.as_raw_handle(),
            SE_FILE_OBJECT,
            information,
            &mut owner,
            ptr::null_mut(),
            dacl_out,
            ptr::null_mut(),
            &mut descriptor,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    Ok((SecurityDescriptor(descriptor), owner, dacl))
}

/// Whether `owner` is this process's user. A null owner is not.
fn owned_by_process_user(owner: PSID) -> io::Result<bool> {
    let user = process_user()?;
    // SAFETY: the buffer holds TOKEN_USER and owns the SID returned inside it.
    let user_sid = unsafe { (*user.as_ptr().cast::<TOKEN_USER>()).User.Sid };
    // SAFETY: a nonnull owner lives in the caller's descriptor; user_sid lives in `user`.
    Ok(!owner.is_null() && unsafe { EqualSid(owner, user_sid) } != 0)
}

fn denied(check: &str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, check.to_owned())
}

/// `sid` in string form. The system's copy is freed as soon as it is read.
fn sid_string(sid: PSID) -> io::Result<String> {
    let mut text = ptr::null_mut();
    // SAFETY: the caller keeps `sid` live; on success the system allocates `text`.
    if unsafe { ConvertSidToStringSidW(sid, &mut text) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the system returned a NUL-terminated string, read up to its terminator.
    let length = (0..)
        .take_while(|&at| unsafe { *text.add(at) } != 0)
        .count();
    // SAFETY: `length` units precede the terminator.
    let value = String::from_utf16(unsafe { std::slice::from_raw_parts(text, length) });
    // SAFETY: ConvertSidToStringSidW allocated `text` for the caller to free with LocalFree.
    unsafe { LocalFree(text.cast()) };
    value.map_err(|_| io::ErrorKind::InvalidData.into())
}

pub(crate) fn process_user() -> io::Result<Vec<usize>> {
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

/// Native fixtures and the independent owner-only oracle. An unavailable fixture panics; none
/// skip.
#[cfg(test)]
pub(crate) mod test_fixtures {
    use std::fs::File;
    use std::io::{self, Write as _};
    use std::os::windows::ffi::OsStrExt as _;
    use std::os::windows::fs::OpenOptionsExt as _;
    use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};
    use std::path::Path;
    use std::ptr;

    use windows_sys::Win32::Foundation::{
        ERROR_ACCESS_DENIED, ERROR_SUCCESS, GetLastError, INVALID_HANDLE_VALUE, LocalFree,
    };
    use windows_sys::Win32::Security::Authorization::{
        ConvertSecurityDescriptorToStringSecurityDescriptorW,
        ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo, SDDL_REVISION_1,
        SE_FILE_OBJECT, SetNamedSecurityInfoW,
    };
    use windows_sys::Win32::Security::{
        CreateWellKnownSid, DACL_SECURITY_INFORMATION, DuplicateTokenEx, EqualSid,
        GetSecurityDescriptorControl, GetSecurityDescriptorDacl, ImpersonateAnonymousToken,
        IsWellKnownSid, OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSID,
        RevertToSelf, SE_DACL_PROTECTED, SECURITY_ATTRIBUTES, SECURITY_MAX_SID_SIZE,
        SecurityImpersonation, SetTokenInformation, TOKEN_ADJUST_DEFAULT, TOKEN_DUPLICATE,
        TOKEN_IMPERSONATE, TOKEN_OWNER, TOKEN_QUERY, TOKEN_USER, TokenImpersonation, TokenOwner,
        UNPROTECTED_DACL_SECURITY_INFORMATION, WinBuiltinAdministratorsSid,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CREATE_NEW, CreateDirectoryW, CreateFileW, FILE_ADD_FILE, FILE_ATTRIBUTE_NORMAL,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_READ,
        FILE_GENERIC_WRITE, FILE_LIST_DIRECTORY, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, FILE_TRAVERSE, OPEN_EXISTING, READ_CONTROL, WRITE_DAC,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetCurrentThread, OpenProcessToken, SetThreadToken,
    };

    use super::{SecurityDescriptor, process_user, sid_string};

    const SHARE_ALL: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;

    fn available<T>(case: &str, result: io::Result<T>) -> T {
        result.unwrap_or_else(|error| panic!("FIXTURE UNAVAILABLE: {case} unverified ({error})"))
    }

    fn wide(path: &Path) -> Vec<u16> {
        path.as_os_str().encode_wide().chain([0]).collect()
    }

    /// `sddl` with this user named as owner, unless it names one itself, so a fixture's owner
    /// never depends on the token's default owner.
    fn owned(sddl: &str) -> String {
        if sddl.starts_with("O:") {
            sddl.to_owned()
        } else {
            format!("O:{}{sddl}", user_sid())
        }
    }

    fn convert(sddl: &str) -> io::Result<SecurityDescriptor> {
        let sddl: Vec<u16> = sddl.encode_utf16().chain([0]).collect();
        let mut descriptor = ptr::null_mut();
        // SAFETY: `sddl` is NUL-terminated; SecurityDescriptor frees the result.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(SecurityDescriptor(descriptor))
    }

    fn attributes(security: &SecurityDescriptor) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: security.0,
            bInheritHandle: 0,
        }
    }

    /// Copies and frees a NUL-terminated string the system allocated with LocalAlloc.
    fn take_wide(text: *mut u16) -> String {
        // SAFETY: the system returned a NUL-terminated string, read up to its terminator.
        let length = (0..)
            .take_while(|&at| unsafe { *text.add(at) } != 0)
            .count();
        // SAFETY: `length` units precede the terminator.
        let value = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text, length) });
        // SAFETY: the caller's API allocated the string for the caller to free with LocalFree.
        unsafe { LocalFree(text.cast()) };
        value
    }

    /// Creates the directory `path` with the security `sddl` describes, owned by this user
    /// unless `sddl` names an owner.
    pub(crate) fn dir_with_dacl(case: &str, path: &Path, sddl: &str) {
        available(
            case,
            (|| {
                let security = convert(&owned(sddl))?;
                let attributes = attributes(&security);
                let name = wide(path);
                // SAFETY: the name, attributes and their descriptor outlive the call.
                if unsafe { CreateDirectoryW(name.as_ptr(), &attributes) } == 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            })(),
        );
    }

    /// Creates the file `path` holding `bytes`, with the security `sddl` describes, owned by this
    /// user unless `sddl` names an owner.
    pub(crate) fn file_with_dacl(case: &str, path: &Path, sddl: &str, bytes: &[u8]) {
        available(
            case,
            (|| {
                let security = convert(&owned(sddl))?;
                let attributes = attributes(&security);
                let name = wide(path);
                // SAFETY: the name, attributes and their descriptor outlive the call.
                let handle = unsafe {
                    CreateFileW(
                        name.as_ptr(),
                        FILE_GENERIC_WRITE,
                        0,
                        &attributes,
                        CREATE_NEW,
                        FILE_ATTRIBUTE_NORMAL,
                        ptr::null_mut(),
                    )
                };
                if handle == INVALID_HANDLE_VALUE {
                    return Err(io::Error::last_os_error());
                }
                // SAFETY: a valid handle this function exclusively owns.
                let mut file = unsafe { File::from_raw_handle(handle) };
                file.write_all(bytes)
            })(),
        );
    }

    /// A directory owned by `BUILTIN\Administrators` that grants this user full access, so only
    /// its owner can refuse it. Needs an elevated token. Both are established before returning.
    pub(crate) fn foreign_owned_dir(case: &str, path: &Path) {
        dir_with_dacl(
            case,
            path,
            &format!("O:BAD:P(A;;FA;;;OW)(A;;FA;;;{})", user_sid()),
        );
        let (owner, _) = owner_and_dacl(case, path);
        assert!(
            owner == Owner::Administrators,
            "FIXTURE UNAVAILABLE: {case} unverified (owner {owner:?})"
        );
        let rights = FILE_LIST_DIRECTORY | FILE_TRAVERSE | FILE_ADD_FILE | READ_CONTROL | WRITE_DAC;
        drop(held_handle(case, path, rights));
    }

    /// A junction at `link` to `target` (no privilege needed).
    pub(crate) fn junction(case: &str, link: &Path, target: &Path) {
        let status = std::process::Command::new("cmd.exe")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .stdout(std::process::Stdio::null())
            .status();
        available(
            case,
            status.and_then(|status| {
                if status.success() {
                    Ok(())
                } else {
                    Err(io::Error::other(format!("mklink exited with {status}")))
                }
            }),
        );
    }

    /// A handle on `path` granted `access` now.
    pub(crate) fn held_handle(case: &str, path: &Path, access: u32) -> OwnedHandle {
        let opened = std::fs::OpenOptions::new()
            .access_mode(access)
            .share_mode(SHARE_ALL)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path);
        available(case, opened).into()
    }

    /// Replaces the DACL of `path` with the one `sddl` describes, keeping its protection.
    pub(crate) fn set_dacl(case: &str, path: &Path, sddl: &str) {
        available(
            case,
            (|| {
                let security = convert(sddl)?;
                let (mut present, mut defaulted, mut dacl) = (0, 0, ptr::null_mut());
                let (mut control, mut revision) = (0, 0);
                // SAFETY: the descriptor is live, and the out-parameters are writable.
                let read = unsafe {
                    GetSecurityDescriptorDacl(security.0, &mut present, &mut dacl, &mut defaulted)
                        != 0
                        && GetSecurityDescriptorControl(security.0, &mut control, &mut revision)
                            != 0
                };
                if !read {
                    return Err(io::Error::last_os_error());
                }
                let protection = if control & SE_DACL_PROTECTED != 0 {
                    PROTECTED_DACL_SECURITY_INFORMATION
                } else {
                    UNPROTECTED_DACL_SECURITY_INFORMATION
                };
                let name = wide(path);
                // SAFETY: the name and the DACL (inside `security`) outlive the call.
                let status = unsafe {
                    SetNamedSecurityInfoW(
                        name.as_ptr(),
                        SE_FILE_OBJECT,
                        DACL_SECURITY_INFORMATION | protection,
                        ptr::null_mut(),
                        ptr::null_mut(),
                        dacl,
                        ptr::null(),
                    )
                };
                if status != ERROR_SUCCESS {
                    return Err(io::Error::from_raw_os_error(status as i32));
                }
                Ok(())
            })(),
        );
    }

    /// The security of `path` that `information` asks for, with its owner SID (null unless
    /// asked for), read in one call through a `READ_CONTROL` handle that does not follow a
    /// reparse point.
    fn security_of(path: &Path, information: u32) -> io::Result<(SecurityDescriptor, PSID)> {
        let file = std::fs::OpenOptions::new()
            .access_mode(READ_CONTROL)
            .share_mode(SHARE_ALL)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        let (mut descriptor, mut owner) = (ptr::null_mut(), ptr::null_mut());
        // SAFETY: the handle and the out-parameters are valid throughout the call.
        let status = unsafe {
            GetSecurityInfo(
                file.as_raw_handle(),
                SE_FILE_OBJECT,
                information,
                &mut owner,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                &mut descriptor,
            )
        };
        if status != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        Ok((SecurityDescriptor(descriptor), owner))
    }

    /// The parts of `descriptor` that `information` names, as SDDL.
    fn sddl_text(descriptor: &SecurityDescriptor, information: u32) -> io::Result<String> {
        let mut text = ptr::null_mut();
        // SAFETY: the descriptor is live; the string is freed by take_wide.
        let ok = unsafe {
            ConvertSecurityDescriptorToStringSecurityDescriptorW(
                descriptor.0,
                SDDL_REVISION_1,
                information,
                &mut text,
                ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(take_wide(text))
    }

    /// The owner and DACL of `path` as SDDL.
    pub(crate) fn sddl_of(path: &Path) -> String {
        let information = OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
        available(
            "SDDL capture",
            security_of(path, information)
                .and_then(|(descriptor, _)| sddl_text(&descriptor, information)),
        )
    }

    /// Who owns an object, by SID value: SDDL can print one owner under several aliases.
    #[derive(Debug, PartialEq, Eq)]
    pub(crate) enum Owner {
        /// This process's user.
        User,
        /// `BUILTIN\Administrators`.
        Administrators,
        /// Anyone else, or no owner.
        Other,
    }

    fn classify(owner: PSID) -> io::Result<Owner> {
        let user = process_user()?;
        // SAFETY: the buffer holds TOKEN_USER and owns the SID inside it.
        let user_sid = unsafe { (*user.as_ptr().cast::<TOKEN_USER>()).User.Sid };
        // SAFETY: a nonnull owner lives in the caller's descriptor; user_sid lives in `user`.
        Ok(if owner.is_null() {
            Owner::Other
        } else if unsafe { EqualSid(owner, user_sid) } != 0 {
            Owner::User
        } else if unsafe { IsWellKnownSid(owner, WinBuiltinAdministratorsSid) } != 0 {
            Owner::Administrators
        } else {
            Owner::Other
        })
    }

    /// The owner of `path` by SID value and its DACL as SDDL, from one security read.
    pub(crate) fn owner_and_dacl(case: &str, path: &Path) -> (Owner, String) {
        let information = OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
        available(
            case,
            security_of(path, information).and_then(|(descriptor, owner)| {
                Ok((
                    classify(owner)?,
                    sddl_text(&descriptor, DACL_SECURITY_INFORMATION)?,
                ))
            }),
        )
    }

    /// Whether `dacl` is exactly the protected owner-only DACL: `D:P`, then optionally the
    /// `AR` and `AI` control flags, then one non-inherited entry granting OWNER RIGHTS full
    /// access.
    pub(crate) fn is_owner_only_dacl(dacl: &str) -> bool {
        let Some(rest) = dacl.strip_prefix("D:P") else {
            return false;
        };
        let rest = rest.strip_prefix("AR").unwrap_or(rest);
        let rest = rest.strip_prefix("AI").unwrap_or(rest);
        rest == "(A;;FA;;;OW)"
    }

    /// This process's user SID as a string.
    pub(crate) fn user_sid() -> String {
        available(
            "token user",
            process_user().and_then(|user| {
                // SAFETY: the buffer holds TOKEN_USER and owns the SID inside it.
                sid_string(unsafe { (*user.as_ptr().cast::<TOKEN_USER>()).User.Sid })
            }),
        )
    }

    /// Ends this thread's impersonation. A failed revert would leave the thread impersonating,
    /// so it aborts the test process.
    struct Revert;

    impl Drop for Revert {
        fn drop(&mut self) {
            // SAFETY: ends this thread's impersonation.
            if unsafe { RevertToSelf() } == 0 {
                eprintln!(
                    "FIXTURE UNAVAILABLE: impersonation revert failed unverified ({})",
                    io::Error::last_os_error()
                );
                std::process::abort();
            }
        }
    }

    /// Runs `f` while this thread impersonates the process user with `BUILTIN\Administrators`
    /// as the default owner, established first with a probe file. Needs an elevated token.
    pub(crate) fn with_group_default_owner<T>(case: &str, f: impl FnOnce() -> T) -> T {
        let probe_dir = available(case, tempfile::tempdir());
        let revert = available(case, impersonate_group_default_owner());
        let probe = probe_dir.path().join("default-owner-probe");
        available(case, File::create(&probe));
        let (owner, _) = owner_and_dacl(case, &probe);
        assert!(
            owner == Owner::Administrators,
            "FIXTURE UNAVAILABLE: {case} unverified (default owner {owner:?})"
        );
        available(case, std::fs::remove_file(&probe));
        let result = f();
        drop(revert);
        result
    }

    fn impersonate_group_default_owner() -> io::Result<Revert> {
        let mut raw = ptr::null_mut();
        let access = TOKEN_DUPLICATE | TOKEN_QUERY;
        // SAFETY: borrows the current-process pseudohandle and fills `raw`.
        if unsafe { OpenProcessToken(GetCurrentProcess(), access, &mut raw) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: OpenProcessToken succeeded and returned an owned handle.
        let process = unsafe { OwnedHandle::from_raw_handle(raw) };
        let access = TOKEN_QUERY | TOKEN_IMPERSONATE | TOKEN_ADJUST_DEFAULT;
        // SAFETY: the source token is live; no attributes are passed; `raw` is writable.
        let duplicated = unsafe {
            DuplicateTokenEx(
                process.as_raw_handle(),
                access,
                ptr::null(),
                SecurityImpersonation,
                TokenImpersonation,
                &mut raw,
            )
        };
        if duplicated == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: DuplicateTokenEx succeeded and returned an owned handle.
        let token = unsafe { OwnedHandle::from_raw_handle(raw) };
        let mut sid = [0u8; SECURITY_MAX_SID_SIZE as usize];
        let mut size = SECURITY_MAX_SID_SIZE;
        // SAFETY: `sid` holds `size` writable bytes, the most any SID needs.
        let created = unsafe {
            CreateWellKnownSid(
                WinBuiltinAdministratorsSid,
                ptr::null_mut(),
                sid.as_mut_ptr().cast(),
                &mut size,
            )
        };
        if created == 0 {
            return Err(io::Error::last_os_error());
        }
        let owner = TOKEN_OWNER {
            Owner: sid.as_mut_ptr().cast(),
        };
        // SAFETY: `owner` and the SID it points to outlive the call, and its size is passed.
        let set = unsafe {
            SetTokenInformation(
                token.as_raw_handle(),
                TokenOwner,
                (&raw const owner).cast(),
                size_of::<TOKEN_OWNER>() as u32,
            )
        };
        if set == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a null thread pointer names the current thread; the token is live, and the
        // thread keeps its own reference to it.
        if unsafe { SetThreadToken(ptr::null(), token.as_raw_handle()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Revert)
    }

    /// Opens `path` for reading as the anonymous user; the error code on refusal.
    fn anonymous_open(path: &Path) -> io::Result<Result<(), u32>> {
        let name = wide(path);
        // SAFETY: impersonates on this thread only; Revert undoes it on every return.
        if unsafe { ImpersonateAnonymousToken(GetCurrentThread()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let _revert = Revert;
        // SAFETY: the name outlives the call; no attributes or template are passed.
        let handle = unsafe {
            CreateFileW(
                name.as_ptr(),
                FILE_GENERIC_READ,
                SHARE_ALL,
                ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
                ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            // SAFETY: reads this thread's last error before Revert runs.
            return Ok(Err(unsafe { GetLastError() }));
        }
        // SAFETY: a valid handle this function exclusively owns; dropping closes it.
        drop(unsafe { OwnedHandle::from_raw_handle(handle) });
        Ok(Ok(()))
    }

    /// Asserts the anonymous user can open a sibling that grants it access but not `path`, and
    /// that `path` is owned by this user with exactly the protected owner-only DACL.
    pub(crate) fn assert_owner_only(path: &Path) {
        let case = format!("anonymous positive control ({})", path.display());
        let mut control = path.as_os_str().to_owned();
        control.push(".anonymous-control");
        let control = Path::new(&control);
        let user = user_sid();
        let sddl = format!("O:{user}D:P(A;;GA;;;AN)(A;;FA;;;{user})");
        file_with_dacl(&case, control, &sddl, b"");
        let opened = available(&case, anonymous_open(control));
        available(&case, std::fs::remove_file(control));
        if let Err(code) = opened {
            panic!("FIXTURE UNAVAILABLE: {case} unverified (error {code})");
        }
        let refused = available("anonymous open", anonymous_open(path));
        assert_eq!(refused, Err(ERROR_ACCESS_DENIED), "{}", path.display());
        let (owner, dacl) = owner_and_dacl("owner-only oracle", path);
        assert_eq!(owner, Owner::User, "{}", path.display());
        assert!(is_owner_only_dacl(&dacl), "{}: {dacl}", path.display());
    }
}

#[cfg(test)]
mod tests {
    use std::os::windows::fs::OpenOptionsExt as _;

    use super::test_fixtures::{dir_with_dacl, file_with_dacl, foreign_owned_dir, user_sid};
    use super::*;

    fn read_control(path: &Path) -> File {
        std::fs::OpenOptions::new()
            .access_mode(READ_CONTROL)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)
            .unwrap()
    }

    fn refused(path: &Path) -> bool {
        verify_owner_only(&read_control(path))
            .is_err_and(|error| error.kind() == io::ErrorKind::PermissionDenied)
    }

    #[test]
    fn verify_owner_only_accepts_only_the_exact_descriptor() {
        let root = tempfile::tempdir().unwrap();
        let exact = root.path().join("exact");
        file_with_dacl("V1 exact", &exact, "D:P(A;;FA;;;OW)", b"");
        verify_owner_only(&read_control(&exact)).unwrap();

        let user = format!("D:P(A;;FA;;;{})", user_sid());
        let files = [
            ("unprotected", "D:(A;;FA;;;OW)"),
            ("extra-entry", "D:P(A;;FA;;;OW)(A;;FR;;;WD)"),
            ("user-trustee", user.as_str()),
            ("narrower-mask", "D:P(A;;FR;;;OW)"),
        ];
        for (name, sddl) in files {
            let path = root.path().join(name);
            file_with_dacl(name, &path, sddl, b"");
            assert!(refused(&path), "{name}");
        }
        let inheritable = root.path().join("inheritable-entry");
        dir_with_dacl("V1 inheritable", &inheritable, "D:P(A;OICI;FA;;;OW)");
        assert!(refused(&inheritable));
        let foreign = root.path().join("foreign-owner");
        foreign_owned_dir("V1 foreign owner", &foreign);
        assert!(refused(&foreign));
    }

    #[test]
    fn dacl_refuses_a_null_dacl() {
        assert!(OwnerOnlySecurity::new().unwrap().dacl().is_ok());
        let open = OwnerOnlySecurity::from_sddl("D:NO_ACCESS_CONTROL").unwrap();
        assert!(
            open.dacl()
                .is_err_and(|error| error.kind() == io::ErrorKind::PermissionDenied)
        );
    }

    #[test]
    fn require_user_owner_refuses_a_foreign_owner() {
        let root = tempfile::tempdir().unwrap();
        let own = root.path().join("own");
        std::fs::create_dir(&own).unwrap();
        require_user_owner(&read_control(&own)).unwrap();
        let foreign = root.path().join("foreign");
        foreign_owned_dir("V1 foreign owner", &foreign);
        assert!(require_user_owner(&read_control(&foreign)).is_err());
    }
}
