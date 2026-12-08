//! Windows one-shot launch: the target starts suspended in a new process group, joins an
//! unnamed job (kill-on-close unless the tree is survivable), and only then runs. It inherits exactly its three standard handles
//! (a handle list) and runs with exactly the composed environment block. A failed attachment
//! terminates the suspended root before any of its code runs.
//!
//! NEVER COMPILED on any Windows target (rulings §10, ruling 31); see the record.

use std::ffi::{OsStr, OsString, c_void};
use std::fs::File;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, BorrowedHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::ExitStatusExt;
use std::path::Path;
use std::process::ExitStatus;
use std::time::Instant;

use windows_sys::Win32::Foundation::{
    GENERIC_READ, GENERIC_WRITE, HANDLE, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE,
    SetHandleInformation, WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
    JobObjectBasicAccountingInformation, QueryInformationJobObject, TerminateJobObject,
};
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::Threading::{
    CREATE_NEW_PROCESS_GROUP, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT,
    DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess, GetProcessId,
    INFINITE, InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
    PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROCESS_INFORMATION, ResumeThread, STARTF_USESTDHANDLES,
    STARTUPINFOEXW, TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject,
};

use windows_sys::Win32::System::Console::{
    CTRL_BREAK_EVENT, GenerateConsoleCtrlEvent, GetConsoleProcessList, GetStdHandle,
    STD_ERROR_HANDLE, STD_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
};

use super::cleanup::{Output, Streams};
use super::owned::{Pipes, StdioSpec};
use super::run::{ChildError, ChildSpec, RunSpec, StopLadder};
use super::teardown::{Stage, stages};
use super::windows::{kill_on_close_job, survivable_job};
use super::{LookupMode, ProviderEnvironment, resolve_executable};

const CLEANUP_POLL: std::time::Duration = std::time::Duration::from_millis(50);
/// How long a root whose attachment failed may take to end after termination.
const ROOT_DISPOSAL_MS: u32 = 5_000;

/// Attaches a suspended process to its job; replaced only by the attachment-failure test.
pub(super) type Attach = fn(&OwnedHandle, &OwnedHandle) -> io::Result<()>;

/// Makes the job a tree is contained in.
pub(super) type Job = fn() -> io::Result<OwnedHandle>;

pub(super) fn attach_to_job(job: &OwnedHandle, process: &OwnedHandle) -> io::Result<()> {
    // SAFETY: both handles are owned and open.
    if unsafe { AssignProcessToJobObject(job.as_raw_handle(), process.as_raw_handle()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// A contained one-shot child: its root process and the job holding its whole tree.
pub(super) struct OneShot {
    process: OwnedHandle,
    job: OwnedHandle,
    status: Option<ExitStatus>,
}

/// Blocks until the root process exits.
pub(super) struct ExitWaiter(Option<OwnedHandle>);

impl ExitWaiter {
    pub(super) fn wait(self) -> bool {
        self.0.is_some_and(|process| {
            // SAFETY: the duplicated handle is owned and open.
            unsafe { WaitForSingleObject(process.as_raw_handle(), INFINITE) == WAIT_OBJECT_0 }
        })
    }
}

impl OneShot {
    /// Windows `Return` follows `AwaitEof`, so `return_at_exit` is always false here.
    pub(super) fn spawn(
        spec: &RunSpec<'_>,
        _return_at_exit: bool,
    ) -> Result<(Self, Streams), ChildError> {
        Self::spawn_with(spec, attach_to_job)
    }

    pub(super) fn spawn_with(
        spec: &RunSpec<'_>,
        attach: Attach,
    ) -> Result<(Self, Streams), ChildError> {
        let child = &spec.child;
        let (child_stdin, parent_stdin) = if spec.stdin.is_some() {
            let (read, write) = pipe().map_err(|_| ChildError::IoFailed)?;
            (read, Some(write))
        } else {
            (null_device().map_err(|_| ChildError::IoFailed)?, None)
        };
        let (parent_stdout, child_stdout) = pipe().map_err(|_| ChildError::IoFailed)?;
        let (parent_stderr, child_stderr) = pipe().map_err(|_| ChildError::IoFailed)?;
        let tree = Self::contained(
            &child.program,
            &child.args,
            &child.cwd,
            &child.environment(),
            [child_stdin, child_stdout, child_stderr],
            kill_on_close_job,
            attach,
        )?;
        let file = |handle: OwnedHandle| File::from(handle);
        let streams = Streams {
            stdin: parent_stdin.map(file),
            stdout: Output::Pipe(file(parent_stdout)),
            stderr: Output::Pipe(file(parent_stderr)),
        };
        Ok((tree, streams))
    }

    /// Starts `program` suspended in a new process group with exactly `env`, in `cwd`,
    /// inheriting exactly `stdio` (input, output, error) and nothing else, attaches it to a
    /// fresh job from `job`, then resumes it. The caller is never a member of the job. A root
    /// that cannot be contained is disposed of before any of its code runs.
    pub(super) fn contained(
        program: &OsStr,
        args: &[OsString],
        cwd: &Path,
        env: &ProviderEnvironment,
        stdio: [OwnedHandle; 3],
        job: Job,
        attach: Attach,
    ) -> Result<Self, ChildError> {
        if !std::fs::metadata(cwd).is_ok_and(|metadata| metadata.is_dir()) {
            return Err(ChildError::CwdNotFound);
        }
        let program = program_path(program, cwd, env)?;
        let mut command_line = command_line(&program, args)?;
        let block = environment_block(env)?;
        let application = wide_z(program.as_os_str())?;
        let cwd = wide_z(cwd.as_os_str())?;
        let job = job().map_err(|_| ChildError::ContainmentFailed)?;
        for handle in &stdio {
            inheritable(handle).map_err(|_| ChildError::IoFailed)?;
        }
        let inherited: [HANDLE; 3] = [
            stdio[0].as_raw_handle(),
            stdio[1].as_raw_handle(),
            stdio[2].as_raw_handle(),
        ];
        let attributes = HandleList::new(&inherited).map_err(|_| ChildError::LaunchFailed)?;

        // SAFETY: zeroed is valid for these plain structs; every pointer passed below stays
        // alive until CreateProcessW returns.
        let (process, thread) = unsafe {
            let mut startup: STARTUPINFOEXW = std::mem::zeroed();
            startup.StartupInfo.cb = u32::try_from(size_of::<STARTUPINFOEXW>()).unwrap_or(0);
            startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
            startup.StartupInfo.hStdInput = inherited[0];
            startup.StartupInfo.hStdOutput = inherited[1];
            startup.StartupInfo.hStdError = inherited[2];
            startup.lpAttributeList = attributes.list();
            let mut information: PROCESS_INFORMATION = std::mem::zeroed();
            let created = windows_sys::Win32::System::Threading::CreateProcessW(
                application.as_ptr(),
                command_line.as_mut_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                1,
                CREATE_SUSPENDED
                    | CREATE_NEW_PROCESS_GROUP
                    | CREATE_UNICODE_ENVIRONMENT
                    | EXTENDED_STARTUPINFO_PRESENT,
                block.as_ptr().cast::<c_void>(),
                cwd.as_ptr(),
                (&raw const startup).cast(),
                &mut information,
            );
            if created == 0 {
                return Err(match io::Error::last_os_error().raw_os_error() {
                    Some(2 | 3) => ChildError::ExecutableNotFound,
                    _ => ChildError::LaunchFailed,
                });
            }
            (
                OwnedHandle::from_raw_handle(information.hProcess),
                OwnedHandle::from_raw_handle(information.hThread),
            )
        };
        drop(attributes);
        drop(stdio);

        // The root has run no code yet: contain it, or dispose of it unrun.
        let contained = attach(&job, &process).is_ok()
            // SAFETY: the thread handle is owned and open.
            && unsafe { ResumeThread(thread.as_raw_handle()) } != u32::MAX;
        if !contained {
            // SAFETY: the process handle is owned and open.
            unsafe {
                TerminateJobObject(job.as_raw_handle(), 1);
                TerminateProcess(process.as_raw_handle(), 1);
                WaitForSingleObject(process.as_raw_handle(), ROOT_DISPOSAL_MS);
            }
            return Err(ChildError::ContainmentFailed);
        }
        Ok(Self {
            process,
            job,
            status: None,
        })
    }

    /// The root's pid, informational only.
    pub(super) fn pid(&self) -> i32 {
        // SAFETY: the process handle is owned and open.
        i32::try_from(unsafe { GetProcessId(self.process.as_raw_handle()) }).unwrap_or(0)
    }

    /// Waits up to `millis` for the root to exit.
    pub(super) fn root_exited_within(&self, millis: u32) -> bool {
        // SAFETY: the process handle is owned and open.
        unsafe { WaitForSingleObject(self.process.as_raw_handle(), millis) == WAIT_OBJECT_0 }
    }

    pub(super) fn exit_waiter(&self) -> ExitWaiter {
        ExitWaiter(self.process.try_clone().ok())
    }

    pub(super) fn reap(&mut self) -> Option<ExitStatus> {
        if self.status.is_none() {
            let mut code = 0_u32;
            // SAFETY: the process handle is owned and open; `code` is a valid out-parameter.
            let exited = unsafe {
                WaitForSingleObject(self.process.as_raw_handle(), 0) == WAIT_OBJECT_0
                    && GetExitCodeProcess(self.process.as_raw_handle(), &mut code) != 0
            };
            if exited {
                self.status = Some(ExitStatus::from_raw(code));
            }
        }
        self.status
    }

    /// The root has exited and its job holds no process.
    pub(super) fn tree_gone(&self) -> bool {
        self.status.is_some() && active_processes(&self.job) == Some(0)
    }

    /// Runs `ladder`'s stages: a graceful ladder sends `CTRL_BREAK_EVENT` to the tree's own
    /// console group, when this process shares a console with the root, and waits its grace;
    /// then the job is terminated and the force grace waits for it to empty. Whether the tree
    /// was confirmed gone within those budgets.
    pub(super) fn stop(&mut self, ladder: StopLadder) -> bool {
        let group = self.console_group();
        for stage in stages(ladder, group.is_some()) {
            match stage {
                Stage::Break => {
                    if let Some(group) = group {
                        // SAFETY: a break to one nonzero process group, the tree's own.
                        unsafe {
                            GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, group);
                        }
                    }
                }
                Stage::Wait(grace) => {
                    if self.gone_within(grace) {
                        return true;
                    }
                }
                Stage::Force => {
                    // SAFETY: the job handle is owned and open.
                    unsafe {
                        TerminateJobObject(self.job.as_raw_handle(), 1);
                    }
                }
                Stage::Settle(grace) => return self.gone_within(grace),
            }
        }
        false
    }

    /// Whether the tree is gone, checked until `budget` passes.
    fn gone_within(&mut self, budget: std::time::Duration) -> bool {
        let deadline = Instant::now() + budget;
        loop {
            self.reap();
            if self.tree_gone() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(CLEANUP_POLL);
        }
    }

    /// The root's process group, which `CREATE_NEW_PROCESS_GROUP` numbered with the root's pid,
    /// when the root is attached to this process's console; `None` without a console, for a
    /// root that is gone, and never group 0, which would break every process on the console.
    fn console_group(&self) -> Option<u32> {
        // SAFETY: the process handle is owned and open.
        let root = unsafe { GetProcessId(self.process.as_raw_handle()) };
        if root == 0 {
            return None;
        }
        let mut attached = vec![0_u32; 64];
        loop {
            let capacity = u32::try_from(attached.len()).ok()?;
            // SAFETY: the buffer holds `capacity` process ids; zero means no console.
            let count = unsafe { GetConsoleProcessList(attached.as_mut_ptr(), capacity) };
            if count == 0 {
                return None;
            }
            let count = usize::try_from(count).ok()?;
            if count <= attached.len() {
                attached.truncate(count);
                return attached.contains(&root).then_some(root);
            }
            attached.resize(count, 0);
        }
    }

    /// Keep forcing the job after a budget overrun until the tree is gone; the root's status.
    pub(super) fn finish(mut self) -> Option<ExitStatus> {
        while !self.tree_gone() {
            // SAFETY: the job handle is owned and open.
            unsafe {
                TerminateJobObject(self.job.as_raw_handle(), 1);
            }
            self.reap();
            std::thread::sleep(CLEANUP_POLL);
        }
        self.status
    }

    /// Launch an owned child's `spec` in a job without kill-on-close, so the tree outlives this
    /// process, with each stream wired as the spec says.
    pub(super) fn survivable(spec: ChildSpec<'_>) -> Result<(Self, Pipes), ChildError> {
        let env = spec.environment();
        let [stdin, stdout, stderr] = spec.stdio;
        let (child_stdin, parent_stdin) = child_end(stdin, STD_INPUT_HANDLE, true)?;
        let (child_stdout, parent_stdout) = child_end(stdout, STD_OUTPUT_HANDLE, false)?;
        let (child_stderr, parent_stderr) = child_end(stderr, STD_ERROR_HANDLE, false)?;
        let tree = Self::contained(
            &spec.program,
            &spec.args,
            &spec.cwd,
            &env,
            [child_stdin, child_stdout, child_stderr],
            survivable_job,
            attach_to_job,
        )?;
        let pipes = (
            parent_stdin.map(std::process::ChildStdin::from),
            parent_stdout.map(std::process::ChildStdout::from),
            parent_stderr.map(std::process::ChildStderr::from),
        );
        Ok((tree, pipes))
    }

    /// Whether the root has exited.
    pub(super) fn survey(&mut self) -> bool {
        self.root_exited_within(0)
    }

    /// Give up the tree: its job has no kill-on-close, so closing the handles leaves it running.
    pub(super) fn release(self) {}
}

/// The child's end of one owned-child stream and, for a pipe, the parent's end. `input` says
/// which way a pipe runs.
fn child_end(
    spec: StdioSpec,
    id: STD_HANDLE,
    input: bool,
) -> Result<(OwnedHandle, Option<OwnedHandle>), ChildError> {
    let child = match spec {
        StdioSpec::Piped => {
            let (read, write) = pipe().map_err(|_| ChildError::IoFailed)?;
            return Ok(if input {
                (read, Some(write))
            } else {
                (write, Some(read))
            });
        }
        StdioSpec::Null => null_device(),
        StdioSpec::File(file) => Ok(OwnedHandle::from(file)),
        StdioSpec::Inherit => {
            // SAFETY: reading this process's standard handle; it is duplicated, not taken.
            let raw = unsafe { GetStdHandle(id) };
            if raw.is_null() || raw == INVALID_HANDLE_VALUE {
                null_device()
            } else {
                // SAFETY: the standard handle stays open for this borrow.
                unsafe { BorrowedHandle::borrow_raw(raw) }.try_clone_to_owned()
            }
        }
    };
    child
        .map(|child| (child, None))
        .map_err(|_| ChildError::IoFailed)
}

fn active_processes(job: &OwnedHandle) -> Option<u32> {
    // SAFETY: zeroed is valid for the struct, and its exact size is passed.
    unsafe {
        let mut information: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = std::mem::zeroed();
        let size = u32::try_from(size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>()).ok()?;
        let queried = QueryInformationJobObject(
            job.as_raw_handle(),
            JobObjectBasicAccountingInformation,
            (&raw mut information).cast(),
            size,
            std::ptr::null_mut(),
        );
        (queried != 0).then_some(information.ActiveProcesses)
    }
}

/// A one-entry attribute list naming the exact handles the child inherits.
struct HandleList {
    buffer: Vec<u8>,
}

impl HandleList {
    fn new(handles: &[HANDLE]) -> io::Result<Self> {
        let mut size = 0_usize;
        // SAFETY: a null list with a size out-parameter only reports the required size.
        unsafe {
            InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut size);
        }
        let mut buffer = vec![0_u8; size];
        let list: LPPROC_THREAD_ATTRIBUTE_LIST = buffer.as_mut_ptr().cast();
        // SAFETY: `buffer` holds `size` bytes; `handles` outlives the list's use in
        // CreateProcessW because the caller keeps both alive until it returns.
        unsafe {
            if InitializeProcThreadAttributeList(list, 1, 0, &mut size) == 0 {
                return Err(io::Error::last_os_error());
            }
            let updated = UpdateProcThreadAttribute(
                list,
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                handles.as_ptr().cast(),
                size_of_val(handles),
                std::ptr::null_mut(),
                std::ptr::null(),
            );
            if updated == 0 {
                let error = io::Error::last_os_error();
                DeleteProcThreadAttributeList(list);
                return Err(error);
            }
        }
        Ok(Self { buffer })
    }

    fn list(&self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.buffer.as_ptr().cast_mut().cast()
    }
}

impl Drop for HandleList {
    fn drop(&mut self) {
        // SAFETY: the list was initialized in `new`.
        unsafe { DeleteProcThreadAttributeList(self.list()) }
    }
}

/// A pipe as (read end, write end), neither inheritable.
fn pipe() -> io::Result<(OwnedHandle, OwnedHandle)> {
    let mut read: HANDLE = std::ptr::null_mut();
    let mut write: HANDLE = std::ptr::null_mut();
    // SAFETY: both out-parameters are valid; null attributes make the ends non-inheritable.
    unsafe {
        if CreatePipe(&mut read, &mut write, std::ptr::null(), 0) == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((
            OwnedHandle::from_raw_handle(read),
            OwnedHandle::from_raw_handle(write),
        ))
    }
}

pub(super) fn null_device() -> io::Result<OwnedHandle> {
    let name: Vec<u16> = "NUL\0".encode_utf16().collect();
    let attributes = SECURITY_ATTRIBUTES {
        nLength: u32::try_from(size_of::<SECURITY_ATTRIBUTES>()).unwrap_or(0),
        lpSecurityDescriptor: std::ptr::null_mut(),
        bInheritHandle: 0,
    };
    // SAFETY: the name is NUL-terminated and the attributes are valid.
    let handle = unsafe {
        CreateFileW(
            name.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            &attributes,
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: CreateFileW returned a fresh handle this function now owns.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

pub(super) fn inheritable(handle: &OwnedHandle) -> io::Result<()> {
    // SAFETY: the handle is owned and open.
    if unsafe {
        SetHandleInformation(
            handle.as_raw_handle(),
            HANDLE_FLAG_INHERIT,
            HANDLE_FLAG_INHERIT,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// The absolute program: a literal absolute path, or the first absolute match in the child's
/// own `PATH`. No current-directory or relative entry is searched.
fn program_path(
    program: &OsStr,
    cwd: &Path,
    env: &ProviderEnvironment,
) -> Result<std::path::PathBuf, ChildError> {
    if program.is_empty() {
        return Err(ChildError::InvalidSpec);
    }
    let path = env
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case("PATH"))
        .map(|(_, value)| value.as_os_str());
    let resolved = resolve_executable(program, cwd, path, LookupMode::AbsolutePathOnly)
        .ok_or(ChildError::ExecutableNotFound)?;
    let resolved = std::path::PathBuf::from(resolved);
    let extension = resolved
        .extension()
        .map(|extension| extension.to_ascii_lowercase());
    // Batch files reparse their arguments through cmd.exe; callers launch cmd.exe explicitly.
    if matches!(extension.as_deref(), Some(name) if name == "bat" || name == "cmd") {
        return Err(ChildError::InvalidSpec);
    }
    if !resolved.is_file() {
        return Err(ChildError::ExecutableNotFound);
    }
    Ok(resolved)
}

fn wide_z(text: &OsStr) -> Result<Vec<u16>, ChildError> {
    let mut wide: Vec<u16> = text.encode_wide().collect();
    if wide.contains(&0) {
        return Err(ChildError::InvalidSpec);
    }
    wide.push(0);
    Ok(wide)
}

/// The command line by the Microsoft C runtime's parsing rules: the program quoted whole, each
/// argument quoted when empty or holding a space, a tab or a quote, with backslashes doubled
/// only before a quote.
pub(super) fn command_line(program: &Path, args: &[OsString]) -> Result<Vec<u16>, ChildError> {
    let program: Vec<u16> = program.as_os_str().encode_wide().collect();
    if program.contains(&u16::from(b'"')) || program.contains(&0) {
        return Err(ChildError::InvalidSpec);
    }
    let mut line = vec![u16::from(b'"')];
    line.extend(&program);
    line.push(u16::from(b'"'));
    for arg in args {
        let arg: Vec<u16> = arg.encode_wide().collect();
        if arg.contains(&0) {
            return Err(ChildError::InvalidSpec);
        }
        line.push(u16::from(b' '));
        let quote = arg.is_empty()
            || arg
                .iter()
                .any(|unit| [u16::from(b' '), u16::from(b'\t'), u16::from(b'"')].contains(unit));
        if !quote {
            line.extend(&arg);
            continue;
        }
        line.push(u16::from(b'"'));
        let mut backslashes = 0_usize;
        for unit in arg {
            if unit == u16::from(b'\\') {
                backslashes += 1;
                continue;
            }
            let repeat = if unit == u16::from(b'"') {
                backslashes * 2 + 1
            } else {
                backslashes
            };
            line.extend(std::iter::repeat_n(u16::from(b'\\'), repeat));
            line.push(unit);
            backslashes = 0;
        }
        line.extend(std::iter::repeat_n(u16::from(b'\\'), backslashes * 2));
        line.push(u16::from(b'"'));
    }
    line.push(0);
    Ok(line)
}

/// The Unicode environment block: `key=value` entries sorted without case, each NUL-terminated,
/// then a final NUL. Keys are nonempty and hold no `=` past their first unit.
pub(super) fn environment_block(env: &ProviderEnvironment) -> Result<Vec<u16>, ChildError> {
    let mut entries: Vec<(Vec<u16>, Vec<u16>)> = env
        .iter()
        .map(|(key, value)| (key.encode_wide().collect(), value.encode_wide().collect()))
        .collect();
    let upper = |key: &[u16]| -> Vec<u16> {
        String::from_utf16_lossy(key)
            .to_uppercase()
            .encode_utf16()
            .collect()
    };
    entries.sort_by_cached_key(|(key, _)| upper(key));
    let mut block = Vec::new();
    for (key, value) in entries {
        let bad_key = key.is_empty()
            || key.contains(&0)
            || key.iter().skip(1).any(|unit| *unit == u16::from(b'='));
        if bad_key || value.contains(&0) {
            return Err(ChildError::InvalidSpec);
        }
        block.extend(key);
        block.push(u16::from(b'='));
        block.extend(value);
        block.push(0);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    Ok(block)
}

#[cfg(test)]
#[path = "windows_spawn/tests.rs"]
mod tests;
