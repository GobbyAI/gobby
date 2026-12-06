//! Windows watchdog (`child_supervisor.py`): the watchdog joins a kill-on-close job
//! before it starts the provider, so the provider and every descendant are in the job
//! before any provider code runs. Cleanup is forced platform termination of the job.
//!
//! NEVER COMPILED on any Windows target (rulings §10, ruling 31); see the record.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle, IntoRawHandle, OwnedHandle};
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_PIPE_CONNECTED, ERROR_PIPE_LISTENING, GetLastError, HANDLE,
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
    ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeClientProcessId, PIPE_NOWAIT,
    PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
    SetNamedPipeHandleState,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
};

use super::{ChildEnvironment, ClientError, SupervisorCommand};

const PIPE_PREFIX: &str = r"\\.\pipe\gobby-acp-";
const POLL_INTERVAL_MS: u32 = 1000;
const CONNECT_POLL: Duration = Duration::from_millis(10);

#[derive(Serialize, Deserialize)]
struct LaunchRequest {
    owner: u32,
    argv: Vec<Vec<u16>>,
    env: Vec<(Vec<u16>, Vec<u16>)>,
    cwd: Vec<u16>,
}

#[derive(Serialize, Deserialize)]
enum LaunchReply {
    Spawned { pid: i32 },
    Failed { error: String },
}

/// The watchdog child plus the owner end of its liveness channel.
pub(crate) struct Supervised {
    pub(crate) watchdog: tokio::process::Child,
    _channel: File,
}

fn wide(text: &OsStr) -> Vec<u16> {
    text.encode_wide().collect()
}

fn wide_z(text: &str) -> Vec<u16> {
    OsStr::new(text).encode_wide().chain(Some(0)).collect()
}

/// A protected DACL granting access only to the object's owner (`D:P(A;;GA;;;OW)`).
pub(crate) struct OwnerOnlySecurity {
    descriptor: PSECURITY_DESCRIPTOR,
}

impl OwnerOnlySecurity {
    pub(crate) fn new() -> io::Result<Self> {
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
    pub(crate) fn attributes(&self) -> SECURITY_ATTRIBUTES {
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

fn launch_error(context: &str, error: impl std::fmt::Display) -> ClientError {
    ClientError::Launch(format!("{context}: {error}"))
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

/// Start the watchdog with argv `[exe, dispatch_arg, pipe]`, accept only that
/// watchdog on an owner-only pipe, send the launch request and wait for the PID.
pub(crate) async fn launch(
    command: &SupervisorCommand,
    argv: &[OsString],
    env: &ChildEnvironment,
    cwd: &Path,
) -> Result<Supervised, ClientError> {
    let name = format!("{PIPE_PREFIX}{}", uuid::Uuid::new_v4().simple());
    let pipe = create_pipe(&name).map_err(|error| launch_error("ACP supervisor channel", error))?;
    let mut watchdog = tokio::process::Command::new(&command.executable);
    watchdog
        .arg(&command.dispatch_arg)
        .arg(&name)
        .env_clear()
        .envs(std::env::var_os("SystemRoot").map(|root| ("SystemRoot", root)))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = watchdog
        .spawn()
        .map_err(|error| launch_error("failed to start the ACP supervisor", error))?;
    drop(watchdog);
    let exited =
        || ClientError::Launch("ACP supervisor exited before reporting the provider launch".into());
    loop {
        match connected(&pipe) {
            Ok(true) => break,
            Ok(false) => {}
            Err(error) => {
                let _ = child.kill().await;
                return Err(launch_error("ACP supervisor channel", error));
            }
        }
        if !matches!(child.try_wait(), Ok(None)) {
            return Err(exited());
        }
        tokio::time::sleep(CONNECT_POLL).await;
    }
    let expected = child.id();
    if expected.is_none() || client_pid(&pipe) != expected {
        let _ = child.kill().await;
        return Err(ClientError::Refused(
            "ACP supervisor channel was opened by another process".into(),
        ));
    }
    if let Err(error) = blocking_mode(&pipe) {
        let _ = child.kill().await;
        return Err(launch_error("ACP supervisor channel", error));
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
        let body = serde_json::to_vec(&request)?;
        channel.write_all(&(body.len() as u64).to_be_bytes())?;
        channel.write_all(&body)?;
        let mut reply = Vec::new();
        let mut byte = [0_u8; 1];
        loop {
            match channel.read(&mut byte) {
                Ok(0) => break,
                Ok(_) if byte[0] == b'\n' => break,
                Ok(_) => reply.push(byte[0]),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        Ok((channel, reply))
    })
    .await
    .map_err(|error| launch_error("ACP supervisor exchange", error))?;
    let failure = match exchange {
        Ok((channel, reply)) => match serde_json::from_slice::<LaunchReply>(&reply) {
            Ok(LaunchReply::Spawned { .. }) => {
                return Ok(Supervised {
                    watchdog: child,
                    _channel: channel,
                });
            }
            Ok(LaunchReply::Failed { error }) => {
                launch_error("failed to start the ACP provider", error)
            }
            Err(_) => exited(),
        },
        Err(error) => launch_error("ACP supervisor exchange", error),
    };
    let _ = child.wait().await;
    Err(failure)
}

impl Supervised {
    /// End the watchdog; its kill-on-close job then terminates the provider tree,
    /// as Python's `Popen.terminate` is TerminateProcess on Windows.
    pub(crate) fn terminate(&mut self) {
        let _ = self.watchdog.start_kill();
    }

    pub(crate) fn kill(&mut self) {
        let _ = self.watchdog.start_kill();
    }
}

// ---------------------------------------------------------------------------
// Watchdog process
// ---------------------------------------------------------------------------

fn read_request(channel: &mut File) -> io::Result<Option<LaunchRequest>> {
    let mut length = [0_u8; 8];
    match channel.read_exact(&mut length) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error),
    }
    let length = usize::try_from(u64::from_be_bytes(length))
        .map_err(|_| io::Error::from(io::ErrorKind::InvalidData))?;
    let mut body = vec![0_u8; length];
    match channel.read_exact(&mut body) {
        Ok(()) => Ok(Some(serde_json::from_slice(&body)?)),
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => Ok(None),
        Err(error) => Err(error),
    }
}

fn reply(channel: &mut File, message: &LaunchReply) {
    if let Ok(mut line) = serde_json::to_vec(message) {
        line.push(b'\n');
        let _ = channel.write_all(&line);
    }
}

fn alive(process: &OwnedHandle) -> bool {
    // SAFETY: a valid process handle opened with SYNCHRONIZE. A failed wait counts
    // as exited, so the watchdog cleans up rather than lingering.
    unsafe { WaitForSingleObject(process.as_raw_handle(), 0) == WAIT_TIMEOUT }
}

fn kill_on_close_job() -> io::Result<OwnedHandle> {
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
    // SAFETY: placing this watchdog in its own job; children inherit membership.
    if unsafe { AssignProcessToJobObject(job.as_raw_handle(), GetCurrentProcess()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(job)
}

/// Point the standard handles at NUL and close the inherited provider pipes, so
/// the owner sees EOF once the provider's own copies close.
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

/// Private host dispatch for the independent watchdog. `endpoint` is the owner's
/// pipe name. Returns the process exit code.
pub fn supervisor_main(endpoint: &OsStr) -> Result<i32, ClientError> {
    let name = endpoint
        .to_str()
        .filter(|name| {
            name.strip_prefix(PIPE_PREFIX)
                .is_some_and(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_hexdigit()))
        })
        .ok_or_else(|| ClientError::Launch("invalid ACP supervisor endpoint".into()))?;
    let mut channel = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(name)?;
    let Some(request) = read_request(&mut channel)? else {
        return Ok(0);
    };
    // SAFETY: opening the named owner for SYNCHRONIZE only.
    let Ok(owner) = owned(unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, request.owner) }) else {
        return Ok(0);
    };
    if !alive(&owner) {
        return Ok(0);
    }
    let failed = |channel: &mut File, error: String| {
        reply(channel, &LaunchReply::Failed { error });
        Ok(1)
    };
    let job = match kill_on_close_job() {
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
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => return failed(&mut channel, error.to_string()),
    };
    let provider = i32::try_from(child.id()).unwrap_or(0);
    reply(&mut channel, &LaunchReply::Spawned { pid: provider });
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
    Ok(code)
}
