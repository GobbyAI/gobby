//! The process table as a toolhelp snapshot and an opened process show it.
//!
//! Windows has no call for another process's command line or working directory, so both
//! are read from its memory, as psutil does.

use std::ffi::{OsString, c_void};
use std::mem::MaybeUninit;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::PathBuf;
use std::{io, ptr, slice};

use windows_sys::Wdk::System::Threading::{NtQueryInformationProcess, ProcessBasicInformation};
use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, FILETIME, HANDLE, INVALID_HANDLE_VALUE, LocalFree, STATUS_SUCCESS,
    UNICODE_STRING, WAIT_TIMEOUT,
};
use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Threading::{
    GetProcessTimes, OpenProcess, PROCESS_ACCESS_RIGHTS, PROCESS_BASIC_INFORMATION,
    PROCESS_QUERY_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    PROCESS_VM_READ, WaitForSingleObject,
};
use windows_sys::Win32::UI::Shell::CommandLineToArgvW;

/// The start of the process environment block, up to the field that is read.
#[repr(C)]
struct Peb {
    _flags: [u8; 4],
    _reserved: [*mut c_void; 2],
    _loader: *mut c_void,
    parameters: *mut ProcessParameters,
}

/// The start of `RTL_USER_PROCESS_PARAMETERS`. The `windows-sys` one hides the directory.
#[repr(C)]
struct ProcessParameters {
    _lengths_and_flags: [u32; 4],
    _console: HANDLE,
    _console_flags: u32,
    _standard_handles: [HANDLE; 3],
    current_directory: UNICODE_STRING,
    _current_directory_handle: HANDLE,
    _dll_path: UNICODE_STRING,
    _image_path: UNICODE_STRING,
    command_line: UNICODE_STRING,
}

fn open(pid: u32, access: PROCESS_ACCESS_RIGHTS) -> io::Result<OwnedHandle> {
    // SAFETY: OpenProcess takes no pointer.
    let handle = unsafe { OpenProcess(access, 0, pid) };
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call succeeded, so the handle is open and nothing else owns it.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

pub(super) fn start_time(pid: u32) -> Option<f64> {
    let process = open(pid, PROCESS_QUERY_LIMITED_INFORMATION).ok()?;
    let mut created = FILETIME::default();
    let mut unused = [FILETIME::default(); 3];
    let [exited, kernel, user] = &mut unused;
    // SAFETY: the handle may be queried, and each pointer is to a writable FILETIME.
    let read =
        unsafe { GetProcessTimes(process.as_raw_handle(), &mut created, exited, kernel, user) };
    (read != 0).then(|| {
        super::filetime_seconds(
            (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime),
        )
    })
}

/// Read a `T` at `address` in the memory of `process`.
///
/// # Safety
///
/// Every bit pattern must be a valid `T`.
unsafe fn read_memory<T>(process: &OwnedHandle, address: *const T) -> Option<T> {
    let mut value = MaybeUninit::<T>::uninit();
    let mut read = 0;
    // SAFETY: `value` is writable for its own size. `address` is only looked up in the
    // other process, and the call fails when it is not readable there.
    let ok = unsafe {
        ReadProcessMemory(
            process.as_raw_handle(),
            address.cast::<c_void>(),
            value.as_mut_ptr().cast::<c_void>(),
            size_of::<T>(),
            &mut read,
        )
    };
    // SAFETY: all of `value` was written, and the caller vouches for any bit pattern.
    (ok != 0 && read == size_of::<T>()).then(|| unsafe { value.assume_init() })
}

/// The text that one of the process parameters points to, or `None` when it has none.
fn read_text(
    pid: u32,
    text_of: impl Fn(&ProcessParameters) -> &UNICODE_STRING,
) -> Option<Vec<u16>> {
    let process = open(pid, PROCESS_QUERY_INFORMATION | PROCESS_VM_READ).ok()?;
    let mut info = PROCESS_BASIC_INFORMATION::default();
    // SAFETY: this class fills a PROCESS_BASIC_INFORMATION, and `info` is one.
    let status = unsafe {
        NtQueryInformationProcess(
            process.as_raw_handle(),
            ProcessBasicInformation,
            (&raw mut info).cast::<c_void>(),
            size_of::<PROCESS_BASIC_INFORMATION>() as u32,
            ptr::null_mut(),
        )
    };
    if status != STATUS_SUCCESS {
        return None;
    }
    // SAFETY: both structs are integers and raw pointers throughout.
    let parameters = unsafe {
        let block = read_memory(&process, info.PebBaseAddress.cast::<Peb>())?;
        read_memory(&process, block.parameters)?
    };
    let text = text_of(&parameters);
    let mut units = vec![0_u16; usize::from(text.Length / 2)];
    let size = size_of_val(units.as_slice());
    let mut read = 0;
    // SAFETY: `units` is writable for `size` bytes. The address is only looked up in the
    // other process, and the call fails when it is not readable there.
    let ok = unsafe {
        ReadProcessMemory(
            process.as_raw_handle(),
            text.Buffer.cast::<c_void>(),
            units.as_mut_ptr().cast::<c_void>(),
            size,
            &mut read,
        )
    };
    (ok != 0 && read == size && !units.is_empty()).then_some(units)
}

pub(super) fn cmdline(pid: u32) -> Option<Vec<String>> {
    let mut line = read_text(pid, |parameters| &parameters.command_line)?;
    line.push(0);
    let mut count = 0;
    // SAFETY: `line` ends with a NUL and `count` is writable.
    let arguments = unsafe { CommandLineToArgvW(line.as_ptr(), &mut count) };
    if arguments.is_null() {
        return None;
    }
    let count = usize::try_from(count).unwrap_or(0);
    // SAFETY: the call returned `count` pointers to NUL-terminated strings, in one block
    // that lives until LocalFree, and everything is copied out before that.
    unsafe {
        let parsed = slice::from_raw_parts(arguments, count)
            .iter()
            .map(|&argument| {
                let length = (0..).take_while(|&at| *argument.add(at) != 0).count();
                String::from_utf16_lossy(slice::from_raw_parts(argument, length))
            })
            .collect();
        LocalFree(arguments.cast::<c_void>());
        Some(parsed)
    }
}

pub(super) fn cwd(pid: u32) -> Option<PathBuf> {
    let path = read_text(pid, |parameters| &parameters.current_directory)?;
    Some(PathBuf::from(OsString::from_wide(&path)))
}

/// Every process with its parent.
pub(super) fn parents() -> Option<Vec<(u32, u32)>> {
    // SAFETY: CreateToolhelp32Snapshot takes no pointer.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return None;
    }
    // SAFETY: the call succeeded, so the handle is open and nothing else owns it.
    let snapshot = unsafe { OwnedHandle::from_raw_handle(snapshot) };
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut parents = Vec::new();
    // SAFETY: the snapshot is open, and `entry` is writable and states its own size.
    let mut more = unsafe { Process32FirstW(snapshot.as_raw_handle(), &mut entry) };
    while more != 0 {
        parents.push((entry.th32ProcessID, entry.th32ParentProcessID));
        // SAFETY: as above.
        more = unsafe { Process32NextW(snapshot.as_raw_handle(), &mut entry) };
    }
    Some(parents)
}

pub(super) fn is_alive(pid: u32) -> bool {
    match open(pid, PROCESS_SYNCHRONIZE) {
        // A process that has ended can still be opened while someone holds a handle.
        // SAFETY: the handle may be waited for, and no time means no wait.
        Ok(process) => unsafe { WaitForSingleObject(process.as_raw_handle(), 0) == WAIT_TIMEOUT },
        // Another user's process.
        Err(error) => error.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32),
    }
}
