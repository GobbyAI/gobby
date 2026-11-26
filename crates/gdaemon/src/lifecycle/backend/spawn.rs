//! Bounded backend spawn and the descriptor sealing its fork child runs before exec.

use anyhow::{Context, Result, bail};
use std::{io, os::fd::OwnedFd, time::Duration};
use tokio::{process::Child, sync::oneshot, time::timeout};

/// Longest the supervisor waits for a backend spawn to reach exec.
pub(super) const SPAWN_DEADLINE: Duration = Duration::from_secs(10);

/// Spawn on a helper thread and wait at most `deadline` for the child to exec, without blocking
/// the runtime.
///
/// `Command::spawn` returns only after the child execs: std reads an exec-status pipe until its
/// write end closes, and a forked child keeps that end open until exec. A child stalled before
/// exec therefore blocks whichever thread calls it for as long as the stall lasts. The helper
/// thread keeps that blocked call, and the async wait gives up at the deadline. A child produced
/// after the deadline is dropped on the helper thread, and `kill_on_drop` ends it.
///
/// The helper owns `read_ends`, the descriptors the child inherits, until spawn returns. A
/// `pre_exec` captures their raw numbers, so those numbers stay occupied when the caller gives up
/// at the deadline.
pub(super) async fn spawn_bounded(
    read_ends: Vec<OwnedFd>,
    spawn: impl FnOnce() -> io::Result<Child> + Send + 'static,
    deadline: Duration,
) -> Result<Child> {
    let (spawned, outcome) = oneshot::channel();
    let runtime = tokio::runtime::Handle::current();
    std::thread::spawn(move || {
        let _runtime = runtime.enter();
        let _read_ends = read_ends;
        // A failed send means the caller gave up; dropping the returned child kills it.
        let _ = spawned.send(spawn());
    });
    match timeout(deadline, outcome).await {
        Ok(Ok(child)) => child.context("spawn backend"),
        Ok(Err(_)) => bail!("spawn backend thread ended early"),
        Err(_) => bail!("spawn backend did not exec within {deadline:?}"),
    }
}

pub(super) fn inherited_descriptor_bound() -> io::Result<i32> {
    // Resolve the fallback bound before fork: sysconf and directory iteration
    // may allocate. Existing handles can exceed a subsequently lowered limit.
    // SAFETY: sysconf reads the current process limit and takes no pointers.
    let limit = unsafe { libc::sysconf(libc::_SC_OPEN_MAX) };
    let mut bound = i32::try_from(limit)
        .ok()
        .filter(|limit| *limit > 0)
        .ok_or_else(|| io::Error::other("cannot determine backend descriptor bound"))?;
    for entry in std::fs::read_dir("/dev/fd")? {
        if let Some(fd) = entry?
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<i32>().ok())
        {
            let end = fd
                .checked_add(1)
                .ok_or_else(|| io::Error::other("descriptor bound overflow"))?;
            bound = bound.max(end);
        }
    }
    Ok(bound)
}

/// Mark inherited handles for closure at exec without closing Rust's exec-error pipe early.
///
/// Linux marks the whole range with one `close_range`. macOS seals the descriptors the kernel
/// lists as open, so the work follows the open descriptors and not the open-file limit, which
/// can be 1048576. On other systems, and when `close_range` is unsupported or the macOS listing
/// fails or may be truncated, every number from 3 to `bound` is sealed.
///
/// # Safety
/// Call only in the fork child before exec, with a bound resolved in its parent.
pub(super) unsafe fn seal_inherited_descriptors(bound: i32) -> io::Result<()> {
    // SAFETY: the caller's contract is this function's, and `seal_descriptor` is async-signal-safe.
    unsafe { seal_inherited_descriptors_with(bound, seal_descriptor) }
}

/// The sealing walk with its per-descriptor seal as a parameter, so a test can count the
/// descriptors one walk visits.
///
/// # Safety
/// Call only in the fork child before exec, with a bound resolved in its parent. `seal` must be
/// async-signal-safe and must not allocate.
unsafe fn seal_inherited_descriptors_with(
    bound: i32,
    mut seal: impl FnMut(i32) -> io::Result<()>,
) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: this syscall changes only this fork child's descriptor flags.
        if unsafe {
            libc::syscall(
                libc::SYS_close_range,
                3_u32,
                u32::MAX,
                libc::CLOSE_RANGE_CLOEXEC,
            )
        } == 0
        {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if !matches!(error.raw_os_error(), Some(libc::ENOSYS | libc::EINVAL)) {
            return Err(error);
        }
    }
    #[cfg(target_os = "macos")]
    {
        // A fixed stack array, so the listing allocates nothing after fork.
        let mut listed = [libc::proc_fdinfo {
            proc_fd: 0,
            proc_fdtype: 0,
        }; LISTED_DESCRIPTOR_CAPACITY];
        // SAFETY: proc_pidinfo (libproc.h, sys/proc_info.h) is one system call that writes at
        // most the stated byte count into this child's own stack array and allocates nothing.
        // This fork child is single-threaded, so no descriptor opens between the listing and
        // the seals below.
        let written = unsafe {
            libc::proc_pidinfo(
                libc::getpid(),
                libc::PROC_PIDLISTFDS,
                0,
                listed.as_mut_ptr().cast(),
                LISTED_DESCRIPTOR_BYTES,
            )
        };
        if let Some(count) = listed_descriptor_count(written, LISTED_DESCRIPTOR_CAPACITY) {
            for info in &listed[..count] {
                if (3..bound).contains(&info.proc_fd) {
                    seal(info.proc_fd)?;
                }
            }
            return Ok(());
        }
    }
    for fd in 3..bound {
        seal(fd)?;
    }
    Ok(())
}

/// Open descriptors one macOS listing can hold; 32 KiB of stack in the fork child.
#[cfg(target_os = "macos")]
const LISTED_DESCRIPTOR_CAPACITY: usize = 4096;

#[cfg(target_os = "macos")]
const LISTED_DESCRIPTOR_BYTES: libc::c_int =
    (LISTED_DESCRIPTOR_CAPACITY * std::mem::size_of::<libc::proc_fdinfo>()) as libc::c_int;

/// How many entries a `PROC_PIDLISTFDS` listing of `written` bytes holds, or `None` when the
/// listing cannot be trusted as complete: the call failed, listed nothing, or filled all
/// `capacity` entries and so may be truncated. `None` sends the caller to the full walk.
#[cfg(target_os = "macos")]
fn listed_descriptor_count(written: libc::c_int, capacity: usize) -> Option<usize> {
    let count = usize::try_from(written).ok()? / std::mem::size_of::<libc::proc_fdinfo>();
    (count > 0 && count < capacity).then_some(count)
}

/// Mark one descriptor close-on-exec, preserving its other flags; a closed number is skipped.
fn seal_descriptor(fd: i32) -> io::Result<()> {
    // SAFETY: fcntl is async-signal-safe and checks each integer descriptor.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::EBADF) {
            return Ok(());
        }
        return Err(error);
    }
    // SAFETY: the descriptor is open in this single-threaded fork child;
    // preserve its flags while making it close on the forthcoming exec.
    if flags & libc::FD_CLOEXEC == 0
        && unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests;
