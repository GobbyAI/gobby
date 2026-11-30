//! Ending a backend whose group leader has exited: the group gets a bounded wait to empty on its
//! own, a live remainder is killed, and only then is the leader reaped.

use std::{future::Future, io, process::ExitStatus, time::Duration};
use tokio::{
    process::Child,
    time::{Instant, sleep},
};

/// How long the rest of a group gets after its leader exits unexpectedly. Python pool workers
/// check their parent once a second and exit, and the pool's cleanup process, which unlinks the
/// pool's named semaphores, follows them out. A group SIGKILL before then leaks those names.
pub(super) const GROUP_EXIT_WAIT: Duration = Duration::from_millis(1500);

const POLL: Duration = Duration::from_millis(20);

/// Resolves once child `leader` has exited, leaving it unreaped: its PID, and with it the group
/// ID it leads, stays reserved until the child is reaped. Resolves at once when it is already
/// reaped. The wait starts when this is called.
pub(super) fn leader_exit(leader: i32) -> impl Future<Output = io::Result<()>> + Send + 'static {
    let wait = tokio::task::spawn_blocking(move || wait_exited_unreaped(leader));
    async move { wait.await.map_err(io::Error::other)? }
}

/// Ends `child`, the leader of process group `group`, once it exits. The group gets up to
/// `within` to empty on its own, a member still alive after that is killed with the group, and
/// only then is the leader reaped, so the group ID names this backend's group throughout. Clears
/// `group`, so no later cleanup signals it.
pub(super) async fn end_group_then_reap(
    child: &mut Child,
    group: &mut Option<i32>,
    within: Duration,
) -> io::Result<ExitStatus> {
    if let Some(id) = *group {
        leader_exit(id).await?;
        if !wait_for_group_exit(id, within).await? {
            kill_remaining(id)?;
        }
        *group = None;
    }
    child.wait().await
}

/// Waits up to `within` for process group `group` to have no live member. Returns whether it
/// emptied.
async fn wait_for_group_exit(group: i32, within: Duration) -> io::Result<bool> {
    let deadline = Instant::now() + within;
    loop {
        // On Linux the probe reads /proc, so it runs off the async workers.
        let probe = tokio::task::spawn_blocking(move || group_is_empty(group));
        if probe.await.map_err(io::Error::other)?? {
            return Ok(true);
        }
        if Instant::now() >= deadline {
            return Ok(false);
        }
        sleep(POLL).await;
    }
}

/// Blocks until child `pid` has exited, without reaping it (`WNOWAIT`).
fn wait_exited_unreaped(pid: i32) -> io::Result<()> {
    loop {
        // SAFETY: siginfo_t is a C POD struct; waitid writes only into it.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: waitid with WNOWAIT only observes this process's own child; it reaps nothing.
        let waited = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &raw mut info,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        if waited == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::EINTR) => continue,
            // Already reaped: there is no exit left to observe.
            Some(libc::ECHILD) => return Ok(()),
            _ => return Err(error),
        }
    }
}

fn kill_remaining(group: i32) -> io::Result<()> {
    // SAFETY: the negative ID names the backend's own group, which spawn created with the
    // leader's PID; the leader is unreaped, so the ID cannot name another group.
    if unsafe { libc::kill(-group, libc::SIGKILL) } == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        // The remainder left between the last probe and the kill.
        Some(libc::ESRCH) => Ok(()),
        Some(libc::EPERM) if cfg!(target_os = "macos") => Ok(()),
        _ => Err(error),
    }
}

/// Whether no process in `group` is alive. The exited leader stays in the group as a zombie,
/// and zombies do not count.
#[cfg(target_os = "linux")]
fn group_is_empty(group: i32) -> io::Result<bool> {
    // Linux counts zombies as group members for kill(2), so the members are read from /proc.
    for entry in std::fs::read_dir("/proc")? {
        let entry = entry?;
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        // A process that exits during the scan has no stat file left to read.
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        if live_member(&stat, group) {
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(not(target_os = "linux"))]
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

/// Whether a `/proc/<pid>/stat` line is a live (non-zombie) process in `group`. Per proc(5), the
/// fields after the parenthesised command name, which may itself contain spaces and parentheses,
/// are state, ppid and pgrp.
#[cfg(any(target_os = "linux", test))]
fn live_member(stat: &str, group: i32) -> bool {
    let Some((_, rest)) = stat.rsplit_once(')') else {
        return false;
    };
    let mut fields = rest.split_whitespace();
    let (Some(state), Some(_ppid), Some(pgrp)) = (fields.next(), fields.next(), fields.next())
    else {
        return false;
    };
    state != "Z" && pgrp.parse::<i32>() == Ok(group)
}

#[cfg(test)]
mod tests {
    use super::live_member;

    #[test]
    fn a_stat_line_counts_only_a_live_process_in_the_group() {
        let line = |state: &str, pgrp: i32| format!("42 (a (b) c) {state} 1 {pgrp} 42 0 -1");
        assert!(live_member(&line("S", 7), 7));
        assert!(live_member(&line("R", 7), 7));
        assert!(
            !live_member(&line("Z", 7), 7),
            "a zombie is not a live member"
        );
        assert!(!live_member(&line("S", 8), 7), "another group's process");
        assert!(!live_member("42 (truncated", 7));
    }
}
