//! Windows watchdog (`child_supervisor.py`): the watchdog starts the provider suspended inside a
//! kill-on-close job of its own, so the provider and every descendant are in the job before any
//! provider code runs. The watchdog stays outside the job so it can report the stop it ran.
//!
//! Admission comes from launch and kernel identity, never from a request field: the expected
//! owner is the watchdog's parent at entry, pinned by a process handle whose creation time
//! precedes the watchdog's own, and the pipe's kernel-reported server must be that parent. Both
//! are checked, with the owner's liveness, before the first byte of the request is read.
//!
//! NEVER COMPILED on any Windows target (rulings §10, ruling 31); see the record.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::{
    AsRawHandle, BorrowedHandle, FromRawHandle, IntoRawHandle, OwnedHandle,
};
use std::path::PathBuf;
use std::time::Duration;

use windows_sys::Wdk::System::Threading::{NtQueryInformationProcess, ProcessBasicInformation};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_PIPE_CONNECTED, ERROR_PIPE_LISTENING, FILETIME, GetLastError, HANDLE,
    INVALID_HANDLE_VALUE, WAIT_TIMEOUT,
};
use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX};
use windows_sys::Win32::System::Console::{
    GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle,
};
use windows_sys::Win32::System::JobObjects::{
    CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JobObjectExtendedLimitInformation, SetInformationJobObject,
};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeClientProcessId, GetNamedPipeServerProcessId,
    PIPE_NOWAIT, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
    PeekNamedPipe, SetNamedPipeHandleState,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetProcessTimes, OpenProcess, PROCESS_BASIC_INFORMATION,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, WaitForSingleObject,
};

use crate::windows_security::OwnerOnlySecurity;

use super::ProviderEnvironment;
use super::run::{ChildError, SpawnFailure, StopLadder};
use super::watchdog::{
    FailClass, FrameError, LaunchReply, STOP_PIPE_BUFFER_BYTES, StdioMode, StopRequest,
    WATCHDOG_REFUSED, decode_request, read_frame, stop_frame_ready, write_reply,
};
pub(super) use super::windows_spawn::OneShot;
use super::windows_spawn::{Program, attach_to_job, null_device};

mod owned;
pub(super) use owned::Watched;

const PIPE_PREFIX: &str = r"\\.\pipe\gobby-child-";
const POLL_INTERVAL_MS: u32 = 1000;
const CONNECT_POLL: Duration = Duration::from_millis(10);

fn wide(text: &OsStr) -> Vec<u16> {
    text.encode_wide().collect()
}

fn wide_z(text: &str) -> Vec<u16> {
    OsStr::new(text).encode_wide().chain(Some(0)).collect()
}

fn owned(handle: HANDLE) -> io::Result<OwnedHandle> {
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a freshly returned, valid handle that nothing else owns.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

fn create_pipe(name: &str) -> io::Result<OwnedHandle> {
    let security = OwnerOnlySecurity::new()?;
    let attributes = security.attributes();
    let name = wide_z(name);
    // SAFETY: valid NUL-terminated name and attributes that outlive the call.
    owned(unsafe {
        CreateNamedPipeW(
            name.as_ptr(),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_NOWAIT | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            STOP_PIPE_BUFFER_BYTES,
            STOP_PIPE_BUFFER_BYTES,
            0,
            &attributes,
        )
    })
}

/// One non-blocking accept attempt: Ok(true) once the client is connected.
fn connected(pipe: &OwnedHandle) -> io::Result<bool> {
    // SAFETY: a valid pipe handle in non-blocking mode; no OVERLAPPED.
    if unsafe { ConnectNamedPipe(pipe.as_raw_handle(), std::ptr::null_mut()) } != 0 {
        return Ok(false);
    }
    // SAFETY: GetLastError has no preconditions.
    match unsafe { GetLastError() } {
        ERROR_PIPE_CONNECTED => Ok(true),
        ERROR_PIPE_LISTENING => Ok(false),
        _ => Err(io::Error::last_os_error()),
    }
}

fn client_pid(pipe: &OwnedHandle) -> Option<u32> {
    let mut pid = 0_u32;
    // SAFETY: a valid connected pipe handle and a local out parameter.
    (unsafe { GetNamedPipeClientProcessId(pipe.as_raw_handle(), &mut pid) } != 0).then_some(pid)
}

fn blocking_mode(pipe: &OwnedHandle) -> io::Result<()> {
    let mode = PIPE_READMODE_BYTE | PIPE_WAIT;
    // SAFETY: a valid pipe handle and a local mode value.
    let set = unsafe {
        SetNamedPipeHandleState(
            pipe.as_raw_handle(),
            &mode,
            std::ptr::null(),
            std::ptr::null(),
        )
    };
    if set == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Watchdog process
// ---------------------------------------------------------------------------

fn alive(process: &OwnedHandle) -> bool {
    // SAFETY: a valid process handle opened with SYNCHRONIZE. A failed wait counts
    // as exited, so the watchdog cleans up rather than lingering.
    unsafe { WaitForSingleObject(process.as_raw_handle(), 0) == WAIT_TIMEOUT }
}

/// The process ID this process was started by, as the kernel records it.
fn parent_pid() -> Option<u32> {
    let mut info = PROCESS_BASIC_INFORMATION::default();
    // SAFETY: querying this process's basic information into a correctly sized local.
    let status = unsafe {
        NtQueryInformationProcess(
            GetCurrentProcess(),
            ProcessBasicInformation,
            (&raw mut info).cast(),
            std::mem::size_of::<PROCESS_BASIC_INFORMATION>() as u32,
            std::ptr::null_mut(),
        )
    };
    (status >= 0)
        .then(|| u32::try_from(info.InheritedFromUniqueProcessId).ok())
        .flatten()
        .filter(|&pid| pid != 0)
}

fn creation_time(process: HANDLE) -> Option<u64> {
    let zero = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
    // SAFETY: a process handle with query rights and four valid out parameters.
    let read =
        unsafe { GetProcessTimes(process, &mut created, &mut exited, &mut kernel, &mut user) };
    (read != 0)
        .then(|| (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
}

/// The launching parent, pinned by a handle: a live process with the parent's ID that was
/// created before this watchdog, so a reused ID cannot stand in for it.
fn pinned_parent() -> Option<(u32, OwnedHandle)> {
    let pid = parent_pid()?;
    // SAFETY: opening the parent for SYNCHRONIZE and limited query only.
    let owner = owned(unsafe {
        OpenProcess(
            PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
            0,
            pid,
        )
    })
    .ok()?;
    // SAFETY: GetCurrentProcess returns a pseudo-handle with full rights.
    let own = creation_time(unsafe { GetCurrentProcess() })?;
    let parent = creation_time(owner.as_raw_handle())?;
    (parent <= own && alive(&owner)).then_some((pid, owner))
}

fn server_pid(channel: &File) -> Option<u32> {
    let mut pid = 0_u32;
    // SAFETY: a valid pipe client handle and a local out parameter.
    (unsafe { GetNamedPipeServerProcessId(channel.as_raw_handle(), &mut pid) } != 0).then_some(pid)
}

/// An unnamed job with no limits, whose members outlive its last handle. The caller is not a
/// member.
pub(super) fn survivable_job() -> io::Result<OwnedHandle> {
    // SAFETY: an unnamed job with default, non-inheritable security.
    owned(unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) })
}

/// An unnamed job that terminates every member when its last handle closes. The caller is not
/// a member.
pub(super) fn kill_on_close_job() -> io::Result<OwnedHandle> {
    let job = survivable_job()?;
    // SAFETY: an all-zero limit structure is valid; only LimitFlags is set.
    let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: a valid job handle and a correctly sized information structure.
    let set = unsafe {
        SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    };
    if set == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(job)
}

/// Point the standard handles at NUL and close the inherited provider pipes, so the owner sees
/// EOF once the provider's own copies close.
fn detach_stdio() {
    let Ok(null) = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("NUL")
    else {
        return;
    };
    let null = null.into_raw_handle();
    let mut closed: Vec<HANDLE> = Vec::new();
    for id in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: replacing this process's standard handles; each inherited handle
        // is closed once.
        unsafe {
            let previous = GetStdHandle(id);
            SetStdHandle(id, null);
            if !previous.is_null()
                && previous != INVALID_HANDLE_VALUE
                && !closed.contains(&previous)
            {
                CloseHandle(previous);
                closed.push(previous);
            }
        }
    }
}

fn valid_endpoint(endpoint: &OsStr) -> Option<&str> {
    endpoint.to_str().filter(|name| {
        name.strip_prefix(PIPE_PREFIX)
            .is_some_and(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_hexdigit()))
    })
}

fn stop_request_ready(channel: &File) -> Result<bool, FrameError> {
    let mut header = [0_u8; 8];
    let mut read = 0_u32;
    let mut available = 0_u32;
    // SAFETY: the live pipe handle and the header buffer and count pointers stay valid
    // throughout the call. This is the sole reader and there is no pending synchronous read.
    let peeked = unsafe {
        PeekNamedPipe(
            channel.as_raw_handle(),
            header.as_mut_ptr().cast(),
            header.len() as u32,
            &mut read,
            &mut available,
            std::ptr::null_mut(),
        )
    };
    if peeked == 0 {
        return Err(FrameError::Io);
    }
    stop_frame_ready(&header[..read as usize], available)
}

/// The watchdog process. `endpoint` is the owner's pipe name. Returns the process exit status:
/// the provider's own status once it started, however it ended; 0 when the owner went away
/// before the launch; 1 when the launch failed; or [`WATCHDOG_REFUSED`] for a refused
/// invocation, which launches nothing and writes nothing.
pub fn watchdog_main(endpoint: &OsStr) -> i32 {
    let Some(name) = valid_endpoint(endpoint) else {
        return WATCHDOG_REFUSED;
    };
    let Some((owner_pid, owner)) = pinned_parent() else {
        return WATCHDOG_REFUSED;
    };
    let Ok(mut channel) = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(name)
    else {
        return WATCHDOG_REFUSED;
    };
    if server_pid(&channel) != Some(owner_pid) || !alive(&owner) {
        return WATCHDOG_REFUSED;
    }
    let body = match read_frame(&mut channel) {
        Ok(Some(body)) => body,
        Ok(None) => return 0,
        Err(_) => return WATCHDOG_REFUSED,
    };
    let Some(request) = decode_request::<u16>(&body) else {
        return WATCHDOG_REFUSED;
    };
    if !alive(&owner) {
        return 0;
    }
    let Some((program, args)) = request.argv.split_first() else {
        return WATCHDOG_REFUSED;
    };
    let args: Vec<OsString> = args.iter().map(|arg| OsString::from_wide(arg)).collect();
    let env: ProviderEnvironment = request
        .env
        .iter()
        .map(|(key, value)| (OsString::from_wide(key), OsString::from_wide(value)))
        .collect();
    let cwd = PathBuf::from(OsString::from_wide(&request.cwd));
    let program = OsString::from_wide(program);
    let launched = provider_stdio(request.stdio)
        .map_err(|error| error.map(SpawnFailure::from))
        .and_then(|stdio| {
            // The owner may have died while the command was built.
            if !alive(&owner) {
                return Err(None);
            }
            OneShot::contained(
                Program {
                    path: &program,
                    batch_file: request.batch_file,
                },
                &args,
                &cwd,
                &env,
                stdio,
                kill_on_close_job,
                attach_to_job,
            )
            .map_err(Some)
        });
    let mut tree = match launched {
        Ok(tree) => tree,
        Err(None) => return 0,
        Err(Some(failure)) => {
            write_reply(
                &mut channel,
                &LaunchReply::Failed {
                    class: FailClass::from(failure.error),
                    os: failure.os,
                },
            );
            return 1;
        }
    };
    write_reply(&mut channel, &LaunchReply::Spawned { pid: tree.pid() });
    detach_stdio();

    // Read the single stop frame only when complete. A blocking read on the same pipe
    // would prevent an unasked receipt when the provider exits by itself.
    let asked = loop {
        if tree.root_exited_within(POLL_INTERVAL_MS) || !alive(&owner) {
            break None;
        }
        match stop_request_ready(&channel) {
            Ok(false) => {}
            Ok(true) => {
                break read_frame(&mut channel)
                    .ok()
                    .flatten()
                    .and_then(|frame| serde_json::from_slice::<StopRequest>(&frame).ok())
                    .map(|stop| stop.ladder.into());
            }
            Err(_) => break None,
        }
    };
    let confirmed = tree.stop(asked.unwrap_or_else(|| request.ladder.into()));
    if asked.is_some() && !confirmed {
        write_reply(&mut channel, &LaunchReply::Stopped { confirmed: false });
    }
    let status = tree.reap();
    if !confirmed {
        tree.finish();
    }
    write_reply(&mut channel, &LaunchReply::Stopped { confirmed: true });
    // The provider's own exit code, so the owner's wait reports it; 1 when it is unknown.
    status.and_then(|status| status.code()).unwrap_or(1)
}

/// The provider's three standard handles: this watchdog's own, which the owner installed, or
/// the null device for a `Null` stream.
fn provider_stdio(modes: [StdioMode; 3]) -> Result<[OwnedHandle; 3], Option<ChildError>> {
    let ids = [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE];
    let handle = |index: usize| -> io::Result<OwnedHandle> {
        if modes[index] == StdioMode::Null {
            return null_device();
        }
        // SAFETY: reading this process's standard handle; it is duplicated, not taken.
        let raw = unsafe { GetStdHandle(ids[index]) };
        if raw.is_null() || raw == INVALID_HANDLE_VALUE {
            return null_device();
        }
        // SAFETY: the standard handle stays open for this borrow.
        unsafe { BorrowedHandle::borrow_raw(raw) }.try_clone_to_owned()
    };
    match (handle(0), handle(1), handle(2)) {
        (Ok(stdin), Ok(stdout), Ok(stderr)) => Ok([stdin, stdout, stderr]),
        _ => Err(Some(ChildError::IoFailed)),
    }
}
