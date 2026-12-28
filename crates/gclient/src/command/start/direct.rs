//! Direct native daemon launch and handoff of its singleton reservation.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use gobby_core::bootstrap::HubDatabaseBootstrap;
use gobby_core::child::{ChildSpec, EnvPolicy, OwnedChild, OwnerLoss, StdioSpec};
use gobby_core::pid_file::{
    cancel_issued_service_reservation, read_checked_daemon, reserve_service_start,
    service_start_acknowledged, CheckedDaemonIdentity, ServiceReservation, SERVICE_LAUNCH_ENV,
    SERVICE_NONCE_ENV,
};
use tokio::time::{sleep_until, Instant};

use super::{exposures, readiness, startup_text, OperatorContext, OperatorOutput};

const RECORD_TIMEOUT: Duration = Duration::from_secs(30);
const RECORD_POLL: Duration = Duration::from_millis(50);
const LOG_BYTES: u64 = 16 * 1024;
const LOG_LINES: usize = 15;
const CHILD_ENV_REMOVE: &[&str] = &[
    "GOBBY_BACKEND_COMMAND",
    "GOBBY_SINGLETON_LOCK_FD",
    "GOBBY_SINGLETON_LOCK_ROLE",
    "GOBBY_SINGLETON_LOCK_GENERATION",
    "GOBBY_SESSION_ID",
    "GOBBY_PROJECT_ID",
    "GOBBY_AGENT_RUN_ID",
    "GOBBY_MANAGED_EXECUTION_ID",
    "GOBBY_MANAGED_EXECUTION_BOOTSTRAP",
    gobby_core::local_token::AGENT_API_TOKEN_ENV,
];

struct Reservation {
    pid_file: PathBuf,
    issued: ServiceReservation,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let _ = cancel_issued_service_reservation(&self.pid_file, &self.issued);
    }
}

pub(super) async fn launch(
    daemon: &Path,
    context: &OperatorContext,
    bootstrap: &HubDatabaseBootstrap,
    verbose: bool,
    output: &mut OperatorOutput,
) -> Result<u32, String> {
    let pid_file = context.gobby_home.join("gobby.pid");
    let issued = reserve_service_start(&pid_file, "direct")
        .map_err(|error| format!("Could not claim the daemon singleton: {error}"))?;
    let reservation = Reservation { pid_file, issued };
    let mut log = open_runtime_log(&context.gobby_home)
        .map_err(|error| format!("Could not open the daemon runtime log: {error}"))?;
    let offset = log.metadata().map_err(|error| error.to_string())?.len();
    let mut child = spawn(daemon, context, &reservation.issued, verbose, &log).await?;
    let result = async {
        let identity = ready(&mut child, &reservation, context, bootstrap, output).await?;
        exposures(daemon, context, bootstrap, output).await;
        if exited(&mut child)
            || read_checked_daemon(&reservation.pid_file)
                .ok()
                .flatten()
                .as_ref()
                != Some(&identity)
        {
            return Err("Daemon process exited during startup".into());
        }
        Ok(identity.pid)
    }
    .await;
    match result {
        Ok(pid) => {
            child
                .detach()
                .map_err(|error| format!("Could not detach the daemon: {error}"))?;
            Ok(pid)
        }
        Err(reason) => {
            if let Some(tail) = log_tail(&mut log, offset, bootstrap)
                .ok()
                .filter(|tail| !tail.is_empty())
            {
                return Err(format!("{reason}\nRecent daemon output:\n{tail}"));
            }
            Err(reason)
        }
    }
}

async fn spawn(
    daemon: &Path,
    context: &OperatorContext,
    reservation: &ServiceReservation,
    verbose: bool,
    log: &File,
) -> Result<OwnedChild, String> {
    let mut overlay = super::launch_environment(context);
    overlay.insert(OsString::from(SERVICE_LAUNCH_ENV), OsString::from("1"));
    overlay.insert(
        OsString::from(SERVICE_NONCE_ENV),
        reservation.nonce_path.as_os_str().to_owned(),
    );
    if verbose {
        overlay.insert(OsString::from("RUST_LOG"), OsString::from("debug"));
    }
    let copy_log = || {
        log.try_clone()
            .map(StdioSpec::File)
            .map_err(|err| err.to_string())
    };
    let spec = ChildSpec::new(daemon.as_os_str(), &context.cwd)
        .args(["serve"])
        .env(
            std::env::vars_os().collect(),
            EnvPolicy::Inherit {
                remove: CHILD_ENV_REMOVE,
                overlay,
            },
        )
        .stdout(copy_log()?)
        .stderr(copy_log()?);
    OwnedChild::spawn(spec, OwnerLoss::Survive)
        .await
        .map_err(|error| format!("Could not launch gdaemon serve: {error}"))
}

async fn ready(
    child: &mut OwnedChild,
    reservation: &Reservation,
    context: &OperatorContext,
    bootstrap: &HubDatabaseBootstrap,
    output: &mut OperatorOutput,
) -> Result<CheckedDaemonIdentity, String> {
    let pid = child
        .id()
        .ok_or("The daemon process exited before recording its PID")?;
    let deadline = Instant::now() + RECORD_TIMEOUT;
    let identity = loop {
        if exited(child) {
            return Err("Daemon process exited before recording its PID".into());
        }
        if service_start_acknowledged(&reservation.pid_file, &reservation.issued)
            .map_err(|error| format!("Could not read the daemon launch record: {error}"))?
        {
            let identity = read_checked_daemon(&reservation.pid_file)
                .map_err(|error| format!("Could not verify the daemon launch identity: {error}"))?;
            if let Some(identity) = identity.filter(|identity| identity.pid == pid) {
                break identity;
            }
        }
        if Instant::now() >= deadline {
            return Err("Daemon did not publish its launch record".into());
        }
        sleep_until(deadline.min(Instant::now() + RECORD_POLL)).await;
    };
    let mut stopped = || {
        exited(child)
            || read_checked_daemon(&reservation.pid_file)
                .ok()
                .flatten()
                .as_ref()
                != Some(&identity)
    };
    readiness(context, bootstrap, output, &mut stopped).await?;
    if stopped() {
        return Err("Daemon process exited during startup".into());
    }
    Ok(identity)
}

fn exited(child: &mut OwnedChild) -> bool {
    !matches!(child.try_wait(), Ok(None))
}

fn open_runtime_log(home: &Path) -> std::io::Result<File> {
    let directory = home.join("logs");
    fs::create_dir_all(&directory)?;
    let log = OpenOptions::new()
        .read(true)
        .append(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(directory.join("runtime.log"))?;
    if !log.metadata()?.is_file() {
        return Err(std::io::Error::other("runtime.log is not a regular file"));
    }
    Ok(log)
}

fn log_tail(
    log: &mut File,
    offset: u64,
    bootstrap: &HubDatabaseBootstrap,
) -> std::io::Result<String> {
    let end = log.metadata()?.len();
    let start = offset.max(end.saturating_sub(LOG_BYTES));
    log.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    log.take(end.saturating_sub(start))
        .read_to_end(&mut bytes)?;
    let text = String::from_utf8_lossy(&bytes);
    let text = if start > offset {
        text.split_once('\n').map_or("", |(_, rest)| rest)
    } else {
        &text
    };
    let lines: Vec<_> = text.lines().collect();
    Ok(startup_text(
        &lines[lines.len().saturating_sub(LOG_LINES)..].join("\n"),
        bootstrap,
    ))
}
