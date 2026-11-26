//! Sealing the descriptors a fork child inherits, run in the child before exec.
//!
//! A caller makes a [`SealPlan`] in the parent, moves it into a `pre_exec` closure, and calls
//! [`seal_inherited_descriptors`] there. Every descriptor above 2 is then marked close-on-exec;
//! the caller clears the flag on any descriptor the child must keep after the seal. The plan
//! carries everything the child needs, because the fork child must not allocate.

use std::io;

/// Entries the fork child's descriptor listing holds beyond those open when the plan was made, for
/// descriptors other threads open before the fork.
#[cfg(target_os = "macos")]
const LISTING_HEADROOM: usize = 256;

/// What the fork child needs to seal its inherited descriptors, resolved in the parent because
/// the child must not allocate.
pub struct SealPlan {
    /// One past the highest descriptor number the full-range scan covers.
    bound: i32,
    /// Whether `bound` is proven to cover every open descriptor: the parent read the whole
    /// descriptor directory. The soft limit alone is no proof, since descriptors opened before
    /// the limit was lowered stay open above it.
    proven: bool,
    /// Room for the child to list the descriptors it holds. The scan below `bound` visits every
    /// number up to the soft limit, which a daemon started from a shell inherits at a million or
    /// more; the listing visits only the open ones.
    #[cfg(target_os = "macos")]
    listing: Vec<libc::proc_fdinfo>,
}

// A plan moves into a `pre_exec` closure, which std requires to be `Send + Sync + 'static`.
const _: fn() = || {
    fn moves_into_pre_exec<T: Send + Sync + 'static>() {}
    moves_into_pre_exec::<SealPlan>();
};

/// Whether the child tries its fast path (the descriptor listing on macOS, `close_range` on
/// Linux) before the full-range scan. A test seam: production always uses [`FastPath::Use`].
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FastPath {
    /// Try the fast path, and scan only when it fails.
    Use,
    /// Treat the fast path as failed, so the full-range scan runs.
    Refuse,
}

/// [`seal_inherited_descriptors`] with its fast path forced, so a caller's test can pin the
/// fallback on every platform.
///
/// # Safety
/// As [`seal_inherited_descriptors`].
#[doc(hidden)]
pub unsafe fn seal_inherited_descriptors_with(
    plan: &mut SealPlan,
    fast: FastPath,
) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    if fast == FastPath::Use {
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
    // A close_range that fails for any reason (ENOSYS on an old kernel, EINVAL, EPERM under a
    // seccomp filter) falls back to the scan, which needs nothing beyond fcntl.
    // SAFETY: this syscall changes only this fork child's descriptor flags.
    #[cfg(target_os = "linux")]
    if fast == FastPath::Use
        && unsafe {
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
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let _ = fast;
    // The soft-limit scan runs only when the fast path fails, and only over a proven bound: a scan
    // that could miss an open descriptor fails the spawn instead. A raw OS error allocates nothing.
    if !plan.proven {
        return Err(io::Error::from_raw_os_error(libc::ENOTRECOVERABLE));
    }
    for fd in 3..plan.bound {
        // SAFETY: called in the fork child, as this function's contract requires.
        unsafe { seal_descriptor(fd) }?;
    }
    Ok(())
}

/// [`seal_plan`] reading the open descriptors from `fd_dir` in place of `/dev/fd`; in-crate tests
/// point it at a missing directory.
fn seal_plan_in(fd_dir: &std::path::Path) -> io::Result<SealPlan> {
    // Resolve the fallback bound before fork: sysconf and directory iteration
    // may allocate. Existing handles can exceed a subsequently lowered limit.
    // SAFETY: sysconf reads the current process limit and takes no pointers.
    let limit = unsafe { libc::sysconf(libc::_SC_OPEN_MAX) };
    let mut bound = i32::try_from(limit)
        .ok()
        .filter(|limit| *limit > 0)
        .ok_or_else(|| io::Error::other("cannot determine the descriptor bound"))?;
    let mut open = 0usize;
    // A host without a readable descriptor directory still gets a plan, for the fast path needs
    // no bound. Any open or iteration error leaves the bound unproven, so the fallback refuses.
    let mut proven = true;
    let entries = std::fs::read_dir(fd_dir)
        .inspect_err(|_| proven = false)
        .into_iter()
        .flatten();
    for entry in entries {
        let Ok(entry) = entry else {
            proven = false;
            continue;
        };
        if let Some(fd) = entry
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
        proven,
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

/// Makes the plan for one fork child, in the parent, as close to the spawn as possible.
///
/// The fallback scan's bound is fixed here. A process that raises `RLIMIT_NOFILE` and opens a
/// descriptor above the old bound between this call and the child's exec can leave that
/// descriptor unsealed when the fast path fails, so callers must not raise the limit concurrently
/// with a spawn.
pub fn seal_plan() -> io::Result<SealPlan> {
    seal_plan_in(std::path::Path::new("/dev/fd"))
}

/// Mark inherited handles for closure at exec without closing Rust's exec-error pipe early.
///
/// # Safety
/// Call only in the fork child before exec, with a plan made in its parent.
pub unsafe fn seal_inherited_descriptors(plan: &mut SealPlan) -> io::Result<()> {
    // SAFETY: the caller upholds this function's contract, which is the callee's.
    unsafe { seal_inherited_descriptors_with(plan, FastPath::Use) }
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

#[cfg(test)]
mod tests;
