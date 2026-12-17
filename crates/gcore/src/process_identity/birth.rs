//! Birth identity: the name and start time that tell one process from a later one that
//! reuses its pid. Both follow psutil, because Python recorded them in terminal context.

use serde_json::Value;

/// The name and Unix birth timestamp of a live process.
#[derive(Debug, Clone, PartialEq)]
pub struct ProcessBirthIdentity {
    pub name: String,
    pub created_at: f64,
}

impl ProcessBirthIdentity {
    /// Same name, and start times less than one second apart.
    fn matches(&self, recorded_time: f64, recorded_name: &str) -> bool {
        // A NaN record compares false, so it refuses.
        (self.created_at - recorded_time).abs() < 1.0 && self.name == recorded_name
    }
}

/// Inspect a live process. Missing and unreadable processes have no verified identity.
pub fn process_birth_identity(pid: u32) -> Option<ProcessBirthIdentity> {
    if pid == 0 {
        return None;
    }
    platform::birth_identity(pid)
}

/// Compare a process with the values recorded in terminal context.
pub fn process_matches_record(
    pid: u32,
    recorded_time: Option<&Value>,
    recorded_name: Option<&str>,
) -> bool {
    let (Some(time), Some(name)) = (recorded_time.and_then(recorded_seconds), recorded_name) else {
        return false;
    };
    process_birth_identity(pid).is_some_and(|identity| identity.matches(time, name))
}

/// Whether the process that recorded this start time still runs. A process that exists
/// but cannot be inspected counts as running, as in Python's `recorded_process_is_alive`.
pub fn recorded_process_is_alive(pid: u32, recorded_time: f64) -> bool {
    match process_birth_identity(pid) {
        Some(identity) => (identity.created_at - recorded_time).abs() < 1.0,
        None => pid != 0 && platform::exists(pid),
    }
}

/// Terminate `pid` only while it is still the recorded process. Returns whether the
/// request was delivered.
///
/// Linux and Windows check and act through one process handle, so a reused pid cannot
/// receive the request. macOS has no such handle and signals right after the check.
pub fn terminate_matching_process(
    pid: u32,
    recorded_time: Option<&Value>,
    recorded_name: Option<&str>,
) -> bool {
    let (Some(time), Some(name)) = (recorded_time.and_then(recorded_seconds), recorded_name) else {
        return false;
    };
    pid != 0 && platform::terminate_if(pid, |identity| identity.matches(time, name))
}

/// A recorded start time: a number, or a string holding one. Booleans are refused.
fn recorded_seconds(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

/// Signal one verified Unix process. Linux requires a kernel handle for this operation.
/// Darwin checks immediately before signaling, but cannot bind the checked birth to kill(2).
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn signal_verified_unix_process(pid: u32, force: bool, verify: impl Fn() -> bool) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    let signal = if force { libc::SIGKILL } else { libc::SIGTERM };
    pid > 0 && platform::signal_if(pid, signal, verify, false)
}

/// psutil's name rule on Unix: the kernel truncates names, so a name of 15 or more
/// characters becomes the basename of `argv[0]` when that basename extends it.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn extended_name(name: String, argv0: Option<String>) -> String {
    if name.chars().count() < 15 {
        return name;
    }
    argv0
        .and_then(|argv0| argv0.rsplit('/').next().map(str::to_owned))
        .filter(|basename| basename.starts_with(&name))
        .unwrap_or(name)
}

/// Signal 0 checks for the process without touching it. Only `ESRCH` proves it is gone.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn signal_zero_finds(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // SAFETY: kill takes plain integers, and signal 0 delivers nothing.
    let sent = unsafe { libc::kill(pid, 0) } == 0;
    sent || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn send_sigterm(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // SAFETY: kill takes plain integers; callers pass a nonzero pid, so this names one process.
    unsafe { libc::kill(pid, libc::SIGTERM) == 0 }
}

#[cfg(target_os = "linux")]
mod platform {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

    use super::{ProcessBirthIdentity, extended_name, send_sigterm};

    pub(super) use super::signal_zero_finds as exists;

    pub(super) fn birth_identity(pid: u32) -> Option<ProcessBirthIdentity> {
        let stat = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
        let stat = String::from_utf8_lossy(&stat);
        let (name, _) = super::super::parse_stat(&stat)?;
        let mut fields = stat.get(stat.rfind(')')? + 1..)?.split_whitespace();
        // An exited process keeps its stat file until it is reaped.
        if matches!(fields.next()?, "Z" | "X" | "x") {
            return None;
        }
        // The state is field 3 and the start time is field 22.
        let started: f64 = fields.nth(18)?.parse().ok()?;
        // SAFETY: sysconf takes a plain constant and returns -1 on failure.
        let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        if ticks <= 0 {
            return None;
        }
        let argv0 = std::fs::read(format!("/proc/{pid}/cmdline"))
            .ok()
            .and_then(|bytes| argv0(&String::from_utf8_lossy(&bytes)));
        Some(ProcessBirthIdentity {
            name: extended_name(name, argv0),
            created_at: started / ticks as f64 + boot_time()?,
        })
    }

    /// The first argument as psutil splits it: on NUL, or on spaces when the process
    /// rewrote its command line without NUL separators.
    fn argv0(cmdline: &str) -> Option<String> {
        if cmdline.is_empty() {
            return None;
        }
        let first = match cmdline.strip_suffix('\0') {
            Some(body) if body.contains('\0') => body.split('\0').next(),
            Some(body) => body.split(' ').next(),
            None => cmdline.split(' ').next(),
        };
        first.map(str::to_owned)
    }

    /// The kernel's boot time in Unix seconds.
    fn boot_time() -> Option<f64> {
        std::fs::read_to_string("/proc/stat")
            .ok()?
            .lines()
            .find_map(|line| line.strip_prefix("btime"))?
            .trim()
            .parse()
            .ok()
    }

    pub(super) fn terminate_if(pid: u32, matches: impl Fn(&ProcessBirthIdentity) -> bool) -> bool {
        let verified = || birth_identity(pid).is_some_and(|identity| matches(&identity));
        let Ok(raw_pid) = libc::pid_t::try_from(pid) else {
            return false;
        };
        signal_if(raw_pid, libc::SIGTERM, verified, true)
    }

    pub(super) fn signal_if(
        raw_pid: libc::pid_t,
        signal: libc::c_int,
        verified: impl Fn() -> bool,
        allow_legacy_term: bool,
    ) -> bool {
        // SAFETY: pidfd_open takes a pid and a zero flags word and returns a new descriptor.
        let opened = unsafe { libc::syscall(libc::SYS_pidfd_open, raw_pid, 0) };
        if opened < 0 {
            // Kernels before 5.3 have no pidfd. Every other failure refuses.
            let error = std::io::Error::last_os_error().raw_os_error();
            return allow_legacy_term
                && error == Some(libc::ENOSYS)
                && verified()
                && send_sigterm(raw_pid as u32);
        }
        let Ok(raw_fd) = RawFd::try_from(opened) else {
            return false;
        };
        // SAFETY: the syscall just returned this descriptor and nothing else owns it.
        let process = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        if !verified() {
            return false;
        }
        // SAFETY: the descriptor is open, and a null siginfo asks for kill's defaults.
        let sent = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                process.as_raw_fd(),
                signal,
                std::ptr::null::<libc::siginfo_t>(),
                0,
            )
        };
        sent == 0
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::{ProcessBirthIdentity, extended_name, send_sigterm};

    pub(super) use super::signal_zero_finds as exists;

    pub(super) fn birth_identity(pid: u32) -> Option<ProcessBirthIdentity> {
        let (name, created_at) = super::super::macos::birth_info(pid)?;
        let argv0 = super::super::macos::argv(pid).and_then(|argv| argv.into_iter().next());
        Some(ProcessBirthIdentity {
            name: extended_name(name, argv0),
            created_at,
        })
    }

    pub(super) fn terminate_if(pid: u32, matches: impl Fn(&ProcessBirthIdentity) -> bool) -> bool {
        birth_identity(pid).is_some_and(|identity| matches(&identity)) && send_sigterm(pid)
    }

    pub(super) fn signal_if(
        pid: libc::pid_t,
        signal: libc::c_int,
        verified: impl Fn() -> bool,
        _allow_legacy_term: bool,
    ) -> bool {
        // SAFETY: pid is positive and verified immediately before signaling.
        verified() && unsafe { libc::kill(pid, signal) == 0 }
    }
}

#[cfg(windows)]
mod platform {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

    use windows_sys::Win32::Foundation::{ERROR_INVALID_PARAMETER, FILETIME, STILL_ACTIVE};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, GetProcessTimes, OpenProcess, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE, QueryFullProcessImageNameW,
        TerminateProcess,
    };

    use super::ProcessBirthIdentity;

    /// 100-nanosecond intervals between 1601-01-01 and the Unix epoch.
    const UNIX_EPOCH_INTERVALS: u64 = 116_444_736_000_000_000;
    /// Python's `os.kill(pid, SIGTERM)` terminates with the signal number as exit code.
    const SIGTERM_EXIT_CODE: u32 = 15;

    fn open(pid: u32, access: u32) -> Option<OwnedHandle> {
        // SAFETY: OpenProcess takes plain integers and returns null on failure.
        let handle = unsafe { OpenProcess(access, 0, pid) };
        if handle.is_null() {
            return None;
        }
        // SAFETY: the handle was just opened and nothing else owns it.
        Some(unsafe { OwnedHandle::from_raw_handle(handle) })
    }

    fn identity(process: &OwnedHandle) -> Option<ProcessBirthIdentity> {
        let handle = process.as_raw_handle();
        let mut exit_code = 0_u32;
        // SAFETY: the handle is open with query access and `exit_code` is writable.
        if unsafe { GetExitCodeProcess(handle, &mut exit_code) } == 0
            || exit_code != STILL_ACTIVE as u32
        {
            return None;
        }
        let zero = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
        // SAFETY: the handle is open with query access and all four outputs are writable.
        if unsafe { GetProcessTimes(handle, &mut created, &mut exited, &mut kernel, &mut user) }
            == 0
        {
            return None;
        }
        let intervals =
            (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime);
        let mut path = vec![0_u16; 32_768];
        let mut length = u32::try_from(path.len()).ok()?;
        // SAFETY: `path` is writable for `length` UTF-16 units, and the call updates
        // `length` to the units written.
        if unsafe {
            QueryFullProcessImageNameW(handle, PROCESS_NAME_WIN32, path.as_mut_ptr(), &mut length)
        } == 0
        {
            return None;
        }
        let path = String::from_utf16(path.get(..usize::try_from(length).ok()?)?).ok()?;
        Some(ProcessBirthIdentity {
            name: path.rsplit(['\\', '/']).next()?.to_owned(),
            created_at: intervals.checked_sub(UNIX_EPOCH_INTERVALS)? as f64 / 1e7,
        })
    }

    pub(super) fn birth_identity(pid: u32) -> Option<ProcessBirthIdentity> {
        identity(&open(pid, PROCESS_QUERY_LIMITED_INFORMATION)?)
    }

    pub(super) fn exists(pid: u32) -> bool {
        match open(pid, PROCESS_QUERY_LIMITED_INFORMATION) {
            Some(process) => {
                let mut exit_code = 0_u32;
                // SAFETY: the handle is open with query access and `exit_code` is writable.
                let read = unsafe { GetExitCodeProcess(process.as_raw_handle(), &mut exit_code) };
                read == 0 || exit_code == STILL_ACTIVE as u32
            }
            // An unknown pid is an invalid parameter. Any other failure proves nothing.
            None => {
                std::io::Error::last_os_error().raw_os_error()
                    != i32::try_from(ERROR_INVALID_PARAMETER).ok()
            }
        }
    }

    pub(super) fn terminate_if(pid: u32, matches: impl Fn(&ProcessBirthIdentity) -> bool) -> bool {
        let access = PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE;
        let Some(process) = open(pid, access) else {
            return false;
        };
        if !identity(&process).is_some_and(|identity| matches(&identity)) {
            return false;
        }
        // SAFETY: the handle is open with terminate access and names the verified process.
        unsafe { TerminateProcess(process.as_raw_handle(), SIGTERM_EXIT_CODE) != 0 }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod platform {
    use super::ProcessBirthIdentity;

    pub(super) fn birth_identity(_pid: u32) -> Option<ProcessBirthIdentity> {
        None
    }

    pub(super) fn exists(_pid: u32) -> bool {
        true
    }

    pub(super) fn terminate_if(
        _pid: u32,
        _matches: impl Fn(&ProcessBirthIdentity) -> bool,
    ) -> bool {
        false
    }
}
