//! `gobby stop`: admission, handoff and run checks, then the daemon's shutdown.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use gobby_core::daemon_url::local_daemon_url;
use gobby_core::pid_file::{read_checked_daemon, CheckedDaemonIdentity, ProbeState};
use reqwest::header::HeaderValue;
use reqwest::StatusCode;
use serde_json::Value;
use tokio::time::{sleep_until, timeout_at, Instant};

use super::daemon_probe::serving_daemon;
use super::install_assets::managed_services_assets;
use super::operator::{escape_terminal_text, status_error, OperatorClient, OperatorOutput};
use super::operator_dispatch::OperatorContext;
use super::protected_runs::{clear_proved_runs, unknown_runs};
use super::restart::seat_address;
use super::service::{recover_service_stop, service_stop_hold_refusal, ServiceStopRecovery};

mod local;

#[cfg(test)]
#[path = "stop/tests.rs"]
mod tests;

const USAGE: &str = "Usage: gobby stop [OPTIONS]";
const HELP: &str = concat!(
    "Usage: gobby stop [OPTIONS]\n\n  Stop the Gobby daemon.\n\nOptions:\n",
    "  --docker     Stop Docker containers too.\n",
    "  --force      Interrupt protected runs and pending handoffs.\n",
    "  --wait       Wait for protected runs and pending handoffs.\n",
    "  --terminals  Stop the terminal host too.\n",
    "  --help       Show this message and exit.\n",
);
const HANDOFF_POLL: Duration = Duration::from_secs(1);
const HANDOFF_WAIT: Duration = Duration::from_secs(30 * 60);
const IDENTITY_CHANGED: &str = "the daemon identity changed before shutdown";

#[derive(Default)]
pub(super) struct Options {
    pub(super) docker: bool,
    pub(super) force: bool,
    pub(super) wait: bool,
    pub(super) terminals: bool,
    /// A start follows, so the daemon records a restart. `gobby stop` never sets it.
    pub(super) restart: bool,
    pub(super) checked_only: bool,
}

impl Options {
    fn parse(arguments: &[String]) -> Result<Self, OperatorOutput> {
        let mut options = Self::default();
        let mut positional = Vec::new();
        let mut end_of_options = false;
        for argument in arguments {
            if end_of_options {
                positional.push(argument.as_str());
                continue;
            }
            match argument.as_str() {
                "--docker" => options.docker = true,
                "--force" => options.force = true,
                "--wait" => options.wait = true,
                "--terminals" => options.terminals = true,
                "--" => end_of_options = true,
                "--help" => {
                    return Err(OperatorOutput {
                        stdout: HELP.into(),
                        ..OperatorOutput::default()
                    });
                }
                argument if argument.starts_with('-') && argument != "-" => {
                    let (name, value) = argument
                        .split_once('=')
                        .map_or((argument, false), |(name, _)| (name, true));
                    let message = if value
                        && matches!(
                            name,
                            "--docker" | "--force" | "--wait" | "--terminals" | "--help"
                        ) {
                        format!(
                            "Option '{}' does not take a value.",
                            escape_terminal_text(name)
                        )
                    } else {
                        format!("No such option '{}'.", escape_terminal_text(name))
                    };
                    return Err(usage_error(&message));
                }
                argument => positional.push(argument),
            }
        }
        if !positional.is_empty() {
            let joined = positional.join(" ");
            let label = if positional.len() == 1 {
                "argument"
            } else {
                "arguments"
            };
            return Err(usage_error(&format!(
                "Got unexpected extra {label} ({})",
                escape_terminal_text(&joined)
            )));
        }
        if options.force && options.wait {
            return Err(usage_error("--force and --wait are mutually exclusive"));
        }
        Ok(options)
    }
}

fn usage_error(message: &str) -> OperatorOutput {
    OperatorOutput {
        exit: 2,
        stderr: format!("{USAGE}\nTry 'gobby stop --help' for help.\n\nError: {message}\n"),
        ..OperatorOutput::default()
    }
}

pub async fn run(arguments: &[String], context: &OperatorContext) -> OperatorOutput {
    run_with_admission(arguments, context, || {
        gobby_core::activation::refusal("stop", false)
    })
    .await
}

pub(super) async fn run_with_admission(
    arguments: &[String],
    context: &OperatorContext,
    admission: impl FnOnce() -> Option<&'static str>,
) -> OperatorOutput {
    let options = match Options::parse(arguments) {
        Ok(options) => options,
        Err(output) => return output,
    };
    let mut output = OperatorOutput::default();
    if let Some(refusal) = admission() {
        refuse(&mut output, refusal);
        return output;
    }
    stop_admitted(context, &options, output).await
}

/// The stop half of a full restart, which has its own admission.
pub(super) async fn stop_for_restart(
    context: &OperatorContext,
    options: &Options,
) -> OperatorOutput {
    stop_admitted(context, options, OperatorOutput::default()).await
}

async fn stop_admitted(
    context: &OperatorContext,
    options: &Options,
    mut output: OperatorOutput,
) -> OperatorOutput {
    if let Err(error) = stop(context, options, &mut output).await {
        refuse(&mut output, &error);
    }
    output
}

async fn stop(
    context: &OperatorContext,
    options: &Options,
    output: &mut OperatorOutput,
) -> Result<(), String> {
    let pid_file = context.gobby_home.join("gobby.pid");
    let identity = singleton(context, &pid_file).await?;
    output.stdout.push_str("Stopping Gobby daemon...\n");
    if let Some(identity) = identity {
        let (port, client) = local_daemon(context, options.checked_only)?;
        let prove = async || prove_serving(&pid_file, port, &identity).await;
        // No route can take this stop. `gdaemon` proves the missing listener again.
        let unheard = options.force
            && !options.checked_only
            && !options.terminals
            && matches!(serving_daemon(&pid_file, port).await, Ok(None));
        if unheard {
            step(output, &unknown_runs("the daemon has no listener"), false);
            if !signal_stop(context, &identity, options, output).await? {
                return Err("a handoff is pending".into());
            }
        } else {
            if !clear_proved_runs(
                &client,
                prove,
                options.force,
                options.wait,
                |message, error| step(output, message, error),
            )
            .await
            {
                output.exit = 1;
                return Ok(());
            }
            request_stop(
                context, &client, &pid_file, &identity, options, output, prove,
            )
            .await?;
        }
        finish_stop(&identity, || remove_service(context, &identity)).await?;
        step(output, "Daemon stopped", false);
    } else if options.checked_only {
        return Err("the running service does not have a checked daemon identity".into());
    } else {
        step(output, "Daemon is not running", false);
    }
    if options.docker {
        stop_containers(context, output).await?;
    }
    Ok(())
}

/// The daemon's local port and a client for it. A configured address counts only on loopback,
/// where the listener can be proved before it gets the operator key.
fn local_daemon(
    context: &OperatorContext,
    exact_bootstrap: bool,
) -> Result<(u16, OperatorClient), String> {
    let endpoint = context
        .daemon_endpoint()
        .map_err(|error| format!("Invalid bootstrap.yaml: {error}"))?;
    let port = if exact_bootstrap {
        endpoint.port
    } else {
        let configured = context.daemon_url().map_err(|error| error.message)?;
        seat_address(&configured).map_or(endpoint.port, |address| address.port())
    };
    let url = local_daemon_url(&endpoint.host, port);
    let client = if exact_bootstrap {
        OperatorClient::for_local_listener(&url, &context.gobby_home, &context.bootstrap_path())
    } else {
        let key = context.daemon_api_key();
        OperatorClient::new(&url, key.as_deref().map(str::trim))
    };
    client
        .map(|client| (port, client))
        .map_err(|error| error.message)
}

/// Both waits can be long, so this runs before every request that carries the key.
async fn prove_serving(
    pid_file: &Path,
    port: u16,
    identity: &CheckedDaemonIdentity,
) -> Result<(), String> {
    match serving_daemon(pid_file, port).await? {
        Some(current) if current == *identity => Ok(()),
        Some(_) => Err(IDENTITY_CHANGED.into()),
        // Nothing listens, so a request would only fail.
        None => Err("daemon request failed".into()),
    }
}

async fn singleton(
    context: &OperatorContext,
    pid_file: &Path,
) -> Result<Option<CheckedDaemonIdentity>, String> {
    let mut state = local::inspect(pid_file.to_owned(), false)
        .await
        .map_err(|error| format!("cannot inspect the singleton: {error}"))?;
    if matches!(
        state,
        ProbeState::LiveReservation | ProbeState::StaleReservation
    ) {
        state = local::inspect(pid_file.to_owned(), true)
            .await
            .map_err(|error| format!("cannot cancel the service start reservation: {error}"))?;
    }
    if state == ProbeState::Transitioning {
        match recover_service_stop(context)
            .await
            .map_err(|error| error.to_string())?
        {
            ServiceStopRecovery::Unsettled => return Err(service_stop_hold_refusal(pid_file)),
            ServiceStopRecovery::NoHold => {}
            ServiceStopRecovery::Cleared => {
                state = local::inspect(pid_file.to_owned(), false)
                    .await
                    .map_err(|error| format!("cannot inspect the singleton: {error}"))?;
            }
        }
    }
    match state {
        ProbeState::Absent => Ok(None),
        ProbeState::Daemon => checked_identity(pid_file.to_owned())
            .await?
            .map(Some)
            .ok_or_else(|| "the singleton does not prove the daemon's identity".to_owned()),
        ProbeState::Maintenance => Err("a maintenance campaign holds the singleton".into()),
        ProbeState::Transitioning => Err("the singleton is transitioning".into()),
        ProbeState::LiveReservation | ProbeState::StaleReservation => {
            Err("the service start reservation could not be cancelled".into())
        }
    }
}

pub(super) async fn checked_identity(
    pid_file: PathBuf,
) -> Result<Option<CheckedDaemonIdentity>, String> {
    tokio::task::spawn_blocking(move || read_checked_daemon(&pid_file))
        .await
        .map_err(|error| format!("cannot read the daemon identity: {error}"))?
        .map_err(|error| format!("cannot read the daemon identity: {error}"))
}

/// Stop an admitted offline operation's exact daemon through the checked route.
#[cfg(unix)]
pub(super) async fn stop_checked(
    context: &OperatorContext,
    client: &OperatorClient,
    identity: &CheckedDaemonIdentity,
    force: bool,
    wait: bool,
    prove: impl AsyncFnMut() -> Result<(), String>,
) -> Result<(), String> {
    let pid_file = context.gobby_home.join("gobby.pid");
    let options = Options {
        force,
        wait,
        checked_only: true,
        ..Options::default()
    };
    let mut output = OperatorOutput::default();
    request_stop(
        context,
        client,
        &pid_file,
        identity,
        &options,
        &mut output,
        prove,
    )
    .await?;
    finish_stop(identity, || remove_service(context, identity)).await
}

async fn request_stop(
    context: &OperatorContext,
    client: &OperatorClient,
    pid_file: &Path,
    identity: &CheckedDaemonIdentity,
    options: &Options,
    output: &mut OperatorOutput,
    mut prove: impl AsyncFnMut() -> Result<(), String>,
) -> Result<(), String> {
    let encoded = serde_json::to_vec(identity).map_err(|error| error.to_string())?;
    let header = HeaderValue::from_bytes(&encoded)
        .map_err(|_| "the daemon identity cannot be sent as a shutdown header".to_owned())?;
    let deadline = Instant::now() + HANDOFF_WAIT;
    let mut waiting = false;
    loop {
        let attempt = async {
            if checked_identity(pid_file.to_owned()).await?.as_ref() != Some(identity) {
                return Err(IDENTITY_CHANGED.into());
            }
            prove().await?;
            client
                .checked_shutdown(
                    header.clone(),
                    options.force,
                    options.terminals,
                    options.restart,
                )
                .await
                .map_err(|error| error.message)
        };
        let reply = match timeout_at(deadline, attempt).await {
            Ok(reply) => reply?,
            Err(_) => return Err("timed out waiting for pending handoffs".into()),
        };
        let status = reply.body.as_ref().and_then(|body| body["status"].as_str());
        match (reply.status, status) {
            (StatusCode::OK, Some("shutting_down")) => return Ok(()),
            (StatusCode::SERVICE_UNAVAILABLE, _) if options.checked_only => {
                return Err("the checked shutdown endpoint is unavailable".into());
            }
            (StatusCode::SERVICE_UNAVAILABLE, _) if options.terminals => {
                return Err(
                    "the daemon is unavailable and cannot stop the terminal host; \
                     run the stop again without --terminals"
                        .into(),
                );
            }
            (StatusCode::SERVICE_UNAVAILABLE, _) => {
                if signal_stop(context, identity, options, output).await? {
                    return Ok(());
                }
            }
            (StatusCode::CONFLICT, Some("handoff_pending")) => {}
            (StatusCode::CONFLICT, Some("stop_identity_mismatch")) => {
                return Err(IDENTITY_CHANGED.into());
            }
            (StatusCode::OK, _) => return Err("daemon did not confirm shutdown".into()),
            (status, _) => return Err(status_error(status)),
        }
        // A pending handoff holds the stop.
        if !options.wait {
            return Err("a handoff is pending; use --wait to defer or --force to interrupt".into());
        }
        if !waiting {
            step(output, "Waiting for pending handoffs to finish...", false);
            waiting = true;
        }
        sleep_until((Instant::now() + HANDOFF_POLL).min(deadline)).await;
        if Instant::now() >= deadline {
            return Err("timed out waiting for pending handoffs".into());
        }
    }
}

/// Has `gdaemon` prove and signal a daemon that cannot stop itself. `false` means that a
/// pending handoff holds the stop.
async fn signal_stop(
    context: &OperatorContext,
    identity: &CheckedDaemonIdentity,
    options: &Options,
    output: &mut OperatorOutput,
) -> Result<bool, String> {
    let gdaemon = context.gdaemon().map_err(|error| error.message)?;
    let home = context
        .gobby_home
        .to_str()
        .ok_or("invalid Gobby home path")?;
    let identity = serde_json::to_string(identity).map_err(|error| error.to_string())?;
    let mut arguments = vec!["stop-signal", "--identity", &identity];
    if options.force {
        arguments.push("--force");
    }
    if options.restart {
        arguments.push("--restart");
    }
    let reply = gdaemon
        .read(arguments, &[("GOBBY_HOME", home)])
        .await
        .map_err(|error| error.message)?;
    let answer: Value = serde_json::from_slice(&reply.stdout).unwrap_or_default();
    match answer["status"].as_str() {
        Some("shutting_down" | "signalled") => Ok(true),
        Some("killed") => {
            step(
                output,
                "The daemon outlived its exit limit and was ended with SIGKILL",
                false,
            );
            Ok(true)
        }
        Some("handoff_pending") => Ok(false),
        Some("identity_changed") => Err(IDENTITY_CHANGED.into()),
        Some("stop_in_progress") => Err("a daemon stop is already in progress".into()),
        Some("incomplete") => {
            Err("incomplete stop: the daemon was signalled, but its exit is unconfirmed".into())
        }
        Some("refused") if answer["reason"] == "guard_unavailable" => Err(
            "pending handoffs could not be checked, so the unavailable daemon was not signalled; \
             use --force to stop it without that check"
                .into(),
        ),
        Some("refused") => Err(format!(
            "the unavailable daemon was not signalled ({})",
            answer["reason"].as_str().unwrap_or("no reason given")
        )),
        _ => Err("gdaemon stop-signal gave no valid answer".into()),
    }
}

async fn finish_stop(
    identity: &CheckedDaemonIdentity,
    remove_service: impl AsyncFnOnce() -> io::Result<()>,
) -> Result<(), String> {
    local::wait_for_exit(identity)
        .await
        .map_err(|error| format!("incomplete stop: {error}"))?;
    remove_service().await.map_err(|error| {
        format!(
            "incomplete stop: the admitted daemon exited. Service shutdown is unconfirmed: {error}"
        )
    })
}

async fn remove_service(
    context: &OperatorContext,
    identity: &CheckedDaemonIdentity,
) -> io::Result<()> {
    #[cfg(unix)]
    {
        super::service::stop_service_after_daemon_exit(context, identity).await
    }
    #[cfg(not(unix))]
    {
        let _ = identity;
        let state = local::inspect(context.gobby_home.join("gobby.pid"), false).await?;
        if state != ProbeState::Absent {
            return Err(io::Error::other("the singleton is no longer free"));
        }
        Ok(())
    }
}

async fn stop_containers(
    context: &OperatorContext,
    output: &mut OperatorOutput,
) -> Result<(), String> {
    let gdaemon = context.gdaemon().map_err(|error| error.message)?;
    let home = context
        .gobby_home
        .to_str()
        .ok_or("invalid Gobby home path")?;
    output.stdout.push_str("Stopping Docker containers...\n");
    let reply = gdaemon
        .read(
            managed_services_stop_args(&context.gobby_home),
            &[("GOBBY_HOME", home)],
        )
        .await
        .map_err(|error| error.message)?;
    if reply.exit != 0 {
        return Err(format!("Docker stop failed (gdaemon exit {})", reply.exit));
    }
    Ok(())
}

#[doc(hidden)]
pub fn managed_services_stop_args(home: &Path) -> Vec<OsString> {
    vec![
        "managed-services".into(),
        "stop".into(),
        "--assets".into(),
        managed_services_assets(home).into_os_string(),
    ]
}

fn refuse(output: &mut OperatorOutput, message: &str) {
    output.exit = 1;
    step(output, &format!("Refusing to stop: {message}"), true);
}

pub(super) fn step(output: &mut OperatorOutput, message: &str, error: bool) {
    let (stream, marker) = if error {
        (&mut output.stderr, "!")
    } else {
        (&mut output.stdout, "+")
    };
    stream.push_str(&format!("  {marker} {}\n", escape_terminal_text(message)));
}
