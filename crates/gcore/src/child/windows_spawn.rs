//! Windows one-shot launch: the target starts suspended in a new process group, joins an
//! unnamed job (kill-on-close unless the tree is survivable), and only then runs. It inherits exactly its three standard handles
//! (a handle list) and runs with exactly the composed environment block. A failed attachment
//! terminates the suspended root before any of its code runs.
//!
//! NEVER COMPILED on any Windows target (rulings §10, ruling 31); see the record.

use std::ffi::{OsStr, OsString, c_void};
use std::fs::File;
use std::io;
use std::os::windows::io::{AsRawHandle, BorrowedHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::ExitStatusExt;
use std::path::Path;
use std::process::ExitStatus;
use std::time::Instant;

use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
    JobObjectBasicAccountingInformation, QueryInformationJobObject, TerminateJobObject,
};
use windows_sys::Win32::System::Threading::{
    CREATE_NEW_PROCESS_GROUP, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT,
    EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess, GetProcessId, INFINITE, PROCESS_INFORMATION,
    ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOEXW, TerminateProcess, WaitForSingleObject,
};

use windows_sys::Win32::System::Console::{
    CTRL_BREAK_EVENT, GenerateConsoleCtrlEvent, GetConsoleProcessList, GetStdHandle,
    STD_ERROR_HANDLE, STD_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
};

use super::ProviderEnvironment;
use super::cleanup::{Output, Streams};
use super::owned::{Pipes, StdioSpec};
use super::run::{ChildError, ChildSpec, RunSpec, SpawnFailure, StopLadder};
use super::teardown::{Stage, stages};
use super::windows::{kill_on_close_job, survivable_job};

mod command;
mod handles;

use command::{
    batch_command_line, command_line, command_prompt, environment_block, program_path, wide_z,
};
pub(super) use handles::null_device;
use handles::{HandleList, inheritable, pipe};

/// `ERROR_DIRECTORY`, CreateProcessW's own answer for a working directory that is not one.
const ERROR_DIRECTORY: i32 = 267;
const CLEANUP_POLL: std::time::Duration = std::time::Duration::from_millis(50);
/// How long a root whose attachment failed may take to end after termination.
const ROOT_DISPOSAL_MS: u32 = 5_000;

/// Attaches a suspended process to its job; replaced only by the attachment-failure test.
pub(super) type Attach = fn(&OwnedHandle, &OwnedHandle) -> io::Result<()>;

/// Makes the job a tree is contained in.
pub(super) type Job = fn() -> io::Result<OwnedHandle>;

/// The program to start, and whether a `.bat` or `.cmd` program may run (see
/// [`ChildSpec::batch_file`]).
pub(super) struct Program<'a> {
    pub(super) path: &'a OsStr,
    pub(super) batch_file: bool,
}

impl<'a> Program<'a> {
    pub(super) fn of(spec: &'a ChildSpec<'_>) -> Self {
        Self {
            path: &spec.program,
            batch_file: spec.batch_file,
        }
    }
}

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
            Program::of(child),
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
    /// that cannot be contained is disposed of before any of its code runs. A batch file the
    /// program allows runs through `cmd.exe` with std's batch quoting.
    pub(super) fn contained(
        program: Program<'_>,
        args: &[OsString],
        cwd: &Path,
        env: &ProviderEnvironment,
        stdio: [OwnedHandle; 3],
        job: Job,
        attach: Attach,
    ) -> Result<Self, SpawnFailure> {
        if !std::fs::metadata(cwd).is_ok_and(|metadata| metadata.is_dir()) {
            return Err(SpawnFailure {
                error: ChildError::CwdNotFound,
                os: Some(ERROR_DIRECTORY),
            });
        }
        let (path, batch) = program_path(program.path, cwd, env, program.batch_file)?;
        let (application, mut command_line) = if batch {
            (command_prompt()?, batch_command_line(&path, args)?)
        } else {
            (wide_z(path.as_os_str())?, command_line(&path, args)?)
        };
        let block = environment_block(env)?;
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
                let os = io::Error::last_os_error().raw_os_error();
                return Err(SpawnFailure {
                    error: match os {
                        Some(2 | 3) => ChildError::ExecutableNotFound,
                        _ => ChildError::LaunchFailed,
                    },
                    os,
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
            return Err(ChildError::ContainmentFailed.into());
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
            Program {
                path: &spec.program,
                batch_file: spec.batch_file,
            },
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

#[cfg(test)]
#[path = "windows_spawn/tests.rs"]
mod tests;
