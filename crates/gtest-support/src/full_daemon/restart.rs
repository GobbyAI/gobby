//! A hard kill of a running full daemon and its relaunch on the same home and run database.
//!
//! A relaunch after SIGKILL works because the hub lease is a session advisory lock, which
//! PostgreSQL releases when the killed connection closes, and the pid file's stale record is
//! cleared when its pid is not alive. The detached gterm host outlives the kill by design, as it
//! outlives any daemon stop, and teardown still stops it.

use std::fs;
use std::io::ErrorKind;
use std::thread::sleep;
use std::time::{Duration, Instant};

#[cfg(unix)]
use nix::sys::signal::killpg;
#[cfg(unix)]
use nix::unistd::Pid;

use super::process::{GroupWatch, Identity, signal_group};
use super::{FullDaemon, FullDaemonError, POLL, wait_ready, worker_of};

/// How long the killed process groups may take to disappear.
const KILL_WAIT: Duration = Duration::from_secs(30);

impl FullDaemon {
    /// Sends SIGKILL to gdaemon's process group and to the recorded worker's process group, then
    /// waits until both groups are gone. Nothing gets a chance to clean up: no lease release, no
    /// pid file removal, no inbox flush. The home, the run database and the gterm host are kept,
    /// so [`FullDaemon::relaunch`] can start again on them.
    pub fn kill_hard(&mut self) -> Result<(), FullDaemonError> {
        let mut child = self
            .child
            .take()
            .ok_or_else(|| FullDaemonError::Io("kill_hard needs a running gdaemon".into()))?;
        // Read while gdaemon lives: a worker is found through its parent, and gdaemon's killed
        // children are reparented where no lookup by parent finds them.
        let worker = self
            .worker
            .take()
            .or_else(|| worker_of(self.daemon_pid).and_then(Identity::observe))
            .filter(Identity::is_same_process);
        let groups: Vec<u32> = std::iter::once(self.daemon_pid)
            .chain(worker.as_ref().map(|worker| worker.pid))
            .collect();
        for &group in &groups {
            signal_group(group, false);
        }
        child
            .wait()
            .map_err(|error| FullDaemonError::Io(format!("reap the killed gdaemon: {error}")))?;
        let deadline = Instant::now() + KILL_WAIT;
        while groups.iter().any(|&group| group_alive(group)) {
            if Instant::now() >= deadline {
                return Err(FullDaemonError::Io(format!(
                    "the process groups {groups:?} outlived SIGKILL by {KILL_WAIT:?}"
                )));
            }
            sleep(POLL);
        }
        // The watchdog names the killed group; `relaunch` starts one for the new gdaemon.
        if let Some(mut watch) = self.watch.take() {
            watch.stop();
        }
        Ok(())
    }

    /// Spawns the stored launch again, on the same home, run database and ports, with no schema
    /// apply and no seed, then waits for readiness and records the new worker. With
    /// `ready_on_file`, the file the killed run left behind is removed first, so readiness names
    /// the new worker. A failure is returned as it is; teardown runs on drop. Under the loopback
    /// wrap the outside relays are kept, and a relaunch inside a Linux network namespace is
    /// unproven.
    pub fn relaunch(&mut self) -> Result<(), FullDaemonError> {
        if self.child.is_some() {
            return Err(FullDaemonError::Io(
                "relaunch needs a stopped gdaemon: call kill_hard first".into(),
            ));
        }
        let home = self.home().join("home");
        if let Some(name) = &self.ready_file {
            match fs::remove_file(home.join(name)) {
                Ok(()) => {}
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(FullDaemonError::Io(format!(
                        "remove the stale ready file {name}: {error}"
                    )));
                }
            }
        }
        let launch = self
            .launch
            .as_ref()
            .ok_or_else(|| FullDaemonError::Io("no launch was recorded to relaunch".into()))?;
        let child = launch.spawn()?;
        self.daemon_pid = child.id();
        self.child = Some(child);
        self.watch = Some(GroupWatch::start(
            self.daemon_pid,
            &self.host_dir_path().join("gterm.pid"),
        )?);
        wait_ready(self, &home)?;
        self.record_worker()
    }
}

/// Whether any process is still a member of this process group. EPERM counts as alive.
#[cfg(unix)]
fn group_alive(group: u32) -> bool {
    let Ok(raw) = i32::try_from(group) else {
        return false;
    };
    raw > 0
        && !matches!(
            killpg(Pid::from_raw(raw), None),
            Err(nix::errno::Errno::ESRCH)
        )
}

/// Windows has no process groups in plain std; the harness refuses to start there, so this only
/// keeps the module building.
#[cfg(windows)]
fn group_alive(group: u32) -> bool {
    super::pid_alive(group)
}
