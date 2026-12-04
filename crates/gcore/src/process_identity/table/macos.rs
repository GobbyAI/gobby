//! The process table as `libproc` shows it.
//!
//! The kernel refuses start times and parents of other users' processes.

use std::ffi::{OsStr, c_int, c_void};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::ptr;

use crate::process_identity::macos::{argv, basic_info, pid_info};

pub(super) fn start_time(pid: u32) -> Option<f64> {
    let info = basic_info(pid).ok()?;
    Some(info.pbi_start_tvsec as f64 + info.pbi_start_tvusec as f64 / 1e6)
}

pub(super) fn cmdline(pid: u32) -> Option<Vec<String>> {
    argv(pid)
}

pub(super) fn cwd(pid: u32) -> Option<PathBuf> {
    // SAFETY: this flavor fills a proc_vnodepathinfo, which is integers throughout.
    let info: libc::proc_vnodepathinfo =
        unsafe { pid_info(pid, libc::PROC_PIDVNODEPATHINFO) }.ok()?;
    let path: Vec<u8> = info
        .pvi_cdir
        .vip_path
        .as_flattened()
        .iter()
        .map(|&byte| byte as u8)
        .take_while(|&byte| byte != 0)
        .collect();
    (!path.is_empty()).then(|| PathBuf::from(OsStr::from_bytes(&path)))
}

/// Every process of this user with its parent.
pub(super) fn parents() -> Option<Vec<(u32, u32)>> {
    Some(
        all_pids()?
            .into_iter()
            .filter_map(|pid| {
                let pid = u32::try_from(pid).ok()?;
                Some((pid, basic_info(pid).ok()?.pbi_ppid))
            })
            .collect(),
    )
}

fn all_pids() -> Option<Vec<libc::pid_t>> {
    // SAFETY: a null buffer of size 0 asks for the number of processes.
    let running = unsafe { libc::proc_listallpids(ptr::null_mut(), 0) };
    let mut pids: Vec<libc::pid_t> = vec![0; usize::try_from(running).ok()?];
    loop {
        // Processes can start between two calls, and a full buffer may have cut the list.
        pids.resize(pids.len() * 2 + 64, 0);
        let size = c_int::try_from(size_of_val(pids.as_slice())).ok()?;
        // SAFETY: `pids` is writable for `size` bytes.
        let count = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast::<c_void>(), size) };
        let count = usize::try_from(count).ok().filter(|&count| count > 0)?;
        if count < pids.len() {
            pids.truncate(count);
            return Some(pids);
        }
    }
}

pub(super) fn is_alive(pid: u32) -> bool {
    match basic_info(pid) {
        Ok(_) => true,
        // Another user's process. A zombie is not found.
        Err(error) => error.kind() == io::ErrorKind::PermissionDenied,
    }
}
