//! Linux: the TCP tables in `/proc/net`, socket inodes under `/proc/<pid>/fd`, and the
//! start ticks and real user in `/proc/<pid>/{stat,status}`.

use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::Path;

use gobby_core::admission::ProcessStart;

use super::{AcceptedTuple, Holding, complete_owners};

/// Every pid holding the tuple's client socket, or `None` when the evidence is incomplete
/// (`complete_owners` decides which failed reads matter). An unreadable TCP table, or an
/// unreadable /proc listing, proves nothing.
pub(super) fn socket_owners(tuple: AcceptedTuple) -> Option<Vec<u32>> {
    let mut inodes = Vec::new();
    // A client socket of either family can hold the tuple: an IPv6 socket reports an IPv4
    // peer as a mapped address, which canonicalizes to the same tuple. A kernel without
    // IPv6 has no tcp6 table.
    for table in ["/proc/net/tcp", "/proc/net/tcp6"] {
        match std::fs::read_to_string(table) {
            Ok(text) => inodes.extend(
                text.lines()
                    .skip(1)
                    .filter_map(|line| matching_inode(line, tuple)),
            ),
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(_) => return None,
        }
    }
    if inodes.is_empty() {
        return Some(Vec::new());
    }
    // The tables describe this process's network namespace; a process in another one is
    // never the owner.
    let own_namespace = std::fs::read_link("/proc/self/ns/net").ok()?;
    let mut scan = Vec::new();
    for entry in std::fs::read_dir("/proc").ok()? {
        let entry = entry.ok()?;
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        let base = entry.path();
        let holding = match std::fs::read_link(base.join("ns/net")) {
            Ok(namespace) if namespace != own_namespace => Holding::Clear,
            Ok(_) => holds_inode(&base, &inodes),
            Err(error) => failed_read(&error),
        };
        scan.push((pid, holding));
    }
    complete_owners(scan, own_euid(), effective_uid)
}

/// This daemon's effective user, which decides whose unread processes the scan may pass
/// over (the shared-host claimant compares real users through `own_uid`).
pub(super) fn own_euid() -> u32 {
    // SAFETY: geteuid takes no arguments and cannot fail.
    unsafe { libc::geteuid() }
}

/// Whether a /proc read failed because the process or descriptor is gone.
fn gone(error: &std::io::Error) -> bool {
    error.kind() == ErrorKind::NotFound || error.raw_os_error() == Some(libc::ESRCH)
}

/// What a failed `/proc` read shows: a process or descriptor that no longer exists holds
/// nothing, a read refused for want of permission is unread, and any other failure leaves
/// the scan incomplete.
fn failed_read(error: &std::io::Error) -> Holding {
    if gone(error) {
        Holding::Clear
    } else if error.kind() == ErrorKind::PermissionDenied {
        Holding::Unread
    } else {
        Holding::Incomplete
    }
}

/// The process's effective user: the second field of the `Uid:` line.
pub(super) fn effective_uid(pid: u32) -> Option<u32> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    status
        .lines()
        .find_map(|line| line.strip_prefix("Uid:"))?
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

/// The socket inode of a `/proc/net/tcp{,6}` row whose local endpoint is the tuple's
/// client and whose remote endpoint is its server.
fn matching_inode(line: &str, tuple: AcceptedTuple) -> Option<u64> {
    let fields: Vec<&str> = line.split_whitespace().collect();
    let local = parse_endpoint(fields.get(1)?)?;
    let remote = parse_endpoint(fields.get(2)?)?;
    let inode: u64 = fields.get(9)?.parse().ok()?;
    (local == tuple.client && remote == tuple.server && inode != 0).then_some(inode)
}

/// `ADDR:PORT` in the kernel's hex form: the address as 32-bit words in host order and the
/// port as plain hex.
fn parse_endpoint(text: &str) -> Option<SocketAddr> {
    let (address, port) = text.split_once(':')?;
    let port = u16::from_str_radix(port, 16).ok()?;
    let ip = match address.len() {
        8 => IpAddr::V4(Ipv4Addr::from(
            u32::from_str_radix(address, 16).ok()?.to_ne_bytes(),
        )),
        32 => {
            let mut octets = [0u8; 16];
            for (word, chunk) in octets.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let hex = address.get(word * 8..word * 8 + 8)?;
                chunk.copy_from_slice(&u32::from_str_radix(hex, 16).ok()?.to_ne_bytes());
            }
            Ipv6Addr::from(octets).to_canonical()
        }
        _ => return None,
    };
    Some(SocketAddr::new(ip, port))
}

/// Whether the process at `base` holds one of `inodes`; a failed read is classified by
/// `failed_read`, and a descriptor closed during the scan is skipped.
fn holds_inode(base: &Path, inodes: &[u64]) -> Holding {
    let entries = match std::fs::read_dir(base.join("fd")) {
        Ok(entries) => entries,
        Err(error) => return failed_read(&error),
    };
    for entry in entries {
        let target = match entry.and_then(|entry| std::fs::read_link(entry.path())) {
            Ok(target) => target,
            Err(error) => match failed_read(&error) {
                // The descriptor was closed during the scan.
                Holding::Clear => continue,
                outcome @ (Holding::Holds | Holding::Unread | Holding::Incomplete) => {
                    return outcome;
                }
            },
        };
        let inode = target.to_str().and_then(|text| {
            text.strip_prefix("socket:[")?
                .strip_suffix(']')?
                .parse::<u64>()
                .ok()
        });
        if inode.is_some_and(|inode| inodes.contains(&inode)) {
            return Holding::Holds;
        }
    }
    Holding::Clear
}

pub(super) fn start(pid: u32) -> Option<ProcessStart> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // Fields after the parenthesized name, which may hold spaces, start at field 3.
    let after_name = stat.rsplit_once(')')?.1;
    let ticks: i64 = after_name.split_whitespace().nth(22 - 3)?.parse().ok()?;
    let boot = std::fs::read_to_string("/proc/stat").ok()?;
    let boot_seconds: i64 = boot
        .lines()
        .find_map(|line| line.strip_prefix("btime "))?
        .trim()
        .parse()
        .ok()?;
    // SAFETY: sysconf takes a constant name and has no other effect.
    let per_second = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as i64;
    if per_second <= 0 {
        return None;
    }
    let micros = boot_seconds
        .checked_mul(1_000_000)?
        .checked_add(ticks.checked_mul(1_000_000)? / per_second)?;
    Some(ProcessStart::from_unix_micros(micros))
}

pub(super) fn real_uid(pid: u32) -> Option<u32> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    status
        .lines()
        .find_map(|line| line.strip_prefix("Uid:"))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

pub(super) fn own_uid() -> u32 {
    // SAFETY: getuid takes no arguments and cannot fail.
    unsafe { libc::getuid() }
}
