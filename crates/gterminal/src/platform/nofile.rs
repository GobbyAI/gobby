//! The host's soft open-file limit, raised at startup on every unix platform.
//!
//! launchd starts the host with a soft `RLIMIT_NOFILE` of 256, and every pane
//! holds descriptors in the host, so a host that keeps that limit refuses new
//! panes once about 250 files are open.

/// The soft limit the host asks for, capped by its hard limit. It matches
/// gdaemon's `NOFILE_TARGET` so the daemon and the host it drives run with the
/// same descriptor headroom. It is also macOS's `OPEN_MAX`.
const SERVER_NOFILE_LIMIT_TARGET: libc::rlim_t = 10240;

pub fn raise_server_nofile_limit() {
    match raise_nofile_limit(SERVER_NOFILE_LIMIT_TARGET) {
        Ok(None) => {}
        Ok(Some((previous, target))) => {
            tracing::info!(previous, target, "raised server file descriptor soft limit")
        }
        Err(err) => tracing::warn!(err = %err, "failed to raise server file descriptor limit"),
    }
}

/// Raises the soft limit toward `target`, leaving the hard limit as it is.
/// Returns the soft limit before and after, or `None` when it was already high
/// enough.
fn raise_nofile_limit(
    target: libc::rlim_t,
) -> std::io::Result<Option<(libc::rlim_t, libc::rlim_t)>> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` is a valid, writable rlimit for getrlimit to fill.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let Some(target) = target_nofile_soft_limit(limit.rlim_cur, limit.rlim_max, target) else {
        return Ok(None);
    };
    let previous = limit.rlim_cur;
    limit.rlim_cur = target;
    // SAFETY: `limit` is an initialized rlimit whose soft value does not exceed
    // its hard value, which is unchanged.
    if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(Some((previous, target)))
}

/// The soft limit to set: `target` capped by `hard`, or `None` when `current`
/// already reaches it. `RLIM_INFINITY` exceeds the target on every supported
/// unix (Linux uses `u64::MAX`, macOS and FreeBSD `0x7fff_ffff_ffff_ffff`), so
/// the cap also covers an unlimited hard limit.
fn target_nofile_soft_limit(
    current: libc::rlim_t,
    hard: libc::rlim_t,
    target: libc::rlim_t,
) -> Option<libc::rlim_t> {
    let target = target.min(hard);
    (current < target).then_some(target)
}

#[cfg(test)]
mod tests;
