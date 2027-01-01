//! `gobby start`: a direct or service launch, and the wait until the daemon is ready.

use super::operator::OperatorOutput;
use super::operator_dispatch::OperatorContext;

#[cfg(unix)]
use {
    super::daemon_probe::{listener_owner, wait_until_ready, ListenerOwner, StartupFailure},
    super::install_assets::managed_services_assets,
    super::operator::{escape_terminal_multiline, OperatorClient},
    super::service,
    gobby_core::bootstrap::{HubDatabaseBootstrap, RunMode},
    gobby_core::child::{
        resolve_executable, CancelSignal, Capture, ChildSpec, EnvPolicy, LeaderExit, LookupMode,
        ProviderEnvironment, RunOutcome, RunSpec,
    },
    gobby_core::dependencies::{
        collect_dependency_report, required_dependency_errors, DependencyOptions,
    },
    gobby_core::pid_file::{probe_daemon_lock, read_checked_daemon, ProbeState},
    gobby_core::tailscale::serve::{reconcile_exposures, McpMode},
    serde::Deserialize,
    std::ffi::{OsStr, OsString},
    std::fmt::Write,
    std::path::Path,
    std::time::{Duration, Instant},
};

#[cfg(unix)]
mod direct;

const USAGE: &str = "Usage: gobby start [OPTIONS]";
#[cfg(unix)]
const READINESS_TIMEOUT: Duration = Duration::from_secs(90);
#[cfg(unix)]
pub(super) const NODE_REFUSAL: &str = "datastore_mode: remote is a node; a node runs no Python daemon and never takes the hub lease. See docs/guides/shared-stack.md (Client setup).";

fn parse(arguments: &[String]) -> Result<bool, OperatorOutput> {
    use super::operator::escape_terminal_text;

    let mut verbose = false;
    for argument in arguments {
        match argument.as_str() {
            "-v" | "--verbose" => verbose = true,
            "--help" => {
                return Err(OperatorOutput {
                    stdout: format!(
                        "{USAGE}\n\n  Start the Gobby daemon.\n\nOptions:\n  -v, --verbose  Enable verbose debug output\n  --help         Show this message and exit.\n"
                    ),
                    ..OperatorOutput::default()
                });
            }
            argument => {
                let detail = if argument.starts_with('-') {
                    let name = argument.split_once('=').map_or(argument, |(name, _)| name);
                    format!("No such option '{}'.", escape_terminal_text(name))
                } else {
                    format!(
                        "Got unexpected extra argument ({})",
                        escape_terminal_text(argument)
                    )
                };
                return Err(OperatorOutput {
                    exit: 2,
                    stdout: String::new(),
                    stderr: format!(
                        "{USAGE}\nTry 'gobby start --help' for help.\n\nError: {detail}\n"
                    ),
                });
            }
        }
    }
    Ok(verbose)
}

fn fail(output: &mut OperatorOutput, message: &str) {
    output.exit = 1;
    output.stderr.push_str(message);
    output.stderr.push('\n');
}

fn activation_refusal(after_own_stop: bool) -> Option<&'static str> {
    if after_own_stop {
        None
    } else {
        gobby_core::activation::refusal("start", false)
    }
}

pub async fn run(arguments: &[String], context: &OperatorContext) -> OperatorOutput {
    start(arguments, context, false).await
}

pub(super) async fn start(
    arguments: &[String],
    context: &OperatorContext,
    after_own_stop: bool,
) -> OperatorOutput {
    #[cfg(unix)]
    {
        start_on_host(arguments, context, after_own_stop, dependencies).await
    }

    #[cfg(not(unix))]
    {
        let _ = context;
        if let Err(output) = parse(arguments) {
            return output;
        }
        let mut output = OperatorOutput::default();
        if let Some(reason) = activation_refusal(after_own_stop) {
            fail(&mut output, &format!("Refusing to start: {reason}"));
        } else {
            fail(
                &mut output,
                gobby_core::dependencies::unsupported_platform_error()
                    .unwrap_or("Native daemon start is unsupported on this platform."),
            );
        }
        output
    }
}

#[cfg(unix)]
async fn start_on_host(
    arguments: &[String],
    context: &OperatorContext,
    after_own_stop: bool,
    dependency_errors: impl FnOnce(&OperatorContext) -> Vec<String> + Send + 'static,
) -> OperatorOutput {
    let verbose = match parse(arguments) {
        Ok(verbose) => verbose,
        Err(output) => return output,
    };
    let mut output = OperatorOutput::default();
    if let Some(reason) = activation_refusal(after_own_stop) {
        fail(&mut output, &format!("Refusing to start: {reason}"));
        return output;
    }
    let bootstrap = match host_bootstrap(context) {
        Ok(bootstrap) => bootstrap,
        Err(error) => {
            fail(&mut output, &error);
            return output;
        }
    };
    if let Err(error) =
        start_checked(context, &bootstrap, verbose, dependency_errors, &mut output).await
    {
        fail(&mut output, &error);
    }
    output
}

/// The private bootstrap of a host that may run the daemon.
#[cfg(unix)]
pub(super) fn host_bootstrap(context: &OperatorContext) -> Result<HubDatabaseBootstrap, String> {
    if let Some(reason) = gobby_core::dependencies::unsupported_platform_error() {
        return Err(reason.into());
    }
    let bootstrap = gobby_core::bootstrap::private::read(&context.bootstrap_path())
        .map_err(|error| format!("Invalid bootstrap.yaml: {error}"))?;
    if bootstrap.mode == RunMode::Node {
        return Err(NODE_REFUSAL.into());
    }
    Ok(bootstrap)
}

#[cfg(unix)]
async fn start_checked(
    context: &OperatorContext,
    bootstrap: &HubDatabaseBootstrap,
    verbose: bool,
    dependency_errors: impl FnOnce(&OperatorContext) -> Vec<String> + Send + 'static,
    output: &mut OperatorOutput,
) -> Result<(), String> {
    let daemon = context.gdaemon().map_err(|error| error.message)?;
    let proof = oneshot(
        daemon.path(),
        context,
        bootstrap,
        [
            OsStr::new("start-proof"),
            OsStr::new("--local-only"),
            OsStr::new("--checkout"),
            context.cwd.as_os_str(),
        ],
        Duration::from_secs(30),
    )
    .await?;
    if verbose && !proof.trim().is_empty() {
        let _ = writeln!(output.stdout, "{}", proof.trim());
    }
    let dependency_context = context.clone();
    let errors = tokio::task::spawn_blocking(move || dependency_errors(&dependency_context))
        .await
        .map_err(|_| "Could not check startup dependencies")?;
    if !errors.is_empty() {
        return Err(errors.join("\n"));
    }
    let pid_file = context.gobby_home.join("gobby.pid");
    if !matches!(
        probe_daemon_lock(&pid_file),
        Ok(ProbeState::Absent | ProbeState::StaleReservation)
    ) {
        return Err(
            "Could not establish that the daemon is stopped. Run `gobby stop` first.".into(),
        );
    }
    let services = oneshot(
        daemon.path(),
        context,
        bootstrap,
        managed_services_start_args(&context.gobby_home),
        Duration::from_secs(300),
    )
    .await?;
    if !services.trim().is_empty() {
        let _ = writeln!(output.stdout, "{}", services.trim());
    }
    launch_on_host(daemon.path(), context, bootstrap, verbose, output).await
}

#[cfg(unix)]
#[doc(hidden)]
pub fn managed_services_start_args(home: &Path) -> Vec<OsString> {
    vec![
        "managed-services".into(),
        "start".into(),
        "--verify-start-srt".into(),
        "--require-schema-owner".into(),
        "--assets".into(),
        managed_services_assets(home).into_os_string(),
    ]
}

#[cfg(unix)]
fn dependencies(context: &OperatorContext) -> Vec<String> {
    required_dependency_errors(&collect_dependency_report(&DependencyOptions {
        gobby_home: context.gobby_home.clone(),
        search_path: context.search_path.clone().unwrap_or_default(),
        managed_services: context
            .gobby_home
            .join("services/docker-compose.yml")
            .is_file(),
        srt: None,
        include_ocr: true,
        deadline: Some(Instant::now() + Duration::from_secs(20)),
    }))
}

#[cfg(unix)]
pub(super) fn service_is_test_protected() -> bool {
    std::env::var_os("GOBBY_TEST_PROTECT").is_some_and(|value| {
        !matches!(
            value.to_string_lossy().trim().to_ascii_lowercase().as_str(),
            "" | "0" | "false" | "no" | "off"
        )
    })
}

#[cfg(unix)]
async fn launch_on_host(
    daemon: &Path,
    context: &OperatorContext,
    bootstrap: &HubDatabaseBootstrap,
    verbose: bool,
    output: &mut OperatorOutput,
) -> Result<(), String> {
    use service::selection::StartRoute;
    let route = if service_is_test_protected() {
        StartRoute::Direct
    } else {
        service::installed_for_start(context).map_err(|error| error.to_string())?
    };
    if matches!(route, StartRoute::Service) {
        let _ = writeln!(output.stdout, "Starting via OS service manager...");
        service::service_start(context)
            .await
            .map_err(|error| format!("Service start failed: {error}"))?;
        let pid_file = context.gobby_home.join("gobby.pid");
        let identity = read_checked_daemon(&pid_file)
            .ok()
            .flatten()
            .ok_or("The service manager did not publish a daemon identity")?;
        let stopped = || read_checked_daemon(&pid_file).ok().flatten().as_ref() != Some(&identity);
        let ready = readiness(identity.pid, bootstrap, READINESS_TIMEOUT, output, stopped).await;
        if stopped() {
            return Err("Daemon process exited during service startup".into());
        }
        ready.map_err(|error| error.diagnostic(identity.pid, bootstrap))?;
        exposures(daemon, context, bootstrap, output).await;
        if stopped() {
            return Err("Daemon process exited during service startup".into());
        }
        let _ = writeln!(
            output.stdout,
            "Daemon started via OS service (PID: {})",
            identity.pid
        );
    } else {
        if matches!(route, StartRoute::DifferentConfig) {
            let bootstrap = context.bootstrap_path();
            let path =
                super::operator::escape_terminal_text(&bootstrap.to_string_lossy()).into_owned();
            let _ = writeln!(
                output.stdout,
                "Starting directly with {path}. The installed service keeps its own configuration."
            );
        }
        let _ = writeln!(output.stdout, "Starting Gobby daemon...");
        let pid = direct::launch(
            daemon,
            context,
            bootstrap,
            verbose,
            READINESS_TIMEOUT,
            output,
        )
        .await?;
        let _ = writeln!(
            output.stdout,
            "Daemon started (PID: {pid}, HTTP: {}, WS: {})",
            bootstrap.daemon_port, bootstrap.websocket_port
        );
    }
    Ok(())
}

#[cfg(unix)]
#[derive(Debug, thiserror::Error)]
enum ReadinessError {
    #[error(transparent)]
    Probe(#[from] StartupFailure),
    #[error("{0}")]
    Local(String),
}

#[cfg(unix)]
impl ReadinessError {
    fn diagnostic(&self, pid: u32, bootstrap: &HubDatabaseBootstrap) -> String {
        let reason = startup_text(&self.to_string(), bootstrap);
        if matches!(self, Self::Probe(StartupFailure::TimedOut { .. })) {
            format!("{reason}. Daemon PID {pid} is still running. Check `gobby status`.")
        } else {
            reason
        }
    }
}

#[cfg(unix)]
async fn readiness(
    pid: u32,
    bootstrap: &HubDatabaseBootstrap,
    timeout: Duration,
    output: &mut OperatorOutput,
    mut stopped: impl FnMut() -> bool,
) -> Result<(), ReadinessError> {
    let port = bootstrap.daemon_port;
    let started = Instant::now();
    loop {
        if stopped() {
            return Err(StartupFailure::ChildExited.into());
        }
        if has_readiness_listener(pid, port).await? {
            break;
        }
        let remaining = timeout.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return Err(StartupFailure::TimedOut {
                message: format!(
                    "Startup readiness timed out waiting for daemon PID {pid} to bind port {port}"
                ),
            }
            .into());
        }
        tokio::time::sleep(remaining.min(Duration::from_millis(500))).await;
    }
    let url = gobby_core::daemon_url::local_daemon_url(&bootstrap.bind_host, port);
    // Startup progress is public. Keep the local credential out of readiness requests.
    let client =
        OperatorClient::new(&url, None).map_err(|error| ReadinessError::Local(error.message))?;
    wait_until_ready(
        &client,
        timeout.saturating_sub(started.elapsed()),
        bootstrap.lease_heartbeat_timeout,
        stopped,
        |_, line| {
            let _ = writeln!(output.stdout, "{}", startup_text(line, bootstrap));
        },
    )
    .await?;
    if !has_readiness_listener(pid, port).await? {
        return Err(ReadinessError::Local(format!(
            "Daemon PID {pid} lost its readiness listener on port {port}"
        )));
    }
    let _ = writeln!(
        output.stdout,
        "Startup readiness passed ({:.1}s)",
        started.elapsed().as_secs_f64()
    );
    Ok(())
}

#[cfg(unix)]
async fn has_readiness_listener(pid: u32, port: u16) -> Result<bool, ReadinessError> {
    let owner = listener_owner(pid, port)
        .await
        .map_err(|_| ReadinessError::Local("Could not inspect the readiness listener".into()))?;
    match owner {
        ListenerOwner::Daemon => Ok(true),
        ListenerOwner::Unobserved => Ok(false),
        ListenerOwner::Foreign => Err(ReadinessError::Local(format!(
            "The readiness listener on port {port} does not belong exclusively to daemon PID {pid}"
        ))),
    }
}

#[cfg(unix)]
pub(super) fn launch_environment(context: &OperatorContext) -> ProviderEnvironment {
    let mut environment: ProviderEnvironment = [
        (
            "GOBBY_HOME".into(),
            context.gobby_home.as_os_str().to_owned(),
        ),
        (
            "GOBBY_NATIVE_BIN_DIR".into(),
            context.bin_dir.as_os_str().to_owned(),
        ),
    ]
    .into();
    if let Some(path) = &context.config_path {
        environment.insert(
            gobby_core::bootstrap::BOOTSTRAP_PATH_ENV.into(),
            path.as_os_str().to_owned(),
        );
    }
    environment
}

#[cfg(unix)]
pub(super) fn inherited_environment() -> ProviderEnvironment {
    std::env::vars_os()
        .filter(|(key, _)| key != gobby_core::bootstrap::BOOTSTRAP_PATH_ENV)
        .collect()
}

#[cfg(unix)]
pub(super) async fn oneshot(
    daemon: &Path,
    context: &OperatorContext,
    bootstrap: &HubDatabaseBootstrap,
    args: impl IntoIterator<Item = impl Into<std::ffi::OsString>>,
    limit: Duration,
) -> Result<String, String> {
    if !daemon.is_absolute() {
        return Err("The gdaemon executable path must be absolute.".into());
    }
    let child = ChildSpec::new(daemon.as_os_str(), &context.cwd)
        .args(args)
        .env(
            inherited_environment(),
            EnvPolicy::Inherit {
                remove: &["GOBBY_BACKEND_COMMAND"],
                overlay: launch_environment(context),
            },
        );
    let spec = RunSpec {
        child,
        stdin: None,
        stdout: Capture::Head(64 * 1024),
        stderr: Capture::Tail(16 * 1024),
        leader_exit: LeaderExit::Return,
    };
    match gobby_core::child::run(spec, Instant::now() + limit, CancelSignal::new()).await {
        RunOutcome::Exited {
            code: 0, capture, ..
        } if capture.io.is_none() => {
            String::from_utf8(capture.stdout).map_err(|_| "Invalid gdaemon reply".into())
        }
        RunOutcome::Exited { code, capture, .. } => {
            let text = String::from_utf8_lossy(&capture.stderr);
            let text = if capture.stderr_total > capture.stderr.len() as u64 {
                text.split_once('\n').map_or("", |(_, rest)| rest)
            } else {
                &text
            };
            let detail = startup_text(text.trim(), bootstrap);
            if detail.is_empty() {
                Err(format!("gdaemon command failed (exit {code})"))
            } else {
                Err(detail)
            }
        }
        RunOutcome::TimedOut { .. } => Err("gdaemon command timed out".into()),
        _ => Err("gdaemon command failed".into()),
    }
}

#[cfg(unix)]
pub(super) fn startup_text(text: &str, bootstrap: &HubDatabaseBootstrap) -> String {
    use reqwest::Url;

    let mut safe = text.to_owned();
    if let Some(database) = &bootstrap.database_url {
        safe = gobby_core::degradation::redact_database_diagnostic(&safe, database);
        if let Ok(url) = Url::parse(database) {
            if let Some(host) = url.host_str().filter(|host| !host.is_empty()) {
                if let Some(port) = url.port() {
                    safe = safe.replace(&format!("{host}:{port}"), "<redacted database address>");
                }
                safe = safe.replace(host, "<redacted database host>");
            }
        }
    }
    if let Some(key) = bootstrap.api_key.as_deref().filter(|key| !key.is_empty()) {
        safe = safe.replace(key, "<redacted credential>");
    }
    let safe: String = safe
        .split_inclusive(char::is_whitespace)
        .map(|word| {
            let lower = word.to_ascii_lowercase();
            if lower.contains("postgresql://") || lower.contains("postgres://") {
                let end = word.trim_end_matches(char::is_whitespace).len();
                format!("<redacted database url>{}", &word[end..])
            } else {
                word.to_owned()
            }
        })
        .collect();
    let safe = gobby_core::redaction::redact_and_bound(&safe, 8 * 1024).unwrap_or_default();
    escape_terminal_multiline(&safe).into_owned()
}

#[cfg(unix)]
#[derive(Deserialize)]
struct Exposures {
    ui: Option<Exposure>,
    mcp: Option<Exposure>,
    error: Option<serde_json::Value>,
}

#[cfg(unix)]
#[derive(Deserialize)]
struct Exposure {
    mode: String,
    port: u16,
}

#[cfg(unix)]
async fn exposures(
    daemon: &Path,
    context: &OperatorContext,
    bootstrap: &HubDatabaseBootstrap,
    output: &mut OperatorOutput,
) {
    let warn = |output: &mut OperatorOutput, message: &str| {
        let _ = writeln!(
            output.stderr,
            "Warning: {}",
            startup_text(message, bootstrap)
        );
    };
    let report = oneshot(
        daemon,
        context,
        bootstrap,
        ["status-read"],
        Duration::from_secs(10),
    )
    .await;
    let report: Exposures = match report.ok().and_then(|report| {
        let mut report: serde_json::Value = serde_json::from_str(&report).ok()?;
        serde_json::from_value(report.get_mut("exposures")?.take()).ok()
    }) {
        Some(report) => report,
        None => return warn(output, "Could not read daemon exposure settings"),
    };
    if report.error.is_some() {
        return warn(output, "Daemon exposure settings are unavailable");
    }
    let ui = report
        .ui
        .filter(|row| row.mode == "tailnet")
        .map(|row| row.port);
    let mcp = report.mcp.and_then(|row| match row.mode.as_str() {
        "tailnet" => Some((McpMode::Tailnet, row.port)),
        "funnel" => Some((McpMode::Funnel, row.port)),
        _ => None,
    });
    if ui.is_none() && mcp.is_none() {
        return;
    }
    let local_bin = context.bin_dir.join("tailscale");
    let command = resolve_executable(
        local_bin.as_os_str(),
        &context.cwd,
        None,
        LookupMode::AbsolutePathOnly,
    )
    .or_else(|| {
        resolve_executable(
            OsStr::new("tailscale"),
            &context.cwd,
            context.search_path.as_deref(),
            LookupMode::AbsolutePathOnly,
        )
    });
    let Some(command) = command else {
        return warn(
            output,
            "Tailscale is unavailable; daemon exposures could not be reconciled",
        );
    };
    let port = bootstrap.daemon_port;
    match tokio::task::spawn_blocking(move || {
        reconcile_exposures(Path::new(&command), port, ui, mcp)
    })
    .await
    {
        Ok(results) => {
            for error in results.into_iter().filter_map(Result::err) {
                warn(output, &error.to_string());
            }
        }
        Err(_) => warn(output, "Daemon exposures could not be reconciled"),
    }
}

/// The start after the caller's own stop, for a private home without the installed tools.
#[cfg(all(test, unix))]
pub(super) async fn start_without_dependency_check(context: &OperatorContext) -> OperatorOutput {
    start_on_host(&[], context, true, |_| Vec::new()).await
}

#[cfg(all(test, unix))]
async fn launch(
    context: &OperatorContext,
    bootstrap: &HubDatabaseBootstrap,
    verbose: bool,
) -> OperatorOutput {
    let mut output = OperatorOutput::default();
    match context.gdaemon() {
        Ok(daemon) => {
            if let Err(reason) =
                launch_on_host(daemon.path(), context, bootstrap, verbose, &mut output).await
            {
                fail(&mut output, &reason);
            }
        }
        Err(error) => fail(&mut output, &error.message),
    }
    output
}

#[cfg(test)]
#[path = "start/tests.rs"]
mod tests;
