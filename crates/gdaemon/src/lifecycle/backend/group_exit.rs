//! A bounded wait for an exited backend's process group to empty on its own.

use std::{io, time::Duration};
use tokio::time::{Instant, sleep};

/// How long the rest of a group gets after its leader exits unexpectedly. Python pool workers
/// check their parent once a second and exit, and the pool's cleanup process, which unlinks the
/// pool's named semaphores, follows them out. A group SIGKILL before then leaks those names.
pub(super) const GROUP_EXIT_WAIT: Duration = Duration::from_millis(1500);

const POLL: Duration = Duration::from_millis(20);

/// Waits up to `within` for process group `group` to have no live member. Returns whether it
/// emptied.
pub(super) async fn wait_for_group_exit(group: i32, within: Duration) -> io::Result<bool> {
    let deadline = Instant::now() + within;
    loop {
        if group_is_empty(group)? {
            return Ok(true);
        }
        if Instant::now() >= deadline {
            return Ok(false);
        }
        sleep(POLL).await;
    }
}

fn group_is_empty(group: i32) -> io::Result<bool> {
    // SAFETY: signal zero only probes. The negative ID names the backend's own group, which
    // spawn created with the leader's PID, never the supervisor's group.
    if unsafe { libc::kill(-group, 0) } == 0 {
        return Ok(false);
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::ESRCH) => Ok(true),
        // Darwin reports EPERM when every member of the group is a zombie.
        Some(libc::EPERM) if cfg!(target_os = "macos") => Ok(true),
        _ => Err(error),
    }
}
