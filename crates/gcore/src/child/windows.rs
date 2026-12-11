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
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use windows_sys::Wdk::System::Threading::{NtQueryInformationProcess, ProcessBasicInformation};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_PIPE_CONNECTED, ERROR_PIPE_LISTENING, FILETIME, GetLastError, HANDLE,
    INVALID_HANDLE_VALUE, LocalFree, WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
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
    SetNamedPipeHandleState,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetProcessTimes, OpenProcess, PROCESS_BASIC_INFORMATION,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, WaitForSingleObject,
};

use super::ProviderEnvironment;
use super::run::{ChildError, SpawnFailure, StopLadder};
use super::watchdog::{
    FailClass, LaunchReply, StdioMode, StopRequest, WATCHDOG_REFUSED, decode_request, read_frame,
    write_reply,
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

/// A protected DACL granting access only to the object's owner (`D:P(A;;GA;;;OW)`).
pub struct OwnerOnlySecurity {
    descriptor: PSECURITY_DESCRIPTOR,
}

impl OwnerOnlySecurity {
    /// Builds the owner-only descriptor.
    ///
    /// # Errors
    ///
    /// Returns the platform error when the descriptor cannot be built.
    pub fn new() -> io::Result<Self> {
        let sddl = wide_z("D:P(A;;GA;;;OW)");
        let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        // SAFETY: `sddl` is NUL-terminated; the descriptor is freed in Drop.
        let converted = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                std::ptr::null_mut(),
            )
        };
        if converted == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { descriptor })
    }

    /// Non-inheritable attributes that borrow this descriptor.
    #[must_use]
    pub fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.descriptor,
            bInheritHandle: 0,
        }
    }
}

impl Drop for OwnerOnlySecurity {
    fn drop(&mut self) {
        // SAFETY: allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW.
        unsafe { LocalFree(self.descriptor) };
    }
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
            4096,
            4096,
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

    // One frame may follow the launch, a stop request; the reader ends after it or at the end
    // of the channel, so the reply below never waits on a pending read of the same pipe.
    let closed = Arc::new(AtomicBool::new(false));
    let asked: Arc<Mutex<Option<StopLadder>>> = Arc::new(Mutex::new(None));
    match channel.try_clone() {
        Ok(mut reader) => {
            let (closed, asked) = (closed.clone(), asked.clone());
            std::thread::spawn(move || {
                if let Ok(Some(frame)) = read_frame(&mut reader)
                    && let Ok(stop) = serde_json::from_slice::<StopRequest>(&frame)
                    && let Ok(mut asked) = asked.lock()
                {
                    *asked = Some(stop.ladder.into());
                }
                closed.store(true, Ordering::SeqCst);
            });
        }
        Err(_) => closed.store(true, Ordering::SeqCst),
    }
    while !tree.root_exited_within(POLL_INTERVAL_MS)
        && !closed.load(Ordering::SeqCst)
        && alive(&owner)
    {}
    let asked = asked.lock().ok().and_then(|mut asked| asked.take());
    let confirmed = tree.stop(asked.unwrap_or_else(|| request.ladder.into()));
    if asked.is_some() {
        write_reply(&mut channel, &LaunchReply::Stopped { confirmed });
    }
    let status = tree.reap();
    if !confirmed {
        tree.finish();
    }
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
