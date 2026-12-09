//! Best-effort native process usage and stable file identity.

use std::path::Path;

/// Current process measurements. Unavailable measurements are `None`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ProcessUsage {
    pub rss_bytes: Option<u64>,
    pub open_fds: Option<u64>,
}

/// Sample the current process without logging or retaining native handles.
pub fn process_usage() -> ProcessUsage {
    native_usage().unwrap_or_default()
}

#[cfg(target_os = "linux")]
fn native_usage() -> Option<ProcessUsage> {
    let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
    let resident_pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
    // SAFETY: sysconf with _SC_PAGESIZE takes no pointers or other arguments.
    let page_size = u64::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).ok()?;
    if page_size == 0 {
        return None;
    }
    let rss_bytes = resident_pages.checked_mul(page_size)?;
    // Like psutil, count the directory enumeration descriptor itself.
    let open_fds = std::fs::read_dir("/proc/self/fd")
        .ok()?
        .try_fold(0u64, |count, entry| {
            entry.ok().and_then(|_| count.checked_add(1))
        })?;
    Some(ProcessUsage {
        rss_bytes: Some(rss_bytes),
        open_fds: Some(open_fds),
    })
}

#[cfg(target_os = "macos")]
fn native_usage() -> Option<ProcessUsage> {
    // SAFETY: getpid takes no arguments and returns this process's PID.
    let pid = unsafe { libc::getpid() };
    let mut info = std::mem::MaybeUninit::<libc::proc_taskinfo>::uninit();
    let size = i32::try_from(std::mem::size_of::<libc::proc_taskinfo>()).ok()?;
    // SAFETY: info is properly aligned writable storage of exactly size bytes.
    let read = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTASKINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if read != size {
        return None;
    }
    // SAFETY: PROC_PIDTASKINFO returned the full structure size.
    let rss_bytes = unsafe { info.assume_init() }.pti_resident_size;
    Some(ProcessUsage {
        rss_bytes: Some(rss_bytes),
        open_fds: Some(macos_open_fds(pid)?),
    })
}

#[cfg(target_os = "macos")]
fn macos_open_fds(pid: libc::pid_t) -> Option<u64> {
    const GROWTH: usize = 32;
    const MAX_BYTES: usize = 24 * 1024 * 1024;
    let entry_size = std::mem::size_of::<libc::proc_fdinfo>();
    let mut entries = GROWTH;
    let mut buffer = Vec::<std::mem::MaybeUninit<libc::proc_fdinfo>>::new();
    loop {
        let bytes = entries.checked_mul(entry_size)?;
        if bytes > MAX_BYTES {
            return None;
        }
        buffer.try_reserve_exact(entries).ok()?;
        // SAFETY: buffer has capacity for at least entries aligned fd records.
        // PROC_PIDLISTFDS writes at most the supplied byte count. We consume
        // only its returned length, never the contents of the buffer.
        let read = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDLISTFDS,
                0,
                buffer.as_mut_ptr().cast(),
                i32::try_from(bytes).ok()?,
            )
        };
        let read = usize::try_from(read).ok()?;
        if read == 0 || read > bytes || !read.is_multiple_of(entry_size) {
            return None;
        }
        let count = read / entry_size;
        if entries - count > 1 {
            return u64::try_from(count).ok();
        }
        entries = entries.checked_add(GROWTH)?;
    }
}

#[cfg(windows)]
fn native_usage() -> Option<ProcessUsage> {
    use windows_sys::Win32::System::ProcessStatus::{
        GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    let size = u32::try_from(std::mem::size_of::<PROCESS_MEMORY_COUNTERS>()).ok()?;
    let mut info = PROCESS_MEMORY_COUNTERS {
        cb: size,
        ..Default::default()
    };
    // SAFETY: GetCurrentProcess returns a pseudo-handle (not owned); info
    // is writable storage of the exact size passed to GetProcessMemoryInfo.
    let ok = unsafe { GetProcessMemoryInfo(GetCurrentProcess(), &mut info, size) };
    if ok == 0 {
        return None;
    }
    Some(ProcessUsage {
        rss_bytes: Some(u64::try_from(info.WorkingSetSize).ok()?),
        open_fds: None,
    })
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn native_usage() -> Option<ProcessUsage> {
    None
}

/// Return the filesystem and file identifiers, if available.
#[cfg(unix)]
pub fn file_identity(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;

    let metadata = std::fs::metadata(path).ok()?;
    Some((metadata.dev(), metadata.ino()))
}

/// Return the filesystem and file identifiers, if available.
#[cfg(windows)]
pub fn file_identity(path: &Path) -> Option<(u64, u64)> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, GetFileInformationByHandle,
    };

    let file = std::fs::OpenOptions::new()
        .access_mode(0)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .ok()?;
    let mut info = std::mem::MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
    // SAFETY: file owns a valid handle throughout the call, and info provides
    // writable aligned storage for the output structure.
    let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) };
    if ok == 0 {
        return None;
    }
    // SAFETY: successful GetFileInformationByHandle initializes the structure.
    let info = unsafe { info.assume_init() };
    let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    Some((u64::from(info.dwVolumeSerialNumber), index))
}

/// Return the filesystem and file identifiers, if available.
#[cfg(not(any(unix, windows)))]
pub fn file_identity(_path: &Path) -> Option<(u64, u64)> {
    None
}

#[cfg(test)]
#[path = "host_usage/tests.rs"]
mod tests;
