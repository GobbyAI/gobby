//! The process table as `/proc` shows it.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::OnceLock;

use crate::process_identity::{
    environ_block_match, environ_block_value, parse_cmdline, parse_stat,
};

/// The `stat` text of `pid`. The process name in it can be any bytes.
fn stat(pid: u32) -> Option<String> {
    let bytes = fs::read(format!("/proc/{pid}/stat")).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// The second number of the `Uid:` line of `status` is the effective user id.
pub(super) fn effective_uid(pid: u32) -> Option<u32> {
    let bytes = fs::read(format!("/proc/{pid}/status")).ok()?;
    String::from_utf8_lossy(&bytes)
        .lines()
        .find_map(|line| line.strip_prefix("Uid:"))?
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

/// The boot time as this process first read it, in seconds since the Unix epoch.
///
/// The kernel derives it from the wall clock, so after a clock step it reads differently.
/// One value for every reading keeps the start time of a running process the same.
fn boot_time() -> Option<f64> {
    static BOOT_TIME: OnceLock<f64> = OnceLock::new();

    if let Some(boot) = BOOT_TIME.get() {
        return Some(*boot);
    }
    let boot = super::linux_boot_time(&fs::read_to_string("/proc/stat").ok()?)?;
    // Another thread may have kept its reading first. Then that one counts.
    Some(*BOOT_TIME.get_or_init(|| boot))
}

pub(super) fn process_facts(pid: u32) -> Option<super::ProcessFacts> {
    super::collect_process_facts(pid, |pid| parse_stat(&stat(pid)?).map(|(_, parent)| parent))
}

pub(super) fn process_ids() -> Option<Vec<u32>> {
    Some(all_pids()?.collect())
}

pub(super) fn terminal_facts(pid: u32) -> Option<super::TerminalFacts> {
    let stat = stat(pid)?;
    // After the name: state, ppid, pgrp, session, tty_nr, tpgid.
    let (_, after_name) = stat.rsplit_once(')')?;
    let fields: Vec<&str> = after_name.split_whitespace().collect();
    let pgid = fields.get(2)?.parse().ok()?;
    let tty_nr: i64 = fields.get(4)?.parse().ok()?;
    let tpgid: i64 = fields.get(5)?.parse().ok()?;
    Some(super::TerminalFacts {
        pgid,
        foreground_group: u32::try_from(tpgid).ok().filter(|&group| group > 0),
        // The kernel encodes tty_nr as glibc encodes st_rdev, for every terminal major.
        tty: u64::try_from(tty_nr)
            .ok()
            .filter(|&device| device != 0)
            .and_then(super::terminal_path),
    })
}

pub(super) fn environment_match(pid: u32, name: &str, expected: &str) -> super::EnvironmentMatch {
    fs::read(format!("/proc/{pid}/environ")).map_or(super::EnvironmentMatch::Unreadable, |block| {
        environ_block_match(&block, name, expected)
    })
}

pub(super) fn environment_value(pid: u32, name: &str) -> Option<Option<String>> {
    environ_block_value(&fs::read(format!("/proc/{pid}/environ")).ok()?, name)
}

pub(super) fn process_state(pid: u32) -> super::ProcessState {
    // SAFETY: sysconf takes no pointer and changes nothing.
    let ticks_per_second = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    let read = fs::read(format!("/proc/{pid}/stat"))
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned());
    let timing = boot_time().zip(u32::try_from(ticks_per_second).ok());
    super::linux_process_state(read, timing, || signal_probe(pid))
}

/// `kill(pid, 0)`: delivers nothing and reports only whether the kernel holds the pid.
fn signal_probe(pid: u32) -> std::io::Result<()> {
    // Pid 0 and values past i32 would name a process group or wrap.
    let pid = libc::pid_t::try_from(pid)
        .ok()
        .filter(|&pid| pid > 0)
        .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    // SAFETY: signal 0 performs only the existence and permission checks.
    if unsafe { libc::kill(pid, 0) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

pub(super) fn start_time(pid: u32) -> Option<f64> {
    // SAFETY: sysconf takes no pointer and changes nothing.
    let ticks_per_second = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    super::linux_start_time(
        &stat(pid)?,
        boot_time()?,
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

fn all_pids() -> Option<impl Iterator<Item = u32>> {
    let entries = fs::read_dir("/proc").ok()?;
    Some(
        entries
            .flatten()
            .filter_map(|entry| entry.file_name().to_str()?.parse().ok()),
    )
}

/// Every process with its parent.
pub(super) fn parents() -> Option<Vec<(u32, u32)>> {
    Some(
        all_pids()?
            .filter_map(|pid| {
                let (_, parent) = parse_stat(&stat(pid)?)?;
                Some((pid, parent))
            })
            .collect(),
    )
}

pub(super) fn listening_on(port: u16) -> Option<Vec<u32>> {
    // A system without IPv6 has no second table.
    let sockets: Vec<OsString> = ["/proc/net/tcp", "/proc/net/tcp6"]
        .iter()
        .filter_map(|table| fs::read_to_string(table).ok())
        .flat_map(|table| listeners(&table, port))
        .collect();
    if sockets.is_empty() {
        return Some(Vec::new());
    }
    Some(
        all_pids()?
            .filter(|pid| {
                // Another user's descriptors cannot be read.
                fs::read_dir(format!("/proc/{pid}/fd")).is_ok_and(|descriptors| {
                    descriptors
                        .flatten()
                        .filter_map(|descriptor| fs::read_link(descriptor.path()).ok())
                        .any(|target| sockets.iter().any(|socket| target.as_os_str() == socket))
                })
            })
            .collect(),
    )
}

/// The sockets that listen on `port` in a `/proc/net/tcp` text, named as a descriptor that
/// is open on one reads.
fn listeners(table: &str, port: u16) -> Vec<OsString> {
    const TCP_LISTEN: &str = "0A";

    table
        .lines()
        .skip(1)
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let (_, local_port) = fields.get(1)?.rsplit_once(':')?;
            let inode = fields.get(9)?;
            let listens =
                *fields.get(3)? == TCP_LISTEN && u16::from_str_radix(local_port, 16).ok()? == port;
            listens.then(|| OsString::from(format!("socket:[{inode}]")))
        })
        .collect()
}

pub(super) fn is_alive(pid: u32) -> bool {
    stat(pid).is_some_and(|stat| {
        stat.rsplit_once(')')
            .is_some_and(|(_, fields)| !fields.trim_start().starts_with('Z'))
    })
}
