//! Per-OS glue for the singleton: prior-PID liveness, boot identity selection and
//! owner-only opens. The policy functions are pure and host-independent so every host
//! tests the Windows rules; only the observations call into the OS.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;

/// What the host can establish about a recorded PID.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcessObservation {
    /// No such process.
    Gone,
    /// The process exited but its record remains (a Unix zombie or a signaled Windows object).
    Exited,
    /// The process is running.
    Live,
    /// Absence could not be established, for example on access denial.
    Indeterminate,
}

/// Whether a prior PID blocks a fresh claim. Only established absence or exit admits.
pub fn blocks_claim(observation: ProcessObservation) -> bool {
    matches!(
        observation,
        ProcessObservation::Live | ProcessObservation::Indeterminate
    )
}

/// Selects the singleton boot identity. Python's selector reads Linux `boot_id` or the
/// macOS boot time and has nothing for Windows, which therefore always reports
/// `boot:unknown` regardless of what the host could provide.
pub fn select_boot_identity(windows: bool, native: &str) -> &str {
    if windows { "boot:unknown" } else { native }
}

/// Observes a PID other than this process's own.
#[cfg(unix)]
pub(super) fn observe(pid: u32) -> ProcessObservation {
    let Ok(pid) = i32::try_from(pid) else {
        return ProcessObservation::Gone;
    };
    native_status(pid).unwrap_or_else(|| signal_probe(pid))
}

/// Linux: the state field follows the last `)` of `/proc/<pid>/stat`; `Z` is a zombie.
#[cfg(target_os = "linux")]
fn native_status(pid: i32) -> Option<ProcessObservation> {
    let stat = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
    let close = stat.iter().rposition(|byte| *byte == b')')?;
    let state = stat[close + 1..]
        .iter()
        .find(|byte| !byte.is_ascii_whitespace())?;
    Some(if *state == b'Z' {
        ProcessObservation::Exited
    } else {
        ProcessObservation::Live
    })
}

/// macOS: `SZOMB` is a zombie. Darwin reports ESRCH for an exited, unreaped leader while
/// `kill(pid, 0)` still succeeds (see `lifecycle/backend/child.rs`), so ESRCH is gone.
#[cfg(target_os = "macos")]
fn native_status(pid: i32) -> Option<ProcessObservation> {
    // SAFETY: proc_bsdinfo is a C POD struct; proc_pidinfo receives its exact size
    // and a writable pointer that lives through the call.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let read =
        unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size) };
    let error = io::Error::last_os_error();
    if read == size {
        return Some(if info.pbi_status == libc::SZOMB {
            ProcessObservation::Exited
        } else {
            ProcessObservation::Live
        });
    }
    (read <= 0 && error.raw_os_error() == Some(libc::ESRCH)).then_some(ProcessObservation::Gone)
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn native_status(_pid: i32) -> Option<ProcessObservation> {
    None
}

/// Fallback when status data is missing or unusable: only ESRCH establishes absence.
#[cfg(unix)]
fn signal_probe(pid: i32) -> ProcessObservation {
    // SAFETY: signal 0 tests existence/permission without delivering a signal.
    if unsafe { libc::kill(pid, 0) } == 0 {
        return ProcessObservation::Live;
    }
    if io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
        ProcessObservation::Gone
    } else {
        ProcessObservation::Indeterminate
    }
}

/// Windows: a signaled process object has exited; an unknown PID is gone.
#[cfg(windows)]
pub(super) fn observe(pid: u32) -> ProcessObservation {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::{ERROR_INVALID_PARAMETER, WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };

    // SAFETY: OpenProcess takes plain values and returns an owned handle or null.
    let raw = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            pid,
        )
    };
    if raw.is_null() {
        return if io::Error::last_os_error().raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32)
        {
            ProcessObservation::Gone
        } else {
            ProcessObservation::Indeterminate
        };
    }
    // SAFETY: raw is a valid process handle this call owns; OwnedHandle closes it once.
    let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
    // SAFETY: the handle stays open through this zero-timeout wait.
    match unsafe { WaitForSingleObject(handle.as_raw_handle(), 0) } {
        WAIT_OBJECT_0 => ProcessObservation::Exited,
        WAIT_TIMEOUT => ProcessObservation::Live,
        _ => ProcessObservation::Indeterminate,
    }
}

/// Sets owner-only creation mode on Unix. Windows keeps the home directory's ACL, and std
/// opens Windows handles non-inheritable.
pub(super) fn owner_only(options: &mut OpenOptions) -> &mut OpenOptions {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600)
    }
    #[cfg(windows)]
    {
        options
    }
}

/// Opens an existing file for reading without following a final symlink or blocking on a FIFO.
pub(super) fn open_regular_read(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        // FILE_FLAG_OPEN_REPARSE_POINT: open a reparse point itself, never its target.
        options.custom_flags(0x0020_0000);
    }
    options.open(path)
}
