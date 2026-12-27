//! Process teardown for an owned pane session.

use std::sync::atomic::{AtomicBool, Ordering};

use crate::layout::PaneId;
use tracing::{info, warn};

pub(crate) fn process_alive_for_shutdown(
    pid: u32,
    child_pid: u32,
    child_wait_completed: bool,
    process_exists: impl FnOnce(u32) -> bool,
) -> bool {
    if pid == child_pid && child_wait_completed {
        return false;
    }
    process_exists(pid)
}

pub(crate) fn wait_for_processes_to_exit(
    pids: &[u32],
    child_pid: u32,
    child_wait_completed: Option<&AtomicBool>,
    timeout: std::time::Duration,
) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        let completed = child_wait_completed
            .map(|flag| flag.load(Ordering::Acquire))
            .unwrap_or(false);
        let any_alive = pids.iter().any(|pid| {
            process_alive_for_shutdown(*pid, child_pid, completed, crate::platform::process_exists)
        });
        if !any_alive {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

pub(crate) fn shutdown_pane_processes(
    pane_id: PaneId,
    child_pid: u32,
    child_wait_completed: Option<&AtomicBool>,
) {
    let reaped = || child_wait_completed.is_some_and(|flag| flag.load(Ordering::Acquire));
    if child_pid == 0 || reaped() {
        return;
    }

    let mut pids = crate::platform::session_processes(child_pid);
    if pids.is_empty() {
        pids.push(child_pid);
    }
    pids.sort_unstable();
    pids.dedup();

    for (signal, grace) in [
        (
            crate::platform::Signal::Hangup,
            std::time::Duration::from_millis(250),
        ),
        (
            crate::platform::Signal::Terminate,
            std::time::Duration::from_millis(250),
        ),
        (
            crate::platform::Signal::Kill,
            std::time::Duration::from_millis(250),
        ),
    ] {
        // Once reaped, the pid may name another process. A reap between this
        // check and the signal leaves a window of microseconds.
        if reaped() {
            pids.retain(|pid| *pid != child_pid);
        }
        crate::platform::signal_processes(&pids, signal);
        if wait_for_processes_to_exit(&pids, child_pid, child_wait_completed, grace) {
            info!(
                pane = pane_id.raw(),
                pid = child_pid,
                ?signal,
                "pane session terminated"
            );
            return;
        }
    }

    warn!(
        pane = pane_id.raw(),
        pid = child_pid,
        pids = ?pids,
        "pane session still alive after forced shutdown"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shutdown_liveness_treats_reaped_direct_child_as_gone() {
        assert!(!process_alive_for_shutdown(7, 7, true, |_| true));
    }

    #[test]
    fn shutdown_liveness_keeps_unreaped_direct_child_alive() {
        assert!(process_alive_for_shutdown(7, 7, false, |_| true));
    }

    #[test]
    fn shutdown_liveness_keeps_other_session_processes_alive() {
        assert!(process_alive_for_shutdown(9, 7, true, |_| true));
    }

    #[test]
    fn shutdown_liveness_treats_missing_process_as_gone() {
        assert!(!process_alive_for_shutdown(7, 7, false, |_| false));
    }

    /// Runs `script` in a session of its own, so a shutdown here can reach
    /// nothing but the script's processes. Bash, because dash refuses `set -m`
    /// without a terminal.
    #[cfg(unix)]
    fn session_leader(script: &str) -> std::process::Child {
        use std::os::unix::process::CommandExt;

        let mut command = std::process::Command::new("/bin/bash");
        command
            .args(["-c", script])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null());
        // SAFETY: setsid is async-signal-safe.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        command.spawn().expect("spawn session leader")
    }

    #[cfg(unix)]
    #[test]
    fn shutdown_ends_descendants_in_other_process_groups() {
        use std::io::BufRead;

        let mut leader = session_leader("set -m; sleep 60 & echo $!; exec sleep 60");
        let mut line = String::new();
        std::io::BufReader::new(leader.stdout.take().expect("leader stdout"))
            .read_line(&mut line)
            .expect("read descendant pid");
        let descendant: u32 = line.trim().parse().expect("descendant pid");
        // SAFETY: getpgid only reads process state.
        let group = unsafe { libc::getpgid(descendant as libc::pid_t) };
        assert_eq!(group, descendant as libc::pid_t, "own process group");

        shutdown_pane_processes(PaneId::from_raw(1), leader.id(), None);

        let ended = wait_for_processes_to_exit(
            &[descendant],
            leader.id(),
            None,
            std::time::Duration::from_secs(5),
        );
        let status = leader.wait().expect("reap leader");
        assert!(!status.success(), "leader was signalled: {status}");
        assert!(ended, "descendant {descendant} outlived its pane");
    }

    #[cfg(unix)]
    #[test]
    fn shutdown_ends_a_stubborn_descendant_after_its_leader_is_reaped() {
        use std::io::BufRead;
        use std::os::unix::process::ExitStatusExt;

        let mut leader = session_leader(
            "trap '' HUP TERM; sleep 60 & pid=$!; trap - HUP TERM; echo $pid; exec sleep 60",
        );
        let leader_pid = leader.id();
        let mut line = String::new();
        std::io::BufReader::new(leader.stdout.take().expect("leader stdout"))
            .read_line(&mut line)
            .expect("read descendant pid");
        let descendant: u32 = line.trim().parse().expect("descendant pid");

        let reaped = AtomicBool::new(false);
        let status = std::thread::scope(|scope| {
            let reaper = scope.spawn(|| {
                let status = leader.wait().expect("reap leader");
                reaped.store(true, Ordering::Release);
                status
            });
            shutdown_pane_processes(PaneId::from_raw(1), leader_pid, Some(&reaped));
            reaper.join().expect("join reaper")
        });

        assert_eq!(status.signal(), Some(libc::SIGHUP), "leader: {status}");
        assert!(
            wait_for_processes_to_exit(
                &[descendant],
                leader_pid,
                None,
                std::time::Duration::from_secs(5),
            ),
            "descendant {descendant} outlived its pane"
        );
    }

    /// The live process stands in for one that took over a reaped child's pid.
    #[cfg(unix)]
    #[test]
    fn shutdown_leaves_the_pid_of_a_reaped_child_alone() {
        use std::os::unix::process::ExitStatusExt;

        let mut stranger = session_leader("exec sleep 60");

        shutdown_pane_processes(
            PaneId::from_raw(1),
            stranger.id(),
            Some(&AtomicBool::new(true)),
        );

        // A hangup sent by the shutdown is already pending and is taken before
        // this signal, so the exit status names the first one sent.
        crate::platform::signal_processes(&[stranger.id()], crate::platform::Signal::Terminate);
        let status = stranger.wait().expect("reap stranger");
        assert_eq!(
            status.signal(),
            Some(libc::SIGTERM),
            "shutdown signalled a reaped child's pid"
        );
    }
}
