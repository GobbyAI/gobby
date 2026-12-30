//! The process table as `libproc` shows it.
//!
//! The kernel refuses start times and parents of other users' processes.

use std::ffi::{OsStr, c_int, c_void};
use std::io;
use std::mem::MaybeUninit;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::ptr;

use crate::process_identity::macos::{
    KernelEntry, argv, basic_info, kernel_entry, pid_info, procargs, zombie,
};
use crate::process_identity::{procargs_environment_match, procargs_environment_value};

pub(super) fn process_facts(pid: u32) -> Option<super::ProcessFacts> {
    super::collect_process_facts(pid, |pid| basic_info(pid).ok().map(|info| info.pbi_ppid))
}

pub(super) fn process_ids() -> Option<Vec<u32>> {
    Some(
        all_pids()?
            .into_iter()
            .filter_map(|pid| u32::try_from(pid).ok())
            .collect(),
    )
}

/// The start time `proc_pidinfo` reports, in seconds since the Unix epoch.
fn started(info: &libc::proc_bsdinfo) -> f64 {
    info.pbi_start_tvsec as f64 + info.pbi_start_tvusec as f64 / 1e6
}

/// Whether a `proc_pidinfo` read failed because the kernel found no live process, which a
/// zombie also answers. Only then is the `KERN_PROC_PID` entry asked.
fn not_found(error: &io::Error) -> bool {
    error.raw_os_error() == Some(libc::ESRCH)
}

pub(super) fn start_time(pid: u32) -> Option<f64> {
    match basic_info(pid) {
        Ok(info) => Some(started(&info)),
        Err(error) if not_found(&error) => zombie(pid).map(|entry| entry.started),
        Err(_) => None,
    }
}

pub(super) fn effective_uid(pid: u32) -> Option<u32> {
    Some(basic_info(pid).ok()?.pbi_uid)
}

/// `SZOMB` of `sys/proc.h`, the status of an exited process its parent has not reaped.
const ZOMBIE_STATUS: u32 = 5;

pub(super) fn process_state(pid: u32) -> super::ProcessState {
    match basic_info(pid) {
        Err(error) if not_found(&error) => unfound_state(kernel_entry(pid)),
        read => bsd_state(read.map(|info| (info.pbi_status, started(&info)))),
    }
}

/// The state of a pid `proc_pidinfo` did not find, from its `KERN_PROC_PID` entry: a zombie,
/// or absent when the table holds none. Any other answer, a live entry included, is
/// unreadable.
pub(super) fn unfound_state(entry: io::Result<Option<KernelEntry>>) -> super::ProcessState {
    match entry {
        Ok(None) => super::ProcessState::Absent,
        Ok(Some(entry)) if entry.zombie => super::ProcessState::Zombie,
        Ok(Some(_)) | Err(_) => super::ProcessState::Unreadable,
    }
}

/// The state in a `proc_bsdinfo` read of status and start time. The kernel answers ESRCH
/// for a pid with no process, and for a zombie too; another user's process is EPERM.
pub(super) fn bsd_state(read: io::Result<(u32, f64)>) -> super::ProcessState {
    match read {
        Ok((ZOMBIE_STATUS, _)) => super::ProcessState::Zombie,
        Ok((_, started)) => super::ProcessState::Running(started),
        Err(error) if error.raw_os_error() == Some(libc::ESRCH) => super::ProcessState::Absent,
        Err(_) => super::ProcessState::Unreadable,
    }
}

pub(super) fn cmdline(pid: u32) -> Option<Vec<String>> {
    argv(pid)
}

pub(super) fn terminal_facts(pid: u32) -> Option<super::TerminalFacts> {
    let info = basic_info(pid).ok()?;
    // Without a controlling terminal the kernel reports NODEV, which is all ones.
    let attached = info.e_tdev != u32::MAX;
    Some(super::TerminalFacts {
        pgid: info.pbi_pgid,
        foreground_group: (attached && info.e_tpgid != 0).then_some(info.e_tpgid),
        tty: attached
            .then(|| super::terminal_path(u64::from(info.e_tdev)))
            .flatten(),
    })
}

pub(super) fn environment_match(pid: u32, name: &str, expected: &str) -> super::EnvironmentMatch {
    procargs(pid).map_or(super::EnvironmentMatch::Unreadable, |buffer| {
        procargs_environment_match(&buffer, name, expected)
    })
}

pub(super) fn environment_value(pid: u32, name: &str) -> Option<Option<String>> {
    procargs_environment_value(&procargs(pid)?, name)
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

/// The `socket_fdinfo` of `sys/proc_info.h`, which `libc` does not have. Only the fields
/// that are read are named.
#[repr(C, align(8))]
struct SocketInfo {
    _before_kind: [u8; 256],
    kind: c_int,
    _reserved: u32,
    /// From here on as a TCP socket has it.
    _foreign_port: c_int,
    /// In network byte order.
    local_port: c_int,
    _rest_of_address: [u8; 72],
    state: c_int,
    _rest: [u8; 444],
}

// `sizeof(struct socket_fdinfo)`, which the kernel requires.
const _: () = assert!(size_of::<SocketInfo>() == 792);

pub(super) fn listening_on(port: u16) -> Option<Vec<u32>> {
    Some(
        all_pids()?
            .into_iter()
            .filter(|&pid| {
                sockets(pid)
                    .into_iter()
                    .any(|descriptor| listens_on(pid, descriptor, port))
            })
            .filter_map(|pid| u32::try_from(pid).ok())
            .collect(),
    )
}

/// The descriptors of `pid` that are sockets. None when they cannot be read.
fn sockets(pid: libc::pid_t) -> Vec<c_int> {
    let mut descriptors = Vec::new();
    loop {
        // A full buffer may have cut the list.
        let capacity = descriptors.len() * 2 + 256;
        descriptors.resize_with(capacity, || libc::proc_fdinfo {
            proc_fd: 0,
            proc_fdtype: 0,
        });
        let Ok(size) = c_int::try_from(size_of_val(descriptors.as_slice())) else {
            return Vec::new();
        };
        // SAFETY: this flavor fills an array of proc_fdinfo, and `descriptors` is one that
        // is writable for `size` bytes.
        let written = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDLISTFDS,
                0,
                descriptors.as_mut_ptr().cast::<c_void>(),
                size,
            )
        };
        let count = usize::try_from(written).unwrap_or(0) / size_of::<libc::proc_fdinfo>();
        if count < capacity {
            return descriptors
                .iter()
                .take(count)
                .filter(|descriptor| descriptor.proc_fdtype == libc::PROX_FDTYPE_SOCKET as u32)
                .map(|descriptor| descriptor.proc_fd)
                .collect();
        }
    }
}

fn listens_on(pid: libc::pid_t, descriptor: c_int, port: u16) -> bool {
    const PROC_PIDFDSOCKETINFO: c_int = 3;
    const SOCKINFO_TCP: c_int = 2;
    const TSI_S_LISTEN: c_int = 1;

    let mut info = MaybeUninit::<SocketInfo>::zeroed();
    let size = size_of::<SocketInfo>() as c_int;
    // SAFETY: this flavor fills a socket_fdinfo, and `info` is writable for that size.
    let written = unsafe {
        libc::proc_pidfdinfo(
            pid,
            descriptor,
            PROC_PIDFDSOCKETINFO,
            info.as_mut_ptr().cast::<c_void>(),
            size,
        )
    };
    if written != size {
        return false;
    }
    // SAFETY: SocketInfo is integers throughout, and all of it was zeroed or written.
    let info = unsafe { info.assume_init() };
    // `local_port` holds 16 bits.
    info.kind == SOCKINFO_TCP
        && info.state == TSI_S_LISTEN
        && u16::from_be(info.local_port as u16) == port
}
