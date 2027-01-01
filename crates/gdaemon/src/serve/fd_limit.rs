//! The open-file limit of the serving process.

/// Soft `RLIMIT_NOFILE` target, matching the Python runner's `_raise_fd_limit`.
pub(super) const NOFILE_TARGET: libc::rlim_t = 10240;

/// Raise the soft `RLIMIT_NOFILE` toward `target`, capped by the hard limit.
/// launchd starts the front door at 256 and every proxied connection holds two
/// descriptors. Returns the soft limit before and after.
pub(super) fn raise_nofile_limit(
    target: libc::rlim_t,
) -> std::io::Result<(libc::rlim_t, libc::rlim_t)> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` is a valid, writable rlimit for getrlimit to fill.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let before = limit.rlim_cur;
    // RLIM_INFINITY is the largest rlim_t, so `min` also covers an unlimited hard limit.
    let raised = target.min(limit.rlim_max);
    if before >= raised {
        return Ok((before, before));
    }
    limit.rlim_cur = raised;
    // SAFETY: `limit` is an initialized rlimit whose soft value does not exceed its hard value.
    if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok((before, raised))
}
