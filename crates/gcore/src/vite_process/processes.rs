//! What a start or a stop asks of processes it did not start itself.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crate::process_identity::table;

use super::pid_file;

/// Serialize one startup cleanup signal or PID-file removal with the owner's stop.
pub trait CleanupGate: Send + Sync {
    /// Run the action while cleanup is allowed, or return `Interrupted` without running it.
    fn run(&self, action: &mut dyn FnMut() -> io::Result<()>) -> io::Result<()>;
}

/// Reads, signals and waits on other processes.
///
/// Every decision about which pid to signal is made above this trait, so a test can
/// record the signals instead of sending them.
pub trait Processes: Send + Sync {
    /// Whether `pid` is running. A zombie is not.
    fn is_alive(&self, pid: u32) -> bool;
    /// When `pid` started, in seconds since the Unix epoch.
    fn start_time(&self, pid: u32) -> Option<f64>;
    fn cmdline(&self, pid: u32) -> Option<Vec<String>>;
    fn cwd(&self, pid: u32) -> Option<PathBuf>;
    /// Every descendant of `pid`, or `None` when `pid` itself cannot be read.
    fn children_recursive(&self, pid: u32) -> Option<Vec<u32>>;
    /// The pids with a TCP socket listening on `port`, on any address. A process whose
    /// sockets cannot be read is left out.
    fn listening_on(&self, port: u16) -> Vec<u32>;
    /// Ask `pid` to exit. The error kind is `NotFound` when no such process exists.
    fn terminate(&self, pid: u32) -> io::Result<()>;
    /// End `pid` at once. The error kind is `NotFound` when no such process exists.
    fn kill(&self, pid: u32) -> io::Result<()>;
    /// Remove the UI PID record.
    fn remove_pid_file(&self, home: &Path) -> io::Result<()> {
        pid_file::remove(home)
    }
    /// Block this thread for `duration`.
    fn sleep(&self, duration: Duration);
}

pub(super) struct GuardedProcesses {
    pub(super) inner: Arc<dyn Processes>,
    pub(super) gate: Arc<dyn CleanupGate>,
}

impl Processes for GuardedProcesses {
    fn is_alive(&self, pid: u32) -> bool {
        self.inner.is_alive(pid)
    }

    fn start_time(&self, pid: u32) -> Option<f64> {
        self.inner.start_time(pid)
    }

    fn cmdline(&self, pid: u32) -> Option<Vec<String>> {
        self.inner.cmdline(pid)
    }

    fn cwd(&self, pid: u32) -> Option<PathBuf> {
        self.inner.cwd(pid)
    }

    fn children_recursive(&self, pid: u32) -> Option<Vec<u32>> {
        self.inner.children_recursive(pid)
    }

    fn listening_on(&self, port: u16) -> Vec<u32> {
        self.inner.listening_on(port)
    }

    fn terminate(&self, pid: u32) -> io::Result<()> {
        self.gate.run(&mut || self.inner.terminate(pid))
    }

    fn kill(&self, pid: u32) -> io::Result<()> {
        self.gate.run(&mut || self.inner.kill(pid))
    }

    fn remove_pid_file(&self, home: &Path) -> io::Result<()> {
        self.gate.run(&mut || self.inner.remove_pid_file(home))
    }

    fn sleep(&self, duration: Duration) {
        self.inner.sleep(duration);
    }
}

/// The operating system's processes. A pid of 0 or 1 is never signalled.
#[derive(Clone, Copy, Debug)]
pub struct SystemProcesses;

impl Processes for SystemProcesses {
    fn is_alive(&self, pid: u32) -> bool {
        table::is_alive(pid)
    }

    fn start_time(&self, pid: u32) -> Option<f64> {
        table::start_time(pid)
    }

    fn cmdline(&self, pid: u32) -> Option<Vec<String>> {
        table::cmdline(pid)
    }

    fn cwd(&self, pid: u32) -> Option<PathBuf> {
        table::cwd(pid)
    }

    fn children_recursive(&self, pid: u32) -> Option<Vec<u32>> {
        table::children_recursive(pid)
    }

    fn listening_on(&self, port: u16) -> Vec<u32> {
        table::listening_on(port)
    }

    #[cfg(unix)]
    fn terminate(&self, pid: u32) -> io::Result<()> {
        send_signal(signalled_id(pid)?, libc::SIGTERM)
    }

    #[cfg(unix)]
    fn kill(&self, pid: u32) -> io::Result<()> {
        send_signal(signalled_id(pid)?, libc::SIGKILL)
    }

    /// Windows has no request to exit that reaches every process, so this ends it, as
    /// Python's `os.kill(pid, signal.SIGTERM)` does there.
    #[cfg(windows)]
    fn terminate(&self, pid: u32) -> io::Result<()> {
        self.kill(pid)
    }

    #[cfg(windows)]
    fn kill(&self, pid: u32) -> io::Result<()> {
        end_process(pid)
    }

    fn sleep(&self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

/// `id` as the id of a process, or of the group it leads, that may be signalled.
///
/// `kill` reads 0 and everything below it as groups of processes, this process's own
/// among them, and 1 is `init`, whose negative reaches every process of the user.
#[cfg(unix)]
pub(super) fn signalled_id(id: u32) -> io::Result<libc::pid_t> {
    libc::pid_t::try_from(id)
        .ok()
        .filter(|&id| id > 1)
        .ok_or_else(|| io::ErrorKind::InvalidInput.into())
}

/// `target` is an id that [`signalled_id`] returned, or the negative of one for its group.
#[cfg(unix)]
pub(super) fn send_signal(target: libc::pid_t, signal: libc::c_int) -> io::Result<()> {
    // SAFETY: kill takes no pointer.
    if unsafe { libc::kill(target, signal) } == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ESRCH) {
        return Err(io::ErrorKind::NotFound.into());
    }
    Err(error)
}

#[cfg(windows)]
fn end_process(pid: u32) -> io::Result<()> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::ERROR_INVALID_PARAMETER;
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_TERMINATE, TerminateProcess};

    if pid <= 1 {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    // SAFETY: OpenProcess takes no pointer.
    let process = unsafe { OpenProcess(PROCESS_TERMINATE, 0, pid) };
    if process.is_null() {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) {
            return Err(io::ErrorKind::NotFound.into());
        }
        return Err(error);
    }
    // SAFETY: the call succeeded, so the handle is open and nothing else owns it.
    let process = unsafe { OwnedHandle::from_raw_handle(process) };
    // SAFETY: the handle is open and may be used to end the process.
    if unsafe { TerminateProcess(process.as_raw_handle(), 1) } != 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    // An ended process that someone still holds a handle to is refused.
    if !table::is_alive(pid) {
        return Err(io::ErrorKind::NotFound.into());
    }
    Err(error)
}

/// A process as it was when it was found. Its pid may go to another one later.
#[derive(Clone, Copy, Debug)]
pub(super) struct Found {
    pub(super) pid: u32,
    pub(super) started: Option<f64>,
}

/// What became of a [`Found`] process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Fate {
    Running,
    /// It has exited. Another process may have its pid.
    Exited,
    /// A process runs with its pid, and a start time that cannot be read leaves open whether
    /// it is this one.
    Unknown,
}

impl Found {
    pub(super) fn new(processes: &dyn Processes, pid: u32) -> Self {
        Self {
            pid,
            started: processes.start_time(pid),
        }
    }

    /// The descendants of `pid`, or `None` when it cannot be read.
    pub(super) fn descendants(processes: &dyn Processes, pid: u32) -> Option<Vec<Self>> {
        let pids = processes.children_recursive(pid)?;
        Some(
            pids.into_iter()
                .map(|pid| Self::new(processes, pid))
                .collect(),
        )
    }

    /// Whether it still runs, as psutil 6.1.1 compares it (`Process.is_running` and `__eq__`,
    /// `psutil/__init__.py:622-636` and `:430-450`): a process that got its pid is not it,
    /// however soon it started. Unlike there, two missing start times are not equal.
    pub(super) fn is_running(&self, processes: &dyn Processes) -> bool {
        self.fate(processes) == Fate::Running
    }

    pub(super) fn fate(&self, processes: &dyn Processes) -> Fate {
        // This comes first, so a process that exits in between reads as exited.
        let now = processes.start_time(self.pid);
        if !processes.is_alive(self.pid) {
            return Fate::Exited;
        }
        match (self.started, now) {
            (Some(then), Some(now)) if then == now => Fate::Running,
            (Some(_), Some(_)) => Fate::Exited,
            _ => Fate::Unknown,
        }
    }
}

/// `_is_gobby_ui_process` (`src/gobby/cli/utils_ui.py:141-153`): whether `pid` reads as a
/// web UI server that runs in `web_dir`, or in any folder when that is `None`.
pub(super) fn is_ui_server(processes: &dyn Processes, pid: u32, web_dir: Option<&Path>) -> bool {
    let (Some(cmdline), Some(cwd)) = (processes.cmdline(pid), processes.cwd(pid)) else {
        return false;
    };
    if web_dir.is_some_and(|web_dir| resolved(&cwd) != resolved(web_dir)) {
        return false;
    }
    let cmdline = cmdline.join(" ").to_lowercase();
    let npm_run_dev = ["npm", "run", "dev"]
        .iter()
        .all(|word| cmdline.contains(word));
    npm_run_dev || cmdline.contains("vite")
}

fn resolved(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_owned())
}
