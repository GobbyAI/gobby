//! `gobby service`: the launchd or systemd unit that keeps the daemon running.

use super::operator::OperatorOutput;
use super::operator_dispatch::OperatorContext;
pub use gobby_core::pid_file::ServiceStopRecovery;
use gobby_core::pid_file::{CheckedDaemonIdentity, UNSETTLED_SERVICE_STOP};

#[cfg(unix)]
use std::ffi::OsStr;
#[cfg(unix)]
use std::fs;
#[cfg(unix)]
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
#[cfg(unix)]
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::Output;
#[cfg(unix)]
use std::time::{Duration, Instant};

#[cfg(unix)]
mod launchd;
#[cfg(unix)]
mod manager_route;
#[cfg(unix)]
mod post_exit;
#[cfg(unix)]
pub(super) use post_exit::stop_service_after_daemon_exit;
#[cfg(unix)]
mod stop_client;
#[cfg(unix)]
mod systemd;
#[cfg(all(test, unix))]
mod tests;
#[cfg(unix)]
mod unit_text;

#[cfg(unix)]
use super::gdaemon_exec::Gdaemon;
#[cfg(unix)]
use gobby_core::pid_file::{
    cancel_issued_service_reservation, probe_daemon_lock, recover_service_stop_hold,
    require_service_stop_claim, service_start_acknowledged, PidFileClaim, ProbeState,
    ServiceReservation,
};
#[cfg(unix)]
use manager_route::ManagerRoute;

const USAGE: &str = "Usage: gobby service [OPTIONS] COMMAND [ARGS]...";
const HELP: &str = concat!(
    "Usage: gobby service [OPTIONS] COMMAND [ARGS]...\n\n",
    "  Manage the Gobby daemon as an OS-level service.\n\n",
    "Options:\n  --help  Show this message and exit.\n\n",
    "Commands:\n",
    "  disable    Temporarily stop the service without uninstalling.\n",
    "  enable     Re-enable the service after it was disabled.\n",
    "  install    Install Gobby as a system service for auto-start on boot.\n",
    "  status     Show OS service status.\n",
    "  uninstall  Remove the Gobby system service.\n",
);

fn output(exit: i32, stdout: impl Into<String>, stderr: impl Into<String>) -> OperatorOutput {
    OperatorOutput {
        exit,
        stdout: stdout.into(),
        stderr: stderr.into(),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Verb {
    Install,
    Uninstall,
    Status,
    Enable,
    Disable,
}

impl Verb {
    fn description(self) -> &'static str {
        match self {
            Self::Install => "Install Gobby as a system service for auto-start on boot.",
            Self::Uninstall => "Remove the Gobby system service.",
            Self::Status => "Show OS service status.",
            Self::Enable => "Re-enable the service after it was disabled.",
            Self::Disable => "Temporarily stop the service without uninstalling.",
        }
    }
}

fn parse(arguments: &[String]) -> Result<(Verb, bool, bool), OperatorOutput> {
    let Some((name, options)) = arguments.split_first() else {
        return Err(output(2, "", HELP));
    };
    let usage_error = |verb: &str, usage: &str, detail: String| {
        output(
            2,
            "",
            format!("{usage}\nTry '{verb} --help' for help.\n\nError: {detail}\n"),
        )
    };
    let verb = match name.as_str() {
        "--help" => return Err(output(0, HELP, "")),
        "install" => Verb::Install,
        "uninstall" => Verb::Uninstall,
        "status" => Verb::Status,
        "enable" => Verb::Enable,
        "disable" => Verb::Disable,
        unknown => {
            let detail = if unknown.starts_with('-') {
                format!("No such option '{unknown}'.")
            } else {
                format!("No such command '{unknown}'.")
            };
            return Err(usage_error("gobby service", USAGE, detail));
        }
    };
    let mut yes = false;
    let mut verbose = false;
    let command = format!("gobby service {name}");
    let usage = format!("Usage: {command} [OPTIONS]");
    for option in options {
        match (verb, option.as_str()) {
            (_, "--help") => {
                let extra = match verb {
                    Verb::Install => {
                        "  -v, --verbose  Legacy option. Native logging follows configuration.\n"
                    }
                    Verb::Uninstall => "  --yes      Skip confirmation.\n",
                    _ => "",
                };
                return Err(output(
                    0,
                    format!(
                    "{usage}\n\n  {}\n\nOptions:\n{extra}  --help  Show this message and exit.\n",
                    verb.description()
                ),
                    "",
                ));
            }
            (Verb::Install, "-v" | "--verbose") => verbose = true,
            (Verb::Uninstall, "--yes") => yes = true,
            (_, unknown) => {
                let detail = if unknown.starts_with('-') {
                    format!("No such option '{unknown}'.")
                } else {
                    format!("Got unexpected extra argument ({unknown})")
                };
                return Err(usage_error(&command, &usage, detail));
            }
        }
    }
    Ok((verb, yes, verbose))
}

fn report_verbose(mut response: OperatorOutput, verbose: bool) -> OperatorOutput {
    if verbose && response.exit == 0 {
        response.stderr.push_str(
            "Service install -v/--verbose has no effect. Native daemon logging follows its configuration.\n",
        );
    }
    response
}

pub async fn run(arguments: &[String], context: &OperatorContext) -> OperatorOutput {
    let (verb, yes, verbose) = match parse(arguments) {
        Ok(command) => command,
        Err(response) => return response,
    };
    #[cfg(unix)]
    {
        if let Err(response) = admit(verb) {
            return response;
        }
        let Some(backend) = Backend::host() else {
            return output(1, "", "No supported service manager on this platform.\n");
        };
        let Some(paths) = ServicePaths::host(context) else {
            return output(1, "", "Could not resolve an absolute home directory.\n");
        };
        let context = context.clone();
        let runtime = tokio::runtime::Handle::current();
        let response = tokio::task::spawn_blocking(move || {
            let route = match ManagerRoute::admit(backend) {
                Ok(route) => route,
                Err(error) => return output(1, "", format!("{error}\n")),
            };
            let manager =
                |program: &Path, args: &[&OsStr]| runtime.block_on(route.output(program, args));
            execute(
                (verb, yes),
                &context,
                &paths,
                (backend, StopDispatch::Gated(&runtime, &route)),
                manager,
                confirm_uninstall,
                await_successor,
            )
        })
        .await
        .unwrap_or_else(|_| output(1, "", "Service operation failed.\n"));
        report_verbose(response, verbose)
    }
    #[cfg(not(unix))]
    {
        let _ = (verb, yes, context);
        let message = gobby_core::dependencies::unsupported_platform_error()
            .unwrap_or("No supported service manager on this platform.");
        report_verbose(output(1, "", format!("{message}\n")), verbose)
    }
}

#[cfg(unix)]
fn admit(verb: Verb) -> Result<(), OperatorOutput> {
    if verb != Verb::Status {
        if let Some(message) = gobby_core::activation::refusal("service", false) {
            return Err(output(1, "", format!("{message}\n")));
        }
    }
    Ok(())
}

#[cfg(unix)]
#[derive(Clone, Copy)]
enum Backend {
    Launchd,
    Systemd,
}

#[cfg(unix)]
impl Backend {
    fn host() -> Option<Self> {
        match std::env::consts::OS {
            "macos" => Some(Self::Launchd),
            "linux" => Some(Self::Systemd),
            _ => None,
        }
    }

    fn platform(self) -> &'static str {
        match self {
            Self::Launchd => "macos",
            Self::Systemd => "linux",
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Launchd => "launchd",
            Self::Systemd => "systemd",
        }
    }

    fn file_label(self) -> &'static str {
        match self {
            Self::Launchd => "Plist",
            Self::Systemd => "Unit",
        }
    }

    fn change(self, verb: Verb, unit: &Path, manager: &mut Manager<'_>) -> io::Result<()> {
        match self {
            Self::Launchd => launchd::change(verb, unit, manager),
            Self::Systemd => systemd::change(verb, unit, manager),
        }
    }

    fn state(self, manager: &mut Manager<'_>) -> io::Result<&'static str> {
        match self {
            Self::Launchd => launchd::state(manager),
            Self::Systemd => systemd::state(manager),
        }
    }

    fn stop_settled(self, manager: &mut Manager<'_>) -> io::Result<bool> {
        match self {
            Self::Launchd => launchd::stop_settled(manager),
            Self::Systemd => systemd::stop_settled(manager),
        }
    }

    fn loaded_home(self, manager: &mut Manager<'_>) -> io::Result<Option<unit_text::UnitHome>> {
        match self {
            Self::Launchd => launchd::loaded_home(manager),
            Self::Systemd => systemd::loaded_home(manager),
        }
    }
}

#[cfg(unix)]
struct ServicePaths {
    home: PathBuf,
    config_home: Option<PathBuf>,
    gobby_home: PathBuf,
    config_path: Option<PathBuf>,
}

#[cfg(unix)]
impl ServicePaths {
    fn host(context: &OperatorContext) -> Option<Self> {
        #[cfg(test)]
        tests::refuse_installed_service();
        let home = std::env::home_dir().filter(|path| path.is_absolute())?;
        let config_home = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute());
        Some(Self {
            home,
            config_home,
            gobby_home: context.gobby_home.clone(),
            config_path: context.config_path.clone(),
        })
    }

    fn unit(&self, backend: Backend) -> PathBuf {
        match backend {
            Backend::Launchd => self
                .home
                .join("Library/LaunchAgents/com.gobby.daemon.plist"),
            Backend::Systemd => self
                .config_home
                .clone()
                .unwrap_or_else(|| self.home.join(".config"))
                .join("systemd/user/gobby-daemon.service"),
        }
    }

    fn pid_file(&self) -> PathBuf {
        self.gobby_home.join("gobby.pid")
    }
}

#[cfg(unix)]
type Manager<'a> = dyn FnMut(&Path, &[&OsStr]) -> io::Result<Output> + 'a;

#[cfg(unix)]
#[derive(Clone, Copy)]
enum StopDispatch<'a> {
    Gated(&'a tokio::runtime::Handle, &'a ManagerRoute),
    #[cfg(test)]
    Fake,
}

#[cfg(unix)]
const STOP_FIRST: &str = "Could not establish that the daemon is stopped. Run `gobby stop` first.";

#[cfg(unix)]
const UNIT_HOME: &str = "Could not verify that the service unit uses this Gobby home.";

#[cfg(unix)]
struct UnitSnapshot {
    text: String,
    pid_file: PathBuf,
}

#[cfg(unix)]
fn check_unit(
    backend: Backend,
    unit: &Path,
    paths: &ServicePaths,
) -> io::Result<Option<UnitSnapshot>> {
    let Some(text) = unit_text::read_unit(unit)? else {
        return Ok(None);
    };
    let pid_file = unit_text::configured_home(backend, &text)?.pid_file(paths)?;
    Ok(Some(UnitSnapshot { text, pid_file }))
}

#[cfg(unix)]
fn check_loaded(
    backend: Backend,
    unit: &Path,
    paths: &ServicePaths,
    initial: Option<&str>,
    manager: &mut Manager<'_>,
) -> io::Result<Option<PathBuf>> {
    let unchanged = || {
        let current = check_unit(backend, unit, paths)?;
        if current.as_ref().map(|unit| unit.text.as_str()) == initial {
            Ok(())
        } else {
            Err(io::Error::other(UNIT_HOME))
        }
    };
    unchanged()?;
    let loaded = backend
        .loaded_home(manager)?
        .map(|home| home.pid_file(paths))
        .transpose()?;
    unchanged()?;
    Ok(loaded)
}

#[cfg(unix)]
fn match_start_path(loaded: Option<&Path>, installed: &Path) -> Result<(), &'static str> {
    if loaded.is_some_and(|path| path != installed) {
        return Err(UNIT_HOME);
    }
    Ok(())
}

#[cfg(unix)]
fn claim_stopped(pid: &Path) -> Result<PidFileClaim, &'static str> {
    claim_checked_stop(pid, None)
}

#[cfg(unix)]
fn claim_checked_stop(
    pid: &Path,
    stopped: Option<&CheckedDaemonIdentity>,
) -> Result<PidFileClaim, &'static str> {
    require_service_stop_claim(pid, stopped).map_err(|_| match probe_daemon_lock(pid) {
        Ok(ProbeState::Transitioning) => UNSETTLED_SERVICE_STOP,
        _ => STOP_FIRST,
    })
}

#[cfg(unix)]
fn stop_with_hold(
    claim: &mut PidFileClaim,
    backend: Backend,
    stopped: Option<&CheckedDaemonIdentity>,
    manager: &mut Manager<'_>,
    dispatch: StopDispatch<'_>,
    stop: impl FnOnce(&mut Manager<'_>) -> io::Result<()>,
) -> Result<(), &'static str> {
    match dispatch {
        StopDispatch::Gated(_, route) => route.verify().map_err(|_| UNSETTLED_SERVICE_STOP)?,
        #[cfg(test)]
        StopDispatch::Fake => (),
    }
    let mut hold = claim
        .begin_service_stop(backend.name(), stopped)
        .map_err(|_| UNSETTLED_SERVICE_STOP)?;
    match dispatch {
        StopDispatch::Gated(runtime, route) => stop(&mut |program, args| {
            runtime.block_on(stop_client::gated_stop_output(
                route,
                program,
                args,
                |pid, birth| claim.publish_service_stop_client(&mut hold, pid, birth),
            ))
        }),
        #[cfg(test)]
        StopDispatch::Fake => stop(manager),
    }
    .map_err(|_| UNSETTLED_SERVICE_STOP)?;
    if !backend.stop_settled(manager).unwrap_or(false) {
        return Err(UNSETTLED_SERVICE_STOP);
    }
    claim
        .finish_service_stop(hold)
        .map_err(|_| UNSETTLED_SERVICE_STOP)
}

#[cfg(all(test, unix))]
fn run_with(
    arguments: &[String],
    context: &OperatorContext,
    paths: &ServicePaths,
    backend: Backend,
    manager: impl FnMut(&Path, &[&OsStr]) -> io::Result<Output>,
) -> OperatorOutput {
    match parse(arguments) {
        Ok((verb, yes, verbose)) => {
            let mut response = execute(
                (verb, yes),
                context,
                paths,
                (backend, StopDispatch::Fake),
                manager,
                || false,
                |_| true,
            );
            if response.stderr == "Aborted!\n" {
                response.stdout = "Remove OS service configuration? [y/N]: ".to_owned();
            }
            report_verbose(response, verbose)
        }
        Err(response) => response,
    }
}

#[cfg(unix)]
fn execute(
    (verb, yes): (Verb, bool),
    context: &OperatorContext,
    paths: &ServicePaths,
    (backend, stop_dispatch): (Backend, StopDispatch<'_>),
    mut manager: impl FnMut(&Path, &[&OsStr]) -> io::Result<Output>,
    confirm: impl FnOnce() -> bool,
    successor: impl FnOnce(&Path) -> bool,
) -> OperatorOutput {
    let unit = paths.unit(backend);
    let platform = backend.platform();
    let installed = || {
        unit.try_exists()
            .map_err(|_| "Could not inspect the service file.")
    };
    let result = (|| -> Result<String, &'static str> {
        if verb == Verb::Status {
            if !installed()? {
                return Ok(format!("Service: not installed ({platform})\nRun `gobby service install` to set up auto-start on boot.\n"));
            }
            let state = backend
                .state(&mut manager)
                .map_err(|_| "Could not query the service manager.")?;
            return Ok(format!(
                "Service: installed ({state}, {platform}, {} mode)\n  {}: {}\n",
                distribution().0,
                backend.file_label(),
                unit.display()
            ));
        }

        let pid = paths.pid_file();
        let existing = check_unit(backend, &unit, paths).map_err(|_| UNIT_HOME)?;
        if verb == Verb::Enable {
            let Some(existing) = existing else {
                return Err("Service is not installed. Run `gobby service install`.");
            };
            let state = probe_daemon_lock(&pid);
            if matches!(state, Ok(ProbeState::Daemon)) {
                return Ok(format!("Service enabled ({platform})\n"));
            }
            let pid = existing.pid_file;
            let mut claim = claim_stopped(&pid)?;
            let loaded = check_loaded(backend, &unit, paths, Some(&existing.text), &mut manager)
                .map_err(|_| UNIT_HOME)?;
            match_start_path(loaded.as_deref(), &pid)?;
            if matches!(backend, Backend::Launchd) {
                stop_with_hold(
                    &mut claim,
                    backend,
                    None,
                    &mut manager,
                    stop_dispatch,
                    launchd::unload,
                )?;
            }
            let reservation = claim
                .into_service_reservation(backend.name())
                .map_err(|_| "Could not reserve the daemon start.")?;
            launch(
                &pid,
                &reservation,
                || backend.change(verb, &unit, &mut manager),
                successor,
            )?;
            return Ok(format!("Service enabled ({platform})\n"));
        }

        if verb == Verb::Uninstall && !yes && !confirm() {
            return Err("Aborted!");
        }
        let mut claim = claim_stopped(&pid)?;
        let loaded = check_loaded(
            backend,
            &unit,
            paths,
            existing.as_ref().map(|unit| unit.text.as_str()),
            &mut manager,
        )
        .map_err(|_| UNIT_HOME)?;
        match verb {
            Verb::Install => {
                let installed_pid = existing
                    .as_ref()
                    .map_or(pid.as_path(), |unit| unit.pid_file.as_path());
                match_start_path(loaded.as_deref(), installed_pid)?;
                let daemon = Gdaemon::find(&context.bin_dir, context.search_path.as_deref())
                    .map_err(|_| "gdaemon is missing. Run `gobby install`.")?;
                let rendered = unit_text::render(
                    backend,
                    paths,
                    daemon.path(),
                    context
                        .search_path
                        .as_deref()
                        .unwrap_or_else(|| OsStr::new("")),
                )
                .map_err(|_| "Could not represent the service paths in the unit.")?;
                if matches!(backend, Backend::Launchd) {
                    stop_with_hold(
                        &mut claim,
                        backend,
                        None,
                        &mut manager,
                        stop_dispatch,
                        launchd::unload,
                    )?;
                }
                publish_unit(&unit, &paths.gobby_home.join("logs"), &rendered)
                    .map_err(|_| "Could not publish the service file.")?;
                if matches!(backend, Backend::Systemd) {
                    systemd::reload(&mut manager)
                        .map_err(|_| "Could not prepare the service manager.")?;
                    let loaded = check_loaded(backend, &unit, paths, Some(&rendered), &mut manager)
                        .map_err(|_| UNIT_HOME)?;
                    match_start_path(loaded.as_deref(), &pid)?;
                }
                let reservation = claim
                    .into_service_reservation(backend.name())
                    .map_err(|_| "Could not reserve the daemon start.")?;
                launch(
                    &pid,
                    &reservation,
                    || backend.change(verb, &unit, &mut manager),
                    successor,
                )?;
                Ok(install_message(backend, &unit, paths))
            }
            Verb::Disable | Verb::Uninstall => {
                if existing.is_none() {
                    return Err("Service is not installed. Run `gobby service install`.");
                }
                match_start_path(loaded.as_deref(), &pid)?;
                remove_or_disable(
                    backend,
                    verb,
                    &unit,
                    &mut manager,
                    &mut claim,
                    stop_dispatch,
                )
            }
            Verb::Status | Verb::Enable => unreachable!(),
        }
    })();
    match result {
        Ok(message) => output(0, message, ""),
        Err(UNSETTLED_SERVICE_STOP) => {
            let message = service_stop_hold_refusal(&paths.pid_file());
            output(1, "", format!("{message}\n"))
        }
        Err(message) => output(1, "", format!("{message}\n")),
    }
}

#[cfg(unix)]
fn confirm_uninstall() -> bool {
    let prompt = || {
        let mut stdout = io::stdout().lock();
        stdout.write_all(b"Remove OS service configuration? [y/N]: ")?;
        stdout.flush()
    };
    if prompt().is_err() {
        return false;
    }
    let mut line = String::new();
    io::stdin().read_line(&mut line).is_ok()
        && matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

#[cfg(unix)]
fn remove_or_disable(
    backend: Backend,
    verb: Verb,
    unit: &Path,
    manager: &mut Manager<'_>,
    claim: &mut PidFileClaim,
    dispatch: StopDispatch<'_>,
) -> Result<String, &'static str> {
    stop_with_hold(claim, backend, None, manager, dispatch, |manager| {
        backend.change(verb, unit, manager)
    })?;
    let platform = backend.platform();
    if verb == Verb::Disable {
        return Ok(format!(
            "Service disabled ({platform})\nThe daemon is stopped but the service file remains.\nUse `gobby start --verbose` for a manual debug session.\nRe-enable with `gobby service enable`.\n"
        ));
    }
    fs::remove_file(unit).map_err(|_| "Could not remove the service file.")?;
    if matches!(backend, Backend::Systemd) {
        systemd::reload(manager).map_err(|_| "Could not reload the service manager.")?;
    }
    Ok(format!(
        "Service uninstalled ({platform})\nThe daemon will no longer start on boot.\nUse `gobby start` to run it manually.\n"
    ))
}

#[cfg(unix)]
fn launch(
    pid: &Path,
    reservation: &ServiceReservation,
    start: impl FnOnce() -> io::Result<()>,
    successor: impl FnOnce(&Path) -> bool,
) -> Result<(), &'static str> {
    if start().is_ok()
        && successor(pid)
        && service_start_acknowledged(pid, reservation).unwrap_or(false)
    {
        return Ok(());
    }
    cancel_issued_service_reservation(pid, reservation)
        .map_err(|_| "Service launch failed and its reservation could not be released.")?;
    Err("The service manager did not start the daemon.")
}

#[cfg(unix)]
fn await_successor(pid: &Path) -> bool {
    let until = Instant::now() + Duration::from_secs(5);
    loop {
        match probe_daemon_lock(pid) {
            Ok(ProbeState::Daemon) => return true,
            Ok(ProbeState::LiveReservation | ProbeState::Transitioning)
                if Instant::now() < until =>
            {
                std::thread::sleep(Duration::from_millis(50));
            }
            _ => return false,
        }
    }
}

#[cfg(unix)]
fn publish_unit(unit: &Path, logs: &Path, rendered: &str) -> io::Result<()> {
    fs::create_dir_all(logs)?;
    let directory = unit
        .parent()
        .ok_or_else(|| io::Error::other("Missing unit directory"))?;
    fs::create_dir_all(directory)?;
    let temporary = directory.join(format!(".gobby-service-{}.tmp", uuid::Uuid::new_v4()));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)?;
    let result = (|| {
        file.write_all(rendered.as_bytes())?;
        file.sync_all()?;
        fs::rename(&temporary, unit)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result
}

#[cfg(unix)]
fn distribution() -> (&'static str, &'static str) {
    if gobby_core::distribution::is_homebrew_distribution() {
        ("homebrew", "brew upgrade gobby && gobby service install")
    } else {
        ("standalone", "gobby install && gobby service install")
    }
}

#[cfg(unix)]
fn install_message(backend: Backend, unit: &Path, paths: &ServicePaths) -> String {
    let (mode, upgrade) = distribution();
    format!(
        "Service installed ({})\n  Mode: {mode}\n  Logs: {}\n  {}: {}\n\nThe daemon will now start automatically on boot.\n\nTo upgrade: {upgrade}\n\nNote: API keys from your shell profile are NOT available to the service.\nSet them in ~/.gobby/bootstrap.yaml or use `gobby secrets set` instead.\n",
        backend.platform(), paths.gobby_home.join("logs").display(), backend.file_label(), unit.display(),
    )
}

/// Check for the installed unit without contacting the service manager.
#[cfg(unix)]
pub(super) fn installed_for_start(context: &OperatorContext) -> io::Result<bool> {
    let Some(backend) = Backend::host() else {
        return Ok(false);
    };
    let paths = ServicePaths::host(context).ok_or_else(|| io::Error::other("Missing home"))?;
    paths.unit(backend).try_exists()
}

/// Start an installed unit after the caller's lifecycle admission.
pub async fn service_start(context: &OperatorContext) -> std::io::Result<()> {
    service_control(context, Control::Start, None).await
}

/// Stop an installed unit after the caller's identity-bound shutdown.
///
/// The manager stops the unit by name. The maintenance claim excludes a replacement daemon
/// across the manager call. A replacement that already holds the singleton causes refusal.
pub async fn service_stop(
    context: &OperatorContext,
    stopped: &CheckedDaemonIdentity,
) -> std::io::Result<()> {
    service_control(context, Control::Stop, Some(stopped)).await
}

/// Recycle an installed unit after the caller's identity-bound shutdown.
///
/// The maintenance claim held through the manager stop becomes the successor reservation.
pub async fn service_restart(
    context: &OperatorContext,
    stopped: &CheckedDaemonIdentity,
) -> std::io::Result<()> {
    service_control(context, Control::Restart, Some(stopped)).await
}

/// Explain a stop hold without exposing any contents of the singleton record.
pub fn service_stop_hold_refusal(pid_file: &std::path::Path) -> String {
    let mut lock = pid_file.as_os_str().to_os_string();
    lock.push(".lock");
    let lock = std::path::PathBuf::from(lock);
    format!(
        "{UNSETTLED_SERVICE_STOP} Singleton lock: {}. If the hold cannot be cleared, manual operator recovery requires confirming the manager has no pending stop and the recorded processes have exited before repairing the lock.",
        lock.display()
    )
}

/// Recover a prior manager stop before generic singleton refusal in `gobby stop`.
pub async fn recover_service_stop(
    context: &OperatorContext,
) -> std::io::Result<ServiceStopRecovery> {
    #[cfg(unix)]
    {
        let backend =
            Backend::host().ok_or_else(|| io::Error::other("Unsupported service manager"))?;
        let paths = ServicePaths::host(context).ok_or_else(|| io::Error::other("Missing home"))?;
        let runtime = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || {
            let pid = check_unit(backend, &paths.unit(backend), &paths)
                .map_err(|_| io::Error::other(UNIT_HOME))?
                .map_or_else(|| paths.pid_file(), |unit| unit.pid_file);
            recover_stop_with(&pid, backend, || {
                let route = ManagerRoute::admit(backend)?;
                backend.stop_settled(&mut |program, args| {
                    runtime.block_on(route.output(program, args))
                })
            })
        })
        .await
        .map_err(io::Error::other)?
    }
    #[cfg(not(unix))]
    {
        let _ = context;
        Ok(ServiceStopRecovery::NoHold)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Control {
    Start,
    Stop,
    Restart,
}

async fn service_control(
    context: &OperatorContext,
    operation: Control,
    stopped: Option<&CheckedDaemonIdentity>,
) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        let backend =
            Backend::host().ok_or_else(|| io::Error::other("Unsupported service manager"))?;
        let paths = ServicePaths::host(context).ok_or_else(|| io::Error::other("Missing home"))?;
        let runtime = tokio::runtime::Handle::current();
        let stopped = stopped.cloned();
        tokio::task::spawn_blocking(move || {
            let route = ManagerRoute::admit(backend)?;
            let manager =
                |program: &Path, args: &[&OsStr]| runtime.block_on(route.output(program, args));
            control_with_identity(
                operation,
                &paths,
                backend,
                stopped.as_ref(),
                manager,
                await_successor,
                StopDispatch::Gated(&runtime, &route),
            )
        })
        .await
        .map_err(io::Error::other)?
    }
    #[cfg(not(unix))]
    {
        let _ = (context, operation, stopped);
        Err(std::io::Error::other(
            gobby_core::dependencies::unsupported_platform_error()
                .unwrap_or("Unsupported service manager"),
        ))
    }
}

#[cfg(all(test, unix))]
fn control_with(
    operation: Control,
    paths: &ServicePaths,
    backend: Backend,
    manager: impl FnMut(&Path, &[&OsStr]) -> io::Result<Output>,
    successor: impl FnOnce(&Path) -> bool,
) -> io::Result<()> {
    control_with_identity(
        operation,
        paths,
        backend,
        None,
        manager,
        successor,
        StopDispatch::Fake,
    )
}

#[cfg(unix)]
fn recover_stop_with(
    pid: &Path,
    backend: Backend,
    settled: impl FnOnce() -> io::Result<bool>,
) -> io::Result<ServiceStopRecovery> {
    recover_service_stop_hold(pid, |saved_backend| {
        if saved_backend != backend.name() {
            return Ok(false);
        }
        settled()
    })
    .map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("{} {error}", service_stop_hold_refusal(pid)),
        )
    })
}

#[cfg(unix)]
fn control_with_identity(
    operation: Control,
    paths: &ServicePaths,
    backend: Backend,
    stopped: Option<&CheckedDaemonIdentity>,
    mut manager: impl FnMut(&Path, &[&OsStr]) -> io::Result<Output>,
    successor: impl FnOnce(&Path) -> bool,
    stop_dispatch: StopDispatch<'_>,
) -> io::Result<()> {
    let unit = paths.unit(backend);
    let existing = check_unit(backend, &unit, paths)
        .map_err(|_| io::Error::other(UNIT_HOME))?
        .ok_or(io::ErrorKind::NotFound)?;
    let pid = existing.pid_file;
    if operation == Control::Stop {
        match recover_stop_with(&pid, backend, || backend.stop_settled(&mut manager))? {
            ServiceStopRecovery::NoHold => {}
            ServiceStopRecovery::Cleared => return Ok(()),
            ServiceStopRecovery::Unsettled => {
                return Err(io::Error::other(service_stop_hold_refusal(&pid)));
            }
        }
    }
    let mut claim = claim_checked_stop(&pid, stopped).map_err(|message| {
        let reason = if message == UNSETTLED_SERVICE_STOP {
            service_stop_hold_refusal(&pid)
        } else {
            message.to_owned()
        };
        io::Error::new(io::ErrorKind::WouldBlock, reason)
    })?;
    let loaded = check_loaded(backend, &unit, paths, Some(&existing.text), &mut manager)
        .map_err(|_| io::Error::other(UNIT_HOME))?;
    if operation != Control::Stop {
        match_start_path(loaded.as_deref(), &pid).map_err(io::Error::other)?;
    }
    if operation != Control::Start {
        stop_with_hold(
            &mut claim,
            backend,
            stopped,
            &mut manager,
            stop_dispatch,
            |manager| match backend {
                Backend::Launchd => launchd::unload(manager),
                Backend::Systemd => systemd::control("stop", manager),
            },
        )
        .map_err(|_| io::Error::other(service_stop_hold_refusal(&pid)))?;
    }
    if operation != Control::Stop {
        let reservation = claim.into_service_reservation(backend.name())?;
        launch(
            &pid,
            &reservation,
            || match backend {
                Backend::Launchd => launchd::start(
                    &unit,
                    loaded.is_some() && operation == Control::Start,
                    &mut manager,
                ),
                Backend::Systemd => systemd::control("start", &mut manager),
            },
            successor,
        )
        .map_err(io::Error::other)?;
    }
    Ok(())
}
