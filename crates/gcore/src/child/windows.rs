//! Windows watchdog (`child_supervisor.py`): the watchdog joins a kill-on-close job before it
//! starts the provider, so the provider and every descendant are in the job before any provider
//! code runs. Cleanup is forced platform termination of the job.
//!
//! Admission comes from launch and kernel identity, never from a request field: the expected
//! owner is the watchdog's parent at entry, pinned by a process handle whose creation time
//! precedes the watchdog's own, and the pipe's kernel-reported server must be that parent. Both
//! are checked, with the owner's liveness, before the first byte of the request is read.
//!
//! NEVER COMPILED on any Windows target (rulings §10, ruling 31); see the record.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Read};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle, IntoRawHandle, OwnedHandle};
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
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
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject, TerminateJobObject,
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

use super::watchdog::{
    LaunchReply, LaunchRequest, WATCHDOG_REFUSED, read_frame, read_reply, write_frame, write_reply,
};
pub(super) use super::windows_spawn::OneShot;
use super::{LaunchError, ProviderEnvironment};

const PIPE_PREFIX: &str = r"\\.\pipe\gobby-child-";
const POLL_INTERVAL_MS: u32 = 1000;
const CONNECT_POLL: Duration = Duration::from_millis(10);

/// A watched provider: the watchdog child plus the owner end of its liveness channel.
pub struct Supervised {
    /// The watchdog; the provider inherits its standard streams.
    pub watchdog: tokio::process::Child,
    _channel: File,
}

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

/// Starts the watchdog `executable` with argv `[executable, dispatch_arg, pipe]`, accepts only
/// that watchdog on an owner-only pipe, sends the launch request and waits for its reply. The
/// provider runs with exactly `env`, in `cwd`.
pub async fn launch_watched(
    executable: &Path,
    dispatch_arg: &OsStr,
    argv: &[OsString],
    env: &ProviderEnvironment,
    cwd: &Path,
) -> Result<Supervised, LaunchError> {
    let name = format!("{PIPE_PREFIX}{}", uuid::Uuid::new_v4().simple());
    let pipe = create_pipe(&name).map_err(LaunchError::Channel)?;
    let mut watchdog = tokio::process::Command::new(executable);
    watchdog
        .arg(dispatch_arg)
        .arg(&name)
        .env_clear()
        .envs(std::env::var_os("SystemRoot").map(|root| ("SystemRoot", root)))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = watchdog.spawn().map_err(LaunchError::Start)?;
    drop(watchdog);
    loop {
        match connected(&pipe) {
            Ok(true) => break,
            Ok(false) => {}
            Err(error) => {
                let _ = child.kill().await;
                return Err(LaunchError::Channel(error));
            }
        }
        if !matches!(child.try_wait(), Ok(None)) {
            return Err(LaunchError::Exited);
        }
        tokio::time::sleep(CONNECT_POLL).await;
    }
    let expected = child.id();
    if expected.is_none() || client_pid(&pipe) != expected {
        let _ = child.kill().await;
        return Err(LaunchError::Refused);
    }
    if let Err(error) = blocking_mode(&pipe) {
        let _ = child.kill().await;
        return Err(LaunchError::Channel(error));
    }
    let channel = File::from(pipe);

    let request = LaunchRequest {
        owner: std::process::id(),
        argv: argv.iter().map(|arg| wide(arg)).collect(),
        env: env
            .iter()
            .map(|(key, value)| (wide(key), wide(value)))
            .collect(),
        cwd: wide(cwd.as_os_str()),
    };
    let exchange = tokio::task::spawn_blocking(move || -> io::Result<(File, Vec<u8>)> {
        let mut channel = channel;
        write_frame(&mut channel, &serde_json::to_vec(&request)?)?;
        let reply = read_reply(&mut channel)?;
        Ok((channel, reply))
    })
    .await
    .map_err(|error| LaunchError::Exchange(io::Error::other(error.to_string())))?;
    let failure = match exchange {
        Ok((channel, reply)) => match serde_json::from_slice::<LaunchReply>(&reply) {
            Ok(LaunchReply::Spawned { .. }) => {
                return Ok(Supervised {
                    watchdog: child,
                    _channel: channel,
                });
            }
            Ok(LaunchReply::Failed { error }) => LaunchError::Provider(error),
            Err(_) => LaunchError::Exited,
        },
        Err(error) => LaunchError::Exchange(error),
    };
    let _ = child.wait().await;
    Err(failure)
}

impl Supervised {
    /// Ends the watchdog; its kill-on-close job then terminates the provider tree, as Python's
    /// `Popen.terminate` is TerminateProcess on Windows.
    pub fn terminate(&mut self) {
        let _ = self.watchdog.start_kill();
    }

    /// Ends the watchdog and, through its job, the provider tree.
    pub fn kill(&mut self) {
        let _ = self.watchdog.start_kill();
    }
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

/// An unnamed job that terminates every member when its last handle closes. The caller is not
/// a member.
pub(super) fn kill_on_close_job() -> io::Result<OwnedHandle> {
    // SAFETY: an unnamed job with default, non-inheritable security.
    let job = owned(unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) })?;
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

/// A kill-on-close job holding this watchdog, so every provider it starts is a member before
/// any provider code runs.
fn watchdog_job() -> io::Result<OwnedHandle> {
    let job = kill_on_close_job()?;
    // SAFETY: placing this watchdog in its own job; children inherit membership.
    if unsafe { AssignProcessToJobObject(job.as_raw_handle(), GetCurrentProcess()) } == 0 {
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
/// the provider's own status, 0 when the owner went away first, or [`WATCHDOG_REFUSED`] for a
/// refused invocation, which launches nothing and writes nothing.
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
    let Ok(request) = serde_json::from_slice::<LaunchRequest<u16>>(&body) else {
        return WATCHDOG_REFUSED;
    };
    if request.owner != owner_pid {
        return WATCHDOG_REFUSED;
    }
    if !alive(&owner) {
        return 0;
    }
    let failed = |channel: &mut File, error: String| {
        write_reply(channel, &LaunchReply::Failed { error });
        1
    };
    let job = match watchdog_job() {
        Ok(job) => job,
        Err(error) => return failed(&mut channel, error.to_string()),
    };
    let Some((program, args)) = request.argv.split_first() else {
        return failed(&mut channel, "empty provider argv".into());
    };
    let mut command = std::process::Command::new(OsString::from_wide(program));
    command
        .args(args.iter().map(|arg| OsString::from_wide(arg)))
        .env_clear()
        .envs(
            request
                .env
                .iter()
                .map(|(key, value)| (OsString::from_wide(key), OsString::from_wide(value))),
        )
        .current_dir(OsString::from_wide(&request.cwd));
    // The owner may have died while the job and the command were built.
    if !alive(&owner) {
        return 0;
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => return failed(&mut channel, error.to_string()),
    };
    let provider = i32::try_from(child.id()).unwrap_or(0);
    write_reply(&mut channel, &LaunchReply::Spawned { pid: provider });
    detach_stdio();

    let closed = Arc::new(AtomicBool::new(false));
    if let Ok(mut reader) = channel.try_clone() {
        let closed = closed.clone();
        std::thread::spawn(move || {
            let mut byte = [0_u8; 1];
            while matches!(reader.read(&mut byte), Ok(n) if n > 0) {}
            closed.store(true, Ordering::SeqCst);
        });
    } else {
        closed.store(true, Ordering::SeqCst);
    }
    let exit = loop {
        if let Ok(Some(status)) = child.try_wait() {
            break status.code();
        }
        if closed.load(Ordering::SeqCst) || !alive(&owner) {
            break None;
        }
        // SAFETY: the provider's process handle stays valid while `child` lives.
        unsafe { WaitForSingleObject(child.as_raw_handle(), POLL_INTERVAL_MS) };
    };
    let code = exit.unwrap_or(0);
    // Forced platform termination of the provider tree; this watchdog is in the job too.
    // SAFETY: a valid job handle owned by this process.
    unsafe { TerminateJobObject(job.as_raw_handle(), code as u32) };
    code
}
