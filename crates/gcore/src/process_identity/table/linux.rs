//! The process table as `/proc` shows it.

use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;

use crate::process_identity::{parse_cmdline, parse_stat};

/// The `stat` text of `pid`. The process name in it can be any bytes.
fn stat(pid: u32) -> Option<String> {
    let bytes = fs::read(format!("/proc/{pid}/stat")).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

pub(super) fn start_time(pid: u32) -> Option<f64> {
    // SAFETY: sysconf takes no pointer and changes nothing.
    let ticks_per_second = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    super::linux_start_time(
        &stat(pid)?,
        &fs::read_to_string("/proc/stat").ok()?,
        u32::try_from(ticks_per_second).ok()?,
    )
}

pub(super) fn cmdline(pid: u32) -> Option<Vec<String>> {
    let bytes = fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    // A zombie's command line reads as empty, and so does a kernel thread's.
    if bytes.is_empty() && !is_alive(pid) {
        return None;
    }
    Some(parse_cmdline(&bytes))
}

pub(super) fn cwd(pid: u32) -> Option<PathBuf> {
    let path = fs::read_link(format!("/proc/{pid}/cwd")).ok()?;
    // The kernel marks a removed directory, and a directory can have that very name.
    match path.as_os_str().as_bytes().strip_suffix(b" (deleted)") {
        Some(removed) if matches!(path.try_exists(), Ok(false)) => {
            Some(PathBuf::from(OsStr::from_bytes(removed)))
        }
        _ => Some(path),
    }
}

/// Every process with its parent.
pub(super) fn parents() -> Option<Vec<(u32, u32)>> {
    let entries = fs::read_dir("/proc").ok()?;
    Some(
        entries
            .flatten()
            .filter_map(|entry| {
                let pid = entry.file_name().to_str()?.parse().ok()?;
                let (_, parent) = parse_stat(&stat(pid)?)?;
                Some((pid, parent))
            })
            .collect(),
    )
}

pub(super) fn is_alive(pid: u32) -> bool {
    stat(pid).is_some_and(|stat| {
        stat.rsplit_once(')')
            .is_some_and(|(_, fields)| !fields.trim_start().starts_with('Z'))
    })
}
