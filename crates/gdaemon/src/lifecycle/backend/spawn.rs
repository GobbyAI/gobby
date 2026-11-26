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

/// Entries the fork child's descriptor listing holds beyond those open when the plan was made, for
/// descriptors other threads open before the fork.
#[cfg(target_os = "macos")]
const LISTING_HEADROOM: usize = 256;

/// What the fork child needs to seal its inherited descriptors, resolved in the parent because
/// the child must not allocate.
pub(super) struct SealPlan {
    /// One past the highest descriptor number the full-range scan covers.
    bound: i32,
    /// Room for the child to list the descriptors it holds. The scan below `bound` visits every
    /// number up to the soft limit, which a daemon started from a shell inherits at a million or
    /// more; the listing visits only the open ones.
    #[cfg(target_os = "macos")]
    listing: Vec<libc::proc_fdinfo>,
}

pub(super) fn seal_plan() -> io::Result<SealPlan> {
    // Resolve the fallback bound before fork: sysconf and directory iteration
    // may allocate. Existing handles can exceed a subsequently lowered limit.
    // SAFETY: sysconf reads the current process limit and takes no pointers.
    let limit = unsafe { libc::sysconf(libc::_SC_OPEN_MAX) };
    let mut bound = i32::try_from(limit)
        .ok()
        .filter(|limit| *limit > 0)
        .ok_or_else(|| io::Error::other("cannot determine backend descriptor bound"))?;
    let mut open = 0usize;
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
            open += 1;
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = open;
    Ok(SealPlan {
        bound,
        #[cfg(target_os = "macos")]
        listing: vec![
            libc::proc_fdinfo {
                proc_fd: 0,
                proc_fdtype: 0,
            };
            open + LISTING_HEADROOM
        ],
    })
}

/// Mark inherited handles for closure at exec without closing Rust's exec-error pipe early.
///
/// # Safety
/// Call only in the fork child before exec, with a plan made in its parent.
pub(super) unsafe fn seal_inherited_descriptors(plan: &mut SealPlan) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        // The kernel lists this child's own descriptor table into the buffer the parent
        // allocated: one system call, no allocation. A listing that fills the buffer may be cut
        // short, and a failed one says nothing, so either falls back to the full-range scan.
        let room = plan.listing.len() * std::mem::size_of::<libc::proc_fdinfo>();
        if let Ok(room) = libc::c_int::try_from(room) {
            // SAFETY: getpid takes no arguments; proc_pidinfo writes at most `room` bytes into
            // the listing, which holds exactly that many.
            let filled = unsafe {
                libc::proc_pidinfo(
                    libc::getpid(),
                    libc::PROC_PIDLISTFDS,
                    0,
                    plan.listing.as_mut_ptr().cast(),
                    room,
                )
            };
            if filled > 0 && filled < room {
                let count =
                    filled.unsigned_abs() as usize / std::mem::size_of::<libc::proc_fdinfo>();
                for entry in &plan.listing[..count] {
                    if entry.proc_fd >= 3 {
                        // SAFETY: the descriptor was listed open in this fork child.
                        unsafe { seal_descriptor(entry.proc_fd) }?;
                    }
                }
                return Ok(());
            }
        }
    }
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
    for fd in 3..plan.bound {
        // SAFETY: called in the fork child, as this function's contract requires.
        unsafe { seal_descriptor(fd) }?;
    }
    Ok(())
}

/// Marks `fd` close-on-exec, preserving its other flags; a number that is not open is skipped.
///
/// # Safety
/// Call only in the fork child before exec.
unsafe fn seal_descriptor(fd: i32) -> io::Result<()> {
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
