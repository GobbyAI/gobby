//! `gobby restart`: the daemon's own restart route, or a stop and a start.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Duration;

use gobby_core::bootstrap::DEFAULT_LEASE_HEARTBEAT_TIMEOUT;
use gobby_core::local_token::AGENT_API_TOKEN_ENV;
use gobby_core::pid_file::recorded_daemon_generation;
use gobby_core::process_identity::table::{process_state, ProcessState};
use reqwest::{StatusCode, Url};
use serde_json::Value;
use tokio::time::{sleep, Instant};

use super::daemon_probe::{wait_until_ready, HEALTH_PATH};
use super::operator::{
    escape_terminal_text, probe::Probe, status_error, OperatorClient, OperatorOutput,
};
use super::operator_dispatch::OperatorContext;
use super::stop::{checked_identity, step};

#[cfg(unix)]
mod host;
#[cfg(unix)]
pub(super) use host::prove_start;
mod seat;
#[cfg(test)]
mod tests;

const USAGE: &str = "Usage: gobby restart [OPTIONS]";
const HELP: &str = concat!(
    "Usage: gobby restart [OPTIONS]\n\n",
    "  Restart the daemon's backend, or stop and start the whole daemon with --full.\n\n",
    "Options:\n",
    "  -v, --verbose  Enable verbose debug output\n",
    "  --full         Stop and start the whole daemon.\n",
    "  --docker       Restart the managed containers too.\n",
    "  --force        Interrupt protected runs and pending handoffs.\n",
    "  --wait         Wait for protected runs and pending handoffs.\n",
    "  --terminals    Restart the terminal host too, ending every native terminal.\n",
    "  --help         Show this message and exit.\n",
);
const EXCLUSIVE: &str = "--force and --wait are mutually exclusive";
const LEFT_ALONE: &str = "The running daemon was left alone.";
const NO_DAEMON: &str = "no daemon answers, so this seat sent no restart request";
const WHOLE_DAEMON: &str =
    "a spawned seat may restart only through the daemon route; --full and --docker need the operator";
const UNCONFIRMED: &str = "The restart was requested but could not be confirmed";
const READINESS_TIMEOUT: Duration = Duration::from_secs(90);
const RESTART_TIMEOUT: Duration = Duration::from_secs(75);
const HEALTH_TIMEOUT: Duration = Duration::from_secs(5);
/// Each attempt makes the route prove the start again, so this is slower than the stop's poll.
const WAIT_POLL: Duration = Duration::from_secs(5);
const WAIT_LIMIT: Duration = Duration::from_secs(30 * 60);
const REPLACEMENT_POLL: Duration = Duration::from_millis(100);

#[derive(Default)]
struct Options {
    verbose: bool,
    full: bool,
    docker: bool,
    force: bool,
    wait: bool,
    terminals: bool,
}

impl Options {
    fn parse(arguments: &[String]) -> Result<Self, OperatorOutput> {
        let mut options = Self::default();
        for argument in arguments {
            match argument.as_str() {
                "-v" | "--verbose" => options.verbose = true,
                "--full" => options.full = true,
                "--docker" => options.docker = true,
                "--force" => options.force = true,
                "--wait" => options.wait = true,
                "--terminals" => options.terminals = true,
                "--help" => {
                    return Err(OperatorOutput {
                        stdout: HELP.into(),
                        ..OperatorOutput::default()
                    });
                }
                argument if argument.starts_with('-') && argument != "-" => {
                    let name = argument.split_once('=').map_or(argument, |(name, _)| name);
                    return Err(usage_error(&format!(
                        "No such option '{}'.",
                        escape_terminal_text(name)
                    )));
                }
                argument => {
                    return Err(usage_error(&format!(
                        "Got unexpected extra argument ({})",
                        escape_terminal_text(argument)
                    )));
                }
            }
        }
        Ok(options)
    }
}

fn usage_error(message: &str) -> OperatorOutput {
    OperatorOutput {
        exit: 2,
        stderr: format!("{USAGE}\nTry 'gobby restart --help' for help.\n\nError: {message}\n"),
        ..OperatorOutput::default()
    }
}

/// Why a restart ended without a proved new daemon.
enum Halt {
    /// The daemon was not asked, or it declined.
    Refused(String),
    /// A request went out and its result is unknown.
    Unconfirmed(String),
}

impl Halt {
    fn report(self, output: &mut OperatorOutput) {
        output.exit = 1;
        match self {
            Self::Refused(reason) => {
                step(output, &format!("Refusing to restart: {reason}"), true);
            }
            Self::Unconfirmed(reason) => step(output, &reason, true),
        }
    }
}

pub async fn run(arguments: &[String], context: &OperatorContext) -> OperatorOutput {
    if gobby_core::activation::caller_is_spawned() {
        return run_seat(arguments, &context.gobby_home).await;
    }
    run_with_admission(arguments, context, READINESS_TIMEOUT, || {
        gobby_core::activation::refusal("restart", false)
    })
    .await
}

async fn run_with_admission(
    arguments: &[String],
    context: &OperatorContext,
    readiness: Duration,
    admission: impl FnOnce() -> Option<&'static str>,
) -> OperatorOutput {
    let options = match Options::parse(arguments) {
        Ok(options) => options,
        Err(output) => return output,
    };
    let mut output = OperatorOutput::default();
    if let Some(reason) = admission() {
        return untouched(output, reason.into());
    }
    #[cfg(unix)]
    {
        let bootstrap = match host::prove_start(context, options.verbose, &mut output).await {
            Ok(bootstrap) => bootstrap,
            Err(reason) => return untouched(output, reason),
        };
        if options.force && options.wait {
            return usage_error(EXCLUSIVE);
        }
        if let Err(halt) =
            host::restart(context, &bootstrap, &options, readiness, &mut output).await
        {
            halt.report(&mut output);
        }
        output
    }
    #[cfg(not(unix))]
    {
        // Without a native start, a stop would leave no daemon.
        let _ = (context, readiness, options);
        untouched(
            output,
            "native daemon start is unsupported on this platform".into(),
        )
    }
}

fn untouched(mut output: OperatorOutput, reason: String) -> OperatorOutput {
    Halt::Refused(reason).report(&mut output);
    step(&mut output, LEFT_ALONE, false);
    output
}

/// A seat restarts only through the route, signed with its own credential. It sends no bearer,
/// reads no bootstrap and proves no start itself.
async fn run_seat(arguments: &[String], home: &Path) -> OperatorOutput {
    let options = match Options::parse(arguments) {
        Ok(options) => options,
        Err(output) => return output,
    };
    let mut output = OperatorOutput::default();
    if options.full || options.docker {
        Halt::Refused(WHOLE_DAEMON.into()).report(&mut output);
        return output;
    }
    if options.force && options.wait {
        return usage_error(EXCLUSIVE);
    }
    if let Err(halt) = seat_restart(&options, home, &mut output).await {
        halt.report(&mut output);
    }
    output
}

async fn seat_restart(
    options: &Options,
    home: &Path,
    output: &mut OperatorOutput,
) -> Result<(), Halt> {
    let address = std::env::var("GOBBY_DAEMON_URL")
        .ok()
        .and_then(|url| seat_address(&url))
        .ok_or_else(|| Halt::Refused("this seat has no loopback daemon address".into()))?;
    let token = std::env::var(AGENT_API_TOKEN_ENV)
        .map_err(|_| Halt::Refused("this seat has no signed credential".into()))?;
    let url = format!("http://{address}");
    let public = OperatorClient::new(&url, None).map_err(|error| Halt::Refused(error.message))?;
    if !matches!(
        public.probe(HEALTH_PATH, HEALTH_TIMEOUT).await,
        Probe::Answered { .. }
    ) {
        return Err(Halt::Refused(NO_DAEMON.into()));
    }
    let pid_file = home.join("gobby.pid");
    let mut before = None;
    let backend_pid = request(options.wait, output, async || {
        // A sandboxed seat may be unable to read the record. It still sends its request.
        before = recorded_daemon_generation(&pid_file).ok().flatten();
        let response = seat::send_restart(address, &token, options.force, options.terminals)
            .await
            .map_err(|error| match error {
                seat::SeatRestartError::Request => Halt::Unconfirmed(error.to_string()),
                _ => Halt::Refused(error.to_string()),
            })?;
        let reply = OperatorClient::bounded_reply(response)
            .await
            .map_err(|error| Halt::Unconfirmed(error.message))?;
        Ok(answer(reply.status, reply.body.as_ref()))
    })
    .await?;
    let replacement = Replacement {
        url: &url,
        pid_file: &pid_file,
        before: before.as_deref(),
        backend_pid,
        lease_window: DEFAULT_LEASE_HEARTBEAT_TIMEOUT,
    };
    await_replacement(&replacement, READINESS_TIMEOUT, output).await
}

/// The seat's daemon, only when its address is plain HTTP on loopback.
fn seat_address(url: &str) -> Option<SocketAddr> {
    let url = Url::parse(url).ok().filter(|url| url.scheme() == "http")?;
    let host = url.host_str()?;
    let ip = if host == "localhost" {
        IpAddr::V4(Ipv4Addr::LOCALHOST)
    } else {
        host.trim_start_matches('[')
            .trim_end_matches(']')
            .parse()
            .ok()?
    };
    let port = url.port_or_known_default()?;
    ip.is_loopback().then_some(SocketAddr::new(ip, port))
}

/// The route's decision on one restart request.
enum Answer {
    Accepted {
        backend_pid: Option<u32>,
    },
    /// A protected run or a pending handoff holds the restart, so `--wait` asks again.
    Held(String),
    Refused(String),
    /// The daemon accepted, but its answer leaves nothing to confirm against.
    Unconfirmed(String),
}

fn answer(status: StatusCode, body: Option<&Value>) -> Answer {
    let text = |key: &str| body.and_then(|body| body[key].as_str());
    let message = || text("message").map_or_else(|| status_error(status), str::to_owned);
    match (status, text("status")) {
        (StatusCode::OK, Some("restarting")) => {
            let pid = body.and_then(|body| body.get("backend_pid"));
            let named = pid
                .and_then(Value::as_u64)
                .and_then(|pid| u32::try_from(pid).ok())
                .filter(|pid| *pid > 0);
            if named.is_some() || pid.is_some_and(Value::is_null) {
                Answer::Accepted { backend_pid: named }
            } else {
                Answer::Unconfirmed(format!(
                    "{UNCONFIRMED}: the daemon named no valid retiring process"
                ))
            }
        }
        (StatusCode::OK, Some("already_restarting"))
        | (StatusCode::CONFLICT, Some("start_refused")) => Answer::Refused(message()),
        (StatusCode::CONFLICT, Some("restart_protected" | "handoff_pending")) => {
            Answer::Held(message())
        }
        (StatusCode::OK, _) => Answer::Refused("the daemon did not confirm the restart".into()),
        (StatusCode::SERVICE_UNAVAILABLE, _) if text("code") == Some("shutdown_in_progress") => {
            Answer::Refused("Daemon is shutting down".into())
        }
        (status, _) => Answer::Refused(status_error(status)),
    }
}

/// Sends until the route accepts, and returns the process it retires.
async fn request(
    wait: bool,
    output: &mut OperatorOutput,
    mut send: impl AsyncFnMut() -> Result<Answer, Halt>,
) -> Result<Option<u32>, Halt> {
    let deadline = Instant::now() + WAIT_LIMIT;
    let mut reported = false;
    loop {
        match send().await? {
            Answer::Accepted { backend_pid } => {
                step(output, "Restart requested", false);
                return Ok(backend_pid);
            }
            Answer::Refused(reason) => return Err(Halt::Refused(reason)),
            Answer::Unconfirmed(reason) => return Err(Halt::Unconfirmed(reason)),
            Answer::Held(reason) if !wait => {
                return Err(Halt::Refused(format!(
                    "{reason}; use --wait to defer or --force to interrupt"
                )));
            }
            Answer::Held(reason) => {
                if !reported {
                    step(output, &format!("Waiting: {reason}"), false);
                    reported = true;
                }
            }
        }
        if Instant::now() + WAIT_POLL >= deadline {
            return Err(Halt::Refused(
                "timed out waiting for protected runs or pending handoffs".into(),
            ));
        }
        sleep(WAIT_POLL).await;
    }
}

struct Replacement<'a> {
    url: &'a str,
    pid_file: &'a Path,
    /// The generation that took the request, when the caller could read it.
    before: Option<&'a str>,
    backend_pid: Option<u32>,
    lease_window: Duration,
}

/// Proves that the old daemon is gone and the new one is ready, in one time limit.
/// The old daemon can still answer as ready right after it accepted the request.
async fn await_replacement(
    replacement: &Replacement<'_>,
    readiness: Duration,
    output: &mut OperatorOutput,
) -> Result<(), Halt> {
    let unconfirmed = || Halt::Unconfirmed(UNCONFIRMED.into());
    let deadline = Instant::now() + readiness;
    let retired = if let Some(pid) = replacement.backend_pid {
        await_exit(pid, deadline).await?;
        None
    } else {
        let before = replacement.before.ok_or_else(unconfirmed)?;
        await_generation(replacement.pid_file, before, deadline).await?;
        Some(before)
    };
    // Startup progress is public. Keep every credential out of readiness requests.
    let client = OperatorClient::new(replacement.url, None)
        .map_err(|error| Halt::Unconfirmed(error.message))?;
    wait_until_ready(
        &client,
        deadline.saturating_duration_since(Instant::now()),
        replacement.lease_window,
        || false,
        |_, line| step(output, line, false),
    )
    .await
    .map_err(|error| Halt::Unconfirmed(format!("{UNCONFIRMED}: {error}")))?;
    if let Some(before) = retired {
        // The record alone proves no lock holder, so check the new daemon once.
        let current = checked_identity(PathBuf::from(replacement.pid_file))
            .await
            .map_err(|error| Halt::Unconfirmed(format!("{UNCONFIRMED}: {error}")))?;
        if !current.is_some_and(|daemon| is_newer(&daemon.generation, before)) {
            return Err(unconfirmed());
        }
    }
    step(output, "Daemon restarted", false);
    Ok(())
}

async fn await_exit(pid: u32, deadline: Instant) -> Result<(), Halt> {
    let first = process_state(pid);
    loop {
        match (first, process_state(pid)) {
            (_, ProcessState::Zombie | ProcessState::Absent) => return Ok(()),
            // Another start time means that the PID was reused, so the old worker is gone.
            (ProcessState::Running(old), ProcessState::Running(new)) if old != new => {
                return Ok(());
            }
            _ => {}
        }
        if Instant::now() >= deadline {
            return Err(Halt::Unconfirmed(format!(
                "{UNCONFIRMED}: the previous worker is still running"
            )));
        }
        sleep(REPLACEMENT_POLL).await;
    }
}

async fn await_generation(pid_file: &Path, before: &str, deadline: Instant) -> Result<(), Halt> {
    loop {
        // A missing, half-written or unreadable record means that the new daemon is claiming.
        if let Ok(Some(now)) = recorded_daemon_generation(pid_file) {
            if is_newer(&now, before) {
                return Ok(());
            }
        }
        if Instant::now() >= deadline {
            return Err(Halt::Unconfirmed(UNCONFIRMED.into()));
        }
        sleep(REPLACEMENT_POLL).await;
    }
}

/// Generations are positive decimals without leading zeros and can exceed every integer type.
fn is_newer(now: &str, before: &str) -> bool {
    (now.len(), now) > (before.len(), before)
}
