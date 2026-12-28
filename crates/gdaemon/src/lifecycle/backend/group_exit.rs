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
/// ID it leads, stays reserved until the child is reaped. Resolves to whether it still is; false
/// means the leader was already reaped and the group ID no longer belongs to it. The wait starts
/// when this is called.
pub(super) fn leader_exit(leader: i32) -> impl Future<Output = io::Result<bool>> + Send + 'static {
    let wait = tokio::task::spawn_blocking(move || wait_exited_unreaped(leader));
    async move { wait.await.map_err(io::Error::other)? }
}

/// Ends `child`, the leader of process group `group`, once it exits. The group gets up to
/// `within` to empty on its own, a member still alive after that is killed with the group, and
/// only then is the leader reaped, so the group ID names this backend's group throughout. A
/// leader already reaped no longer owns the ID, so its group is neither probed nor signalled.
/// Clears `group`, so no later cleanup signals it.
pub(super) async fn end_group_then_reap(
    child: &mut Child,
    group: &mut Option<i32>,
    within: Duration,
) -> io::Result<ExitStatus> {
    if let Some(id) = *group {
        if !leader_exit(id).await? {
            *group = None;
            return child.wait().await;
        }
        if !wait_for_group_exit(id, within).await? {
            kill_remaining(id)?;
        }
        *group = None;
    }
    child.wait().await
}

/// The same end for a leader that may still be running, on the calling thread, for `Drop`. A
/// leader still this process's child, running or exited, is killed if it runs; its group, the
/// leader included, gets up to `within` from the start to empty, and a live remainder is killed.
/// Nothing here blocks past that deadline. The caller holds the leader's `Child` unpolled, so the
/// leader stays unreaped and its PID keeps naming the group throughout; it is left for that
/// `Child` to collect. A leader already reaped no longer owns the ID, so nothing is signalled.
pub(super) fn end_group_blocking(leader: i32, within: Duration) -> io::Result<()> {
    let deadline = std::time::Instant::now() + within;
    if !leader_unreaped(leader)? {
        return Ok(());
    }
    // SAFETY: the leader is this process's unreaped child, so its PID names it; SIGKILL to an
    // exited, unreaped leader has no effect.
    if unsafe { libc::kill(leader, libc::SIGKILL) } != 0 {
        let error = io::Error::last_os_error();
        return Err(match kill_remaining(leader) {
            Ok(()) => error,
            Err(also) => io::Error::new(
                error.kind(),
                format!("{error}; killing the rest of the group also failed: {also}"),
            ),
        });
    }
    while !group_is_empty(leader)? {
        if std::time::Instant::now() >= deadline {
            return kill_remaining(leader);
        }
        std::thread::sleep(POLL);
    }
    Ok(())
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

/// Blocks until child `pid` has exited, without reaping it (`WNOWAIT`). Returns false when it was
/// already reaped.
fn wait_exited_unreaped(pid: i32) -> io::Result<bool> {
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
            return Ok(true);
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(libc::ECHILD) => return Ok(false),
            _ => return Err(error),
        }
    }
}

/// Whether `pid` is still this process's child, running or exited but not yet reaped.
pub(super) fn leader_unreaped(pid: i32) -> io::Result<bool> {
    loop {
        // SAFETY: siginfo_t is a C POD struct; waitid writes only into it.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: WNOHANG | WNOWAIT neither blocks nor reaps; waitid only reports the child.
        let waited = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &raw mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if waited == 0 {
            return Ok(true);
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(libc::ECHILD) => return Ok(false),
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
        // A process that exits during the scan has no stat file left to read. The command name
        // may hold any non-NUL bytes, so the line is read as bytes.
        let Ok(stat) = std::fs::read(format!("/proc/{pid}/stat")) else {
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

/// Whether a `/proc/<pid>/stat` line describes a live process in `group`. Per proc_pid_stat(5),
/// the fields after the parenthesised command name, which may itself hold spaces, parentheses
/// and bytes that are not UTF-8, start with state (field 3), ppid (4) and pgrp (5); num_threads
/// is field 20. A process whose main thread has exited reads as a zombie while its other threads
/// still run, so a zombie with more than one thread is live.
#[cfg(any(target_os = "linux", test))]
fn live_member(stat: &[u8], group: i32) -> bool {
    let Some(close) = stat.iter().rposition(|&byte| byte == b')') else {
        return false;
    };
    let Ok(tail) = std::str::from_utf8(&stat[close + 1..]) else {
        return false;
    };
    let fields: Vec<&str> = tail.split_whitespace().collect();
    let (Some(&state), Some(pgrp), Some(threads)) = (fields.first(), fields.get(2), fields.get(17))
    else {
        return false;
    };
    if pgrp.parse::<i32>() != Ok(group) {
        return false;
    }
    state != "Z" || threads.parse::<u32>().is_ok_and(|count| count > 1)
}

#[cfg(test)]
mod tests {
    use super::{POLL, leader_exit, live_member};
    use anyhow::{Context, Result};
    use std::{io, time::Duration};
    use tokio::{
        process::Command,
        time::{sleep, timeout},
    };

    #[tokio::test]
    async fn stopped_leader_is_not_treated_as_exited() -> Result<()> {
        let mut child = Command::new("/bin/sh")
            .args(["-c", "kill -STOP $$; exit 7"])
            .process_group(0)
            .kill_on_drop(true)
            .spawn()?;
        let pid = i32::try_from(child.id().context("spawned fixture has no PID")?)?;
        let id = libc::id_t::try_from(pid)?;
        let event = timeout(Duration::from_secs(5), async {
            loop {
                // SAFETY: siginfo_t is a C POD type; waitid fills it below.
                let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
                // SAFETY: info is a valid out-parameter and WNOWAIT leaves the child waitable.
                let waited = unsafe {
                    libc::waitid(
                        libc::P_PID,
                        id,
                        &raw mut info,
                        libc::WSTOPPED | libc::WEXITED | libc::WNOWAIT | libc::WNOHANG,
                    )
                };
                if waited != 0 {
                    return Err(io::Error::last_os_error());
                }
                if info.si_code != 0 {
                    return Ok(info.si_code);
                }
                sleep(POLL).await;
            }
        })
        .await??;
        assert_eq!(event, libc::CLD_STOPPED);

        let mut exited = std::pin::pin!(leader_exit(pid));
        assert!(
            timeout(Duration::from_millis(500), &mut exited)
                .await
                .is_err(),
            "a stopped leader was reported as exited"
        );
        // SAFETY: pid belongs to the test's own unreaped child.
        if unsafe { libc::kill(pid, libc::SIGCONT) } != 0 {
            return Err(io::Error::last_os_error().into());
        }
        assert!(timeout(Duration::from_secs(5), &mut exited).await??);
        assert_eq!(
            timeout(Duration::from_secs(5), child.wait()).await??.code(),
            Some(7)
        );
        Ok(())
    }

    /// A stat line for pid 42 with the given command name bytes, state, pgrp and thread count.
    fn line(comm: &[u8], state: &str, pgrp: i32, threads: u32) -> Vec<u8> {
        let mut line = b"42 (".to_vec();
        line.extend_from_slice(comm);
        let tail =
            format!(") {state} 1 {pgrp} 42 0 -1 4194560 0 0 0 0 0 0 0 0 20 0 {threads} 0 1\n");
        line.extend_from_slice(tail.as_bytes());
        line
    }

    #[test]
    fn a_stat_line_counts_only_a_live_process_in_the_group() {
        assert!(live_member(&line(b"a (b) c", "S", 7, 1), 7));
        assert!(live_member(&line(b"a (b) c", "R", 7, 1), 7));
        assert!(
            !live_member(&line(b"a (b) c", "Z", 7, 1), 7),
            "a zombie is not a live member"
        );
        assert!(
            live_member(&line(b"a (b) c", "Z", 7, 3), 7),
            "a zombie main thread with live threads is a live member"
        );
        assert!(
            live_member(&line(b"py\xff\xfe) x", "S", 7, 1), 7),
            "a command name that is not UTF-8"
        );
        assert!(
            !live_member(&line(b"a", "S", 8, 1), 7),
            "another group's process"
        );
        assert!(!live_member(b"42 (truncated", 7));
        assert!(
            !live_member(b"42 (a) S 1 7", 7),
            "a line cut before num_threads"
        );
    }
}
