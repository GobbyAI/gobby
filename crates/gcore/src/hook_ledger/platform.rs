//! The ledger's platform operations: private files, the marker lock and process start times.

use std::fs::{File, OpenOptions};
use std::io;

/// Restricts a file this open creates to its owner.
#[cfg(unix)]
pub(super) fn private(options: &mut OpenOptions) -> &mut OpenOptions {
    use std::os::unix::fs::OpenOptionsExt as _;

    options.mode(0o600)
}

/// A new file inherits the inbox directory's access control list.
#[cfg(windows)]
pub(super) fn private(options: &mut OpenOptions) -> &mut OpenOptions {
    options
}

/// Waits for the exclusive lock on an open marker lock file; closing the file releases it.
#[cfg(unix)]
pub(super) fn lock_exclusive(file: &File) -> io::Result<()> {
    use std::os::{fd::AsRawFd as _, unix::fs::PermissionsExt as _};

    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    loop {
        // SAFETY: the descriptor is owned by `file` and remains open through flock.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// Waits for the exclusive lock on byte range [0, 1), the byte Python's `msvcrt.locking` takes
/// at offset 0, so the two interlock. Closing the file releases it.
#[cfg(windows)]
pub(super) fn lock_exclusive(file: &File) -> io::Result<()> {
    use std::os::windows::io::AsRawHandle as _;
    use windows_sys::Win32::Storage::FileSystem::{LOCKFILE_EXCLUSIVE_LOCK, LockFileEx};
    use windows_sys::Win32::System::IO::OVERLAPPED;

    // Python sizes the file to one byte before it locks. Doing the same here keeps its resize
    // from writing into the range this lock holds.
    file.set_len(1)?;
    let mut overlapped = OVERLAPPED::default();
    // SAFETY: the handle is owned by `file`, open for the call and synchronous, so the call
    // returns only once the lock is held or refused; `overlapped` names offset 0 and outlives it.
    let locked = unsafe {
        LockFileEx(
            file.as_raw_handle(),
            LOCKFILE_EXCLUSIVE_LOCK,
            0,
            1,
            0,
            &mut overlapped,
        )
    };
    if locked == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// The process's start time in Unix seconds, or `None` when no live incarnation is proven.
#[cfg(target_os = "macos")]
pub(super) fn process_start(pid: u32) -> Option<f64> {
    let pid = i32::try_from(pid).ok().filter(|pid| *pid > 0)?;
    // SAFETY: proc_bsdinfo is a C POD struct; proc_pidinfo receives its exact size
    // and a writable pointer that lives through the call.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let read = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast(),
            size,
        )
    };
    // Darwin's SZOMB process status is 5 (sys/proc.h).
    (read == size && info.pbi_status != 5)
        .then_some(info.pbi_start_tvsec as f64 + info.pbi_start_tvusec as f64 / 1e6)
}

/// The process's start time in Unix seconds, or `None` when no live incarnation is proven.
#[cfg(target_os = "linux")]
pub(super) fn process_start(pid: u32) -> Option<f64> {
    use std::fs;

    if pid == 0 {
        return None;
    }
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let fields: Vec<_> = stat.rsplit_once(") ")?.1.split_whitespace().collect();
    if *fields.first()? == "Z" {
        return None;
    }
    let ticks: f64 = fields.get(19)?.parse().ok()?;
    let boot = fs::read_to_string("/proc/stat")
        .ok()?
        .lines()
        .find_map(|line| {
            line.strip_prefix("btime ")
                .and_then(|value| value.parse::<f64>().ok())
        })?;
    // SAFETY: sysconf has no pointer arguments or process mutation.
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    (hz > 0).then_some(boot + ticks / hz as f64)
}

/// The process's start time in Unix seconds, or `None` when the process is inaccessible or has
/// exited. An exited process stays openable while any handle to it remains.
#[cfg(windows)]
pub(super) fn process_start(pid: u32) -> Option<f64> {
    use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};
    use windows_sys::Win32::Foundation::{FILETIME, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
        WaitForSingleObject,
    };

    /// 100 ns ticks from the FILETIME epoch (1601) to the Unix epoch.
    const UNIX_EPOCH_TICKS: u64 = 116_444_736_000_000_000;

    // SAFETY: OpenProcess takes no pointers; a null result is rejected before it is owned.
    let process = unsafe {
        let handle = OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            pid,
        );
        if handle.is_null() {
            return None;
        }
        OwnedHandle::from_raw_handle(handle)
    };
    let [mut created, mut exited, mut kernel, mut user] = [FILETIME::default(); 4];
    // SAFETY: the handle is owned and open, and each FILETIME is writable through the call.
    let read = unsafe {
        GetProcessTimes(
            process.as_raw_handle(),
            &mut created,
            &mut exited,
            &mut kernel,
            &mut user,
        )
    };
    // SAFETY: the handle is owned and open; a zero timeout only polls its state.
    let running = unsafe { WaitForSingleObject(process.as_raw_handle(), 0) } == WAIT_TIMEOUT;
    if read == 0 || !running {
        return None;
    }
    let ticks = (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime);
    Some(ticks.checked_sub(UNIX_EPOCH_TICKS)? as f64 / 1e7)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub(super) fn process_start(_pid: u32) -> Option<f64> {
    None
}
