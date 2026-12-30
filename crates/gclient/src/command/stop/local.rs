use std::io;
use std::path::PathBuf;
use std::time::Duration;

use gobby_core::pid_file::{probe_daemon_lock, CheckedDaemonIdentity, ProbeState, ProcessPresence};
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
        let observed = identity.clone();
        let presence = tokio::task::spawn_blocking(move || observed.presence())
            .await
            .map_err(io::Error::other)?;
        if presence == ProcessPresence::Gone {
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
