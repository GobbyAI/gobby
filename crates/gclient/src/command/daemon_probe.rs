//! The readiness and liveness polls that the lifecycle verbs share.

use std::collections::HashSet;
use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Duration;

use gobby_core::pid_file::{read_checked_daemon, CheckedDaemonIdentity};
use reqwest::StatusCode;
use serde::Deserialize;
use serde_json::Value;
use tokio::time::{sleep_until, Instant};

use super::operator::{escape_terminal_text, probe::Probe, OperatorClient};
use super::stop::checked_identity;
use super::CommandError;

pub(super) const HEALTH_PATH: &[&str] = &["api", "health"];
const STARTUP_PATH: &[&str] = &["api", "admin", "startup-progress"];
const READINESS_INTERVAL: Duration = Duration::from_millis(500);
const STOP_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ListenerOwner {
    Daemon,
    Unobserved,
    Foreign,
}

/// Check whether the given PID is the only observed listener on the local port.
pub(super) async fn listener_owner(
    pid: u32,
    port: u16,
) -> Result<ListenerOwner, tokio::task::JoinError> {
    tokio::task::spawn_blocking(move || {
        let owners = gobby_core::process_identity::table::listening_on(port);
        match owners.as_slice() {
            [owner] if *owner == pid => ListenerOwner::Daemon,
            [] => ListenerOwner::Unobserved,
            _ => ListenerOwner::Foreign,
        }
    })
    .await
}

pub(super) struct LocalOperatorListener {
    pub(super) address: SocketAddr,
    pub(super) pid_file: PathBuf,
}

pub(super) enum LocalListenerError {
    Refused,
    Unverified,
}

impl From<LocalListenerError> for CommandError {
    fn from(error: LocalListenerError) -> Self {
        match error {
            LocalListenerError::Refused => Self::connection("daemon request failed"),
            LocalListenerError::Unverified => LocalOperatorListener::refusal(),
        }
    }
}

impl LocalOperatorListener {
    pub(super) async fn verify(&self) -> Result<(), LocalListenerError> {
        if let Some(identity) = self.checked_identity().await {
            match listener_owner(identity.pid, self.address.port()).await {
                Ok(ListenerOwner::Daemon) if self.checked_identity().await == Some(identity) => {
                    return Ok(());
                }
                Ok(ListenerOwner::Unobserved) => {}
                _ => return Err(LocalListenerError::Unverified),
            }
        }
        // The process table can omit an unreadable owner. A TCP refusal is the only
        // reason to give the existing unreachable diagnostic without proof of an owner.
        let connection = tokio::time::timeout(
            Duration::from_millis(250),
            tokio::net::TcpStream::connect(self.address),
        )
        .await;
        if matches!(connection, Ok(Err(error)) if error.kind() == ErrorKind::ConnectionRefused) {
            return Err(LocalListenerError::Refused);
        }
        Err(LocalListenerError::Unverified)
    }

    async fn checked_identity(&self) -> Option<CheckedDaemonIdentity> {
        let pid_file = self.pid_file.clone();
        tokio::task::spawn_blocking(move || read_checked_daemon(&pid_file))
            .await
            .ok()?
            .ok()?
    }

    pub(super) fn refusal() -> CommandError {
        CommandError {
            code: 1,
            message: "Error: Cannot verify the local Gobby daemon listener".into(),
        }
    }

    pub(super) fn loopback_address(url: &mut reqwest::Url) -> Result<SocketAddr, CommandError> {
        let ip = Self::local_listener_ip(url).ok_or_else(Self::refusal)?;
        url.set_ip_host(ip).map_err(|_| Self::refusal())?;
        let port = url.port_or_known_default().ok_or_else(Self::refusal)?;
        Ok(SocketAddr::new(ip, port))
    }

    pub(super) fn local_listener_ip(url: &reqwest::Url) -> Option<IpAddr> {
        let host = url.host_str()?;
        if matches!(host, "localhost" | "localhost.") {
            return Some(Ipv4Addr::LOCALHOST.into());
        }
        let ip = host.trim_matches(['[', ']']).parse::<IpAddr>().ok()?;
        match ip.to_canonical() {
            IpAddr::V4(address) if address.is_unspecified() => Some(Ipv4Addr::LOCALHOST.into()),
            IpAddr::V6(address) if address.is_unspecified() => Some(Ipv6Addr::LOCALHOST.into()),
            address if address.is_loopback() => Some(ip),
            _ => None,
        }
    }
}

/// The singleton's daemon, once it is also proved to be the only listener on its port.
pub(super) async fn serving_daemon(
    pid_file: &Path,
    port: u16,
) -> Result<Option<CheckedDaemonIdentity>, String> {
    let Some(identity) = checked_identity(pid_file.to_owned()).await? else {
        return Ok(None);
    };
    match listener_owner(identity.pid, port).await {
        // The PID can be reused during the inspection, so the identity must still be the same.
        Ok(ListenerOwner::Daemon) => match checked_identity(pid_file.to_owned()).await? {
            Some(current) if current == identity => Ok(Some(identity)),
            Some(_) => Err("the daemon identity changed during the listener check".into()),
            None => Ok(None),
        },
        Ok(ListenerOwner::Unobserved) => Ok(None),
        Ok(ListenerOwner::Foreign) => Err(format!(
            "the listener on port {port} does not belong exclusively to daemon PID {}",
            identity.pid
        )),
        Err(_) => Err("could not inspect the daemon's listener".into()),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartupLine {
    Heading,
    Waiting,
    Step,
    Error,
    Background,
}

#[derive(Debug, thiserror::Error)]
pub enum StartupFailure {
    #[error("The daemon process exited before startup readiness")]
    ChildExited,
    #[error("Backend unavailable: {reason}")]
    BackendRefused { reason: String },
    #[error("Backend unavailable: standby (another daemon holds the runtime lease)")]
    Standby,
    #[error("{message}")]
    TimedOut { message: String },
}

/// Await startup progress on the front door, emitting lines as the daemon reports them.
///
/// # Errors
///
/// Returns the observed refusal, early child exit, or a deadline failure.
pub async fn wait_until_ready(
    client: &OperatorClient,
    timeout: Duration,
    lease_window: Duration,
    mut child_exited: impl FnMut() -> bool,
    mut report: impl FnMut(StartupLine, &str),
) -> Result<Duration, StartupFailure> {
    let started = Instant::now();
    let deadline = started + timeout;
    let mut seen_states = HashSet::new();
    let mut last_backend = None;
    let mut standby_since: Option<Instant> = None;
    let mut initialization = Initialization::default();

    while let Some(remaining) = remaining_until(deadline) {
        if child_exited() {
            return Err(StartupFailure::ChildExited);
        }
        match client.probe(STARTUP_PATH, remaining).await {
            Probe::Answered {
                status: StatusCode::OK,
                body: Some(body),
            } => {
                standby_since = None;
                if let Ok(progress) = serde_json::from_value::<StartupProgress>(body) {
                    let done = progress.done;
                    initialization.report(progress, &mut report);
                    if done {
                        return Ok(started.elapsed());
                    }
                }
            }
            Probe::Answered {
                status: StatusCode::SERVICE_UNAVAILABLE,
                body: Some(body),
            } => {
                if let Some(backend) = BackendNotice::from_body(&body) {
                    match backend.state {
                        BackendState::Refused => {
                            return Err(StartupFailure::BackendRefused {
                                reason: backend.refusal_label(),
                            });
                        }
                        BackendState::Standby => match standby_since {
                            Some(first) if first.elapsed() >= lease_window => {
                                return Err(StartupFailure::Standby);
                            }
                            Some(_) => {}
                            None => standby_since = Some(Instant::now()),
                        },
                        BackendState::Down | BackendState::Starting => standby_since = None,
                    }
                    if seen_states.insert(backend.state) {
                        let waiting = backend.describe(", waiting: ");
                        report(
                            StartupLine::Waiting,
                            &format!("waiting for startup readiness: {waiting}"),
                        );
                    }
                    last_backend = Some(backend.describe("; last reported wait: "));
                }
            }
            _ => {}
        }
        sleep_until(deadline.min(Instant::now() + READINESS_INTERVAL)).await;
    }

    let detail = last_backend.map_or_else(
        || "no backend state reported".to_string(),
        |backend| format!("last reported {backend}"),
    );
    Err(StartupFailure::TimedOut {
        message: format!(
            "Startup readiness timed out after {:.0}s; {detail}",
            timeout.as_secs_f64()
        ),
    })
}

#[derive(Debug, thiserror::Error)]
#[error("Waiting for the daemon to stop timed out after {timeout:?}")]
pub struct StopTimeout {
    pub timeout: Duration,
}

/// Await a refused connection after stopping the daemon. A timeout or an HTTP error can
/// also come from a live daemon, so neither establishes that the listener has closed.
///
/// # Errors
///
/// Returns [`StopTimeout`] when the listener was not shown to have closed by the deadline.
pub async fn wait_until_stopped(
    client: &OperatorClient,
    timeout: Duration,
) -> Result<Duration, StopTimeout> {
    let started = Instant::now();
    let deadline = started + timeout;
    while let Some(remaining) = remaining_until(deadline) {
        if matches!(client.probe(HEALTH_PATH, remaining).await, Probe::Refused) {
            return Ok(started.elapsed());
        }
        sleep_until(deadline.min(Instant::now() + STOP_INTERVAL)).await;
    }
    Err(StopTimeout { timeout })
}

fn remaining_until(deadline: Instant) -> Option<Duration> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    (!remaining.is_zero()).then_some(remaining)
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum BackendState {
    Down,
    Starting,
    Standby,
    Refused,
}

impl BackendState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Down => "down",
            Self::Starting => "starting",
            Self::Standby => "standby",
            Self::Refused => "refused",
        }
    }
}

pub(super) struct BackendNotice<'a> {
    state: BackendState,
    target: &'a str,
    wait: Option<&'a str>,
    refusal: Option<&'a str>,
}

impl<'a> BackendNotice<'a> {
    pub(super) fn from_body(body: &'a Value) -> Option<Self> {
        if body["status"].as_str() != Some("unavailable") {
            return None;
        }
        let backend = &body["backend"];
        let state = match backend["state"].as_str()? {
            "down" => BackendState::Down,
            "starting" => BackendState::Starting,
            "standby" => BackendState::Standby,
            "refused" => BackendState::Refused,
            _ => return None,
        };
        Some(Self {
            state,
            target: backend["target"].as_str()?,
            wait: backend["wait"].as_str().filter(|wait| !wait.is_empty()),
            refusal: backend["refusal"]
                .as_str()
                .filter(|reason| !reason.is_empty()),
        })
    }

    pub(super) fn health_refusal(&self) -> Option<String> {
        match self.state {
            BackendState::Standby => {
                Some("standby (another daemon holds the runtime lease)".into())
            }
            BackendState::Refused => Some(self.refusal.map_or_else(
                || "refused".into(),
                |reason| format!("refused ({})", escape_terminal_text(reason)),
            )),
            BackendState::Down | BackendState::Starting => None,
        }
    }

    fn refusal_label(&self) -> String {
        self.refusal.map_or_else(
            || "refused".into(),
            |reason| escape_terminal_text(reason).into_owned(),
        )
    }

    fn describe(&self, wait_prefix: &str) -> String {
        let description = format!(
            "backend state '{}' at {}",
            self.state.as_str(),
            escape_terminal_text(self.target)
        );
        match self.wait {
            Some(wait) => format!("{description}{wait_prefix}{}", escape_terminal_text(wait)),
            None => description,
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct StartupProgress {
    steps_completed: Vec<String>,
    steps_scheduled: Vec<String>,
    errors: Vec<StartupError>,
    done: bool,
}

#[derive(Deserialize)]
struct StartupError {
    subsystem: String,
    error: String,
}

#[derive(Default)]
struct Initialization {
    steps: HashSet<String>,
    errors: HashSet<(String, String)>,
    heading_shown: bool,
}

impl Initialization {
    fn report(&mut self, progress: StartupProgress, report: &mut impl FnMut(StartupLine, &str)) {
        for step in progress.steps_completed {
            if !self.steps.contains(&step) {
                self.emit(report, StartupLine::Step, &escape_terminal_text(&step));
                self.steps.insert(step);
            }
        }
        for StartupError { subsystem, error } in progress.errors {
            let key = (subsystem, error);
            if !self.errors.contains(&key) {
                let line = format!(
                    "{}: {}",
                    escape_terminal_text(&key.0),
                    escape_terminal_text(&key.1)
                );
                self.emit(report, StartupLine::Error, &line);
                self.errors.insert(key);
            }
        }
        if progress.done && !progress.steps_scheduled.is_empty() {
            report(StartupLine::Heading, "Background tasks:");
            for task in progress.steps_scheduled {
                report(StartupLine::Background, &escape_terminal_text(&task));
            }
        }
    }

    fn emit(&mut self, report: &mut impl FnMut(StartupLine, &str), kind: StartupLine, line: &str) {
        if !self.heading_shown {
            report(StartupLine::Heading, "Subsystem initialization:");
            self.heading_shown = true;
        }
        report(kind, line);
    }
}
