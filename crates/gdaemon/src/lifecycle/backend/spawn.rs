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
/// # Safety
/// Call only in the fork child before exec, with a bound resolved in its parent.
pub(super) unsafe fn seal_inherited_descriptors(bound: i32) -> io::Result<()> {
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
    for fd in 3..bound {
        // SAFETY: fcntl is async-signal-safe and checks each integer descriptor.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if flags < 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::EBADF) {
                continue;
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
    }
    Ok(())
}
