use std::io;
use std::path::PathBuf;
use std::time::Duration;

use gobby_core::pid_file::{probe_daemon_lock, CheckedDaemonIdentity, ProbeState};
use gobby_core::process_identity::process_birth_identity;
use gobby_core::process_identity::table::{process_ids, process_state, ProcessState};
use tokio::time::{sleep_until, Instant};

const EXIT_TIMEOUT: Duration = Duration::from_secs(75);
const EXIT_POLL: Duration = Duration::from_millis(100);

pub(super) async fn inspect(pid_file: PathBuf, cancel_reservation: bool) -> io::Result<ProbeState> {
    tokio::task::spawn_blocking(move || {
        #[cfg(unix)]
        if cancel_reservation {
            return gobby_core::pid_file::cancel_service_reservation(&pid_file);
        }
        #[cfg(not(unix))]
        let _ = cancel_reservation;
        probe_daemon_lock(&pid_file)
    })
    .await
    .map_err(io::Error::other)?
}

/// Wait for the admitted process itself. Its singleton can be released while
/// the process still runs, so releasing it does not authorize service removal.
pub(super) async fn wait_for_exit(identity: &CheckedDaemonIdentity) -> io::Result<()> {
    let deadline = Instant::now() + EXIT_TIMEOUT;
    loop {
        let (pid, birth) = (identity.pid, identity.birth_time_bits);
        let exited = tokio::task::spawn_blocking(move || process_exited(pid, birth))
            .await
            .map_err(io::Error::other)?;
        if exited {
            return Ok(());
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the admitted daemon's exit could not be confirmed",
            ));
        }
        sleep_until((now + EXIT_POLL).min(deadline)).await;
    }
}

fn process_exited(pid: u32, birth: u64) -> bool {
    match process_state(pid) {
        ProcessState::Absent | ProcessState::Zombie => true,
        // Use the same birth reader as the singleton. The timestamps
        // returned by the generic process table can round differently.
        ProcessState::Running(_) => {
            process_birth_identity(pid).is_some_and(|current| current.created_at.to_bits() != birth)
        }
        ProcessState::Unreadable => process_ids().is_some_and(|pids| !pids.contains(&pid)),
    }
}
