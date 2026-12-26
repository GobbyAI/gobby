//! Darwin: libproc's per-process descriptor listing and socket inspection, and the BSD
//! process info for start identity and real user.
//!
//! libc binds `proc_pidfdinfo` but not `struct socket_fdinfo`, so the socket reply is read
//! as bytes at the offsets `<sys/proc_info.h>` fixes (the same on x86_64 and arm64), and a
//! reply of any other length is no observation.

use std::mem::size_of;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use gobby_core::admission::ProcessStart;
use libc::{c_int, c_void};

use super::{AcceptedTuple, Holding, complete_owners, whole_listing};

/// `PROC_PIDFDSOCKETINFO`, the `proc_pidfdinfo` flavor that returns a `socket_fdinfo`.
const PROC_PIDFDSOCKETINFO: c_int = 3;
/// `sizeof(struct socket_fdinfo)`.
const SOCKET_FDINFO_SIZE: usize = 792;
/// `psi.soi_kind`, which is `SOCKINFO_TCP` for a TCP socket.
const SOI_KIND: usize = 256;
const SOCKINFO_TCP: i32 = 2;
/// `psi.soi_proto.pri_tcp.tcpsi_ini`, the socket's `in_sockinfo`.
const INSI_FPORT: usize = 264;
const INSI_LPORT: usize = 268;
const INSI_VFLAG: usize = 288;
const INSI_FADDR: usize = 296;
const INSI_LADDR: usize = 312;
/// The IPv4 address's offset inside an `in4in6_addr`.
const IN4IN6_ADDR4: usize = 12;
/// `PROC_PIDT_SHORTBSDINFO`, `sizeof(struct proc_bsdshortinfo)` and its `pbsi_uid`.
const PROC_PIDT_SHORTBSDINFO: c_int = 13;
const SHORTBSDINFO_SIZE: usize = 64;
const PBSI_UID: usize = 36;
const INI_IPV4: u8 = 0x1;
const INI_IPV6: u8 = 0x2;

/// What listing one process's descriptors found.
enum Listing {
    Sockets(Vec<c_int>),
    /// The process exited, so it holds nothing.
    Gone,
    /// The OS refused the listing for want of permission.
    Refused,
    /// Any other failure, including a listing that filled its buffer and may have been cut
    /// short.
    Failed,
}

/// Every pid holding the tuple's client socket, or `None` when the evidence is incomplete
/// (`complete_owners` decides which failed reads matter).
pub(super) fn socket_owners(tuple: AcceptedTuple) -> Option<Vec<u32>> {
    let scan = all_pids()?
        .into_iter()
        .map(|pid| (pid as u32, holding(pid, tuple)));
    complete_owners(scan, own_euid(), effective_uid)
}

/// This daemon's effective user, which decides whose unread processes the scan may pass
/// over (the shared-host claimant compares real users through `own_uid`).
pub(super) fn own_euid() -> u32 {
    // SAFETY: geteuid takes no arguments and cannot fail.
    unsafe { libc::geteuid() }
}

/// The process's effective user, from the short BSD info, which the OS answers for every
/// user's processes (the full BSD info refuses other users' processes). A set-user-id
/// process such as `login` runs as root while its real user is the caller's.
pub(super) fn effective_uid(pid: u32) -> Option<u32> {
    let pid = c_int::try_from(pid).ok()?;
    // libc binds neither the flavor nor `struct proc_bsdshortinfo`, so the reply is read
    // as 32-bit words at the offset `<sys/proc_info.h>` fixes.
    let mut info = [0u32; SHORTBSDINFO_SIZE / 4];
    let size = SHORTBSDINFO_SIZE as c_int;
    // SAFETY: proc_pidinfo writes at most `size` bytes into `info`, which holds that many.
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            PROC_PIDT_SHORTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    (written == size).then(|| info[PBSI_UID / 4])
}

/// What `pid`'s descriptors show about the tuple. A process that exited or a descriptor
/// it closed holds nothing; a listing refused for want of permission is unread; any other
/// failed read, a socket read of a listed process included, leaves the scan incomplete.
fn holding(pid: c_int, tuple: AcceptedTuple) -> Holding {
    let fds = match socket_fds(pid) {
        Listing::Sockets(fds) => fds,
        Listing::Gone => return Holding::Clear,
        Listing::Refused => return Holding::Unread,
        Listing::Failed => return Holding::Incomplete,
    };
    let mut holds = false;
    for fd in fds {
        match socket_endpoints(pid, fd) {
            Some(endpoints) => holds |= endpoints == Some(tuple),
            None => return Holding::Incomplete,
        }
    }
    if holds {
        Holding::Holds
    } else {
        Holding::Clear
    }
}

/// Whether the last libproc call failed because its process or descriptor no longer exists
/// as a socket.
fn vanished() -> bool {
    matches!(
        std::io::Error::last_os_error().raw_os_error(),
        // ENOTSOCK: the descriptor was closed and its number reused for another file.
        Some(libc::ESRCH | libc::EBADF | libc::ENOTSOCK)
    )
}

/// Whether the last libproc call failed for want of permission.
fn refused() -> bool {
    matches!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::EPERM | libc::EACCES)
    )
}

/// Clears errno before a libproc call, so a failure that sets none is not read as an
/// earlier call's error.
fn clear_errno() {
    // SAFETY: __error returns this thread's errno location, valid for the thread's life.
    unsafe { *libc::__error() = 0 }
}

pub(super) fn start(pid: u32) -> Option<ProcessStart> {
    let info = bsd_info(pid)?;
    let micros = i64::try_from(info.pbi_start_tvsec)
        .ok()?
        .checked_mul(1_000_000)?
        .checked_add(i64::try_from(info.pbi_start_tvusec).ok()?)?;
    Some(ProcessStart::from_unix_micros(micros))
}

pub(super) fn real_uid(pid: u32) -> Option<u32> {
    bsd_info(pid).map(|info| info.pbi_ruid)
}

pub(super) fn own_uid() -> u32 {
    // SAFETY: getuid takes no arguments and cannot fail.
    unsafe { libc::getuid() }
}

fn bsd_info(pid: u32) -> Option<libc::proc_bsdinfo> {
    let pid = c_int::try_from(pid).ok()?;
    // SAFETY: proc_bsdinfo is a C POD struct, valid when zeroed.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = size_of::<libc::proc_bsdinfo>() as c_int;
    // SAFETY: proc_pidinfo writes at most `size` bytes into `info`, which holds that many.
    let written =
        unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size) };
    (written == size).then_some(info)
}

fn all_pids() -> Option<Vec<c_int>> {
    // SAFETY: a null buffer asks only for the number of pids.
    let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    let room = usize::try_from(count).ok()?.checked_add(64)?;
    let mut pids = vec![0 as c_int; room];
    let bytes = c_int::try_from(room * size_of::<c_int>()).ok()?;
    // SAFETY: proc_listallpids writes at most `bytes` bytes into `pids`, which holds that many.
    let listed = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast::<c_void>(), bytes) };
    pids.truncate(whole_listing(listed as isize, room)?);
    Some(pids)
}

fn socket_fds(pid: c_int) -> Listing {
    let failure = || {
        if vanished() {
            Listing::Gone
        } else if refused() {
            Listing::Refused
        } else {
            Listing::Failed
        }
    };
    let entry = size_of::<libc::proc_fdinfo>();
    clear_errno();
    // SAFETY: a null buffer asks only for the size the listing needs.
    let needed =
        unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
    let Some(room) = usize::try_from(needed).ok().filter(|room| *room > 0) else {
        return failure();
    };
    let room = room / entry + 16;
    let mut listing = vec![
        libc::proc_fdinfo {
            proc_fd: 0,
            proc_fdtype: 0
        };
        room
    ];
    let Ok(bytes) = c_int::try_from(room * entry) else {
        return Listing::Failed;
    };
    clear_errno();
    // SAFETY: proc_pidinfo writes at most `bytes` bytes into `listing`, which holds that many.
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDLISTFDS,
            0,
            listing.as_mut_ptr().cast(),
            bytes,
        )
    };
    let Some(written) = usize::try_from(written).ok().filter(|written| *written > 0) else {
        return failure();
    };
    // The call wrote something, so a listing that is not whole filled its buffer.
    let Some(listed) = whole_listing((written / entry) as isize, room) else {
        return Listing::Failed;
    };
    listing.truncate(listed);
    Listing::Sockets(
        listing
            .into_iter()
            .filter(|fd| fd.proc_fdtype == libc::PROX_FDTYPE_SOCKET as u32)
            .map(|fd| fd.proc_fd)
            .collect(),
    )
}

/// The TCP socket's endpoints, oriented as the descriptor sees them: its local endpoint
/// as `client` and its remote as `server`. `Some(None)` is a descriptor that holds no TCP
/// tuple, including one closed since the listing; `None` is a read that failed.
fn socket_endpoints(pid: c_int, fd: c_int) -> Option<Option<AcceptedTuple>> {
    let mut reply = [0u64; SOCKET_FDINFO_SIZE / 8];
    let size = SOCKET_FDINFO_SIZE as c_int;
    clear_errno();
    // SAFETY: proc_pidfdinfo writes at most `size` bytes into `reply`, which holds that many.
    let written = unsafe {
        libc::proc_pidfdinfo(
            pid,
            fd,
            PROC_PIDFDSOCKETINFO,
            reply.as_mut_ptr().cast(),
            size,
        )
    };
    if written != size {
        return (written <= 0 && vanished()).then_some(None);
    }
    // SAFETY: `reply` is SOCKET_FDINFO_SIZE initialized bytes.
    let bytes: &[u8] =
        unsafe { std::slice::from_raw_parts(reply.as_ptr().cast::<u8>(), SOCKET_FDINFO_SIZE) };
    Some(tcp_tuple(bytes))
}

/// The endpoints of a TCP `socket_fdinfo` reply, or `None` for another kind of socket or
/// one with no IP addresses.
fn tcp_tuple(bytes: &[u8]) -> Option<AcceptedTuple> {
    if read_i32(bytes, SOI_KIND)? != SOCKINFO_TCP {
        return None;
    }
    let vflag = *bytes.get(INSI_VFLAG)?;
    let address = |at: usize| -> Option<IpAddr> {
        if vflag & INI_IPV4 != 0 {
            let octets: [u8; 4] = bytes
                .get(at + IN4IN6_ADDR4..at + IN4IN6_ADDR4 + 4)?
                .try_into()
                .ok()?;
            Some(IpAddr::V4(Ipv4Addr::from(octets)))
        } else if vflag & INI_IPV6 != 0 {
            let octets: [u8; 16] = bytes.get(at..at + 16)?.try_into().ok()?;
            Some(Ipv6Addr::from(octets).to_canonical())
        } else {
            None
        }
    };
    // The kernel keeps each port in network order in the low half of an int.
    let port = |at: usize| read_i32(bytes, at).map(|raw| u16::from_be(raw as u16));
    Some(AcceptedTuple {
        client: SocketAddr::new(address(INSI_LADDR)?, port(INSI_LPORT)?),
        server: SocketAddr::new(address(INSI_FADDR)?, port(INSI_FPORT)?),
    })
}

fn read_i32(bytes: &[u8], at: usize) -> Option<i32> {
    Some(i32::from_ne_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}
