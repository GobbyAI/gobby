//! Starting the server: `spawn_ui_server` (`src/gobby/cli/utils_ui.py:256-345`).

use std::future::poll_fn;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::{ExitStatus, Stdio};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncRead, ReadBuf};
use tokio::process::{Child, ChildStderr, Command};

use super::processes::{Found, GuardedProcesses};
use super::tree::{ProcessTree, end};
use super::{CleanupGate, Environment, Processes, StopRequest, SystemProcesses};
use super::{install, pid_file, port, stop_with, ui_log};

/// `src/gobby/cli/utils_ui.py:292`.
const INSTALL_LIMIT: Duration = Duration::from_secs(120);
/// When a started Vite is looked at, once (`src/gobby/cli/utils_ui.py:328`).
const ALIVE_CHECK: Duration = Duration::from_secs(1);

/// What to start, and where its files go.
#[derive(Clone, Copy, Debug)]
pub struct SpawnRequest<'a> {
    /// The address Vite listens on.
    pub host: &'a str,
    pub port: u16,
    /// The web source folder, which holds `package.json`.
    pub web_dir: &'a Path,
    /// The web source folder a previous server must run in to be stopped, or `None` when
    /// there is none to compare with.
    ///
    /// Python looks for this one without the configured `ui.web_dir`
    /// (`src/gobby/cli/utils_ui.py:378`), so it can differ from `web_dir`.
    pub previous_web_dir: Option<&'a Path>,
    /// The Gobby home, which holds `ui.pid`.
    pub home: &'a Path,
    pub log_file: &'a Path,
    pub daemon_port: u16,
    pub ws_port: u16,
    pub environment: &'a Environment,
}

/// Lets the owner of a start end it.
pub trait StartGate: Send + Sync {
    /// Share the owner's stop gate with blocking startup cleanup when needed.
    fn cleanup_gate(&self) -> Option<Arc<dyn CleanupGate>> {
        None
    }

    /// Choose how to open Vite's log. An owner that reserves the open separately can
    /// track preparation that is still in flight at shutdown.
    fn prepare_vite(&self) -> ViteLogOpen {
        ViteLogOpen::DuringAdmit
    }

    /// Run `step` and return true, or return false without running it once the start is
    /// to end.
    ///
    /// There are up to three steps: start the install, start Vite, and
    /// write `ui.pid`. Starting Vite also opens the log when using [`ViteLogOpen::DuringAdmit`].
    /// An owner that runs steps under the lock it sets its stop flag under knows every
    /// child. A step that starts a child returns its tree, which the owner may
    /// kill until the next such step or the end of the start. When `ui.pid` is refused, the
    /// start ends and reaps Vite itself.
    fn admit(&self, step: &mut dyn FnMut() -> Option<ProcessTree>) -> bool;
}

/// The gate's decision about opening Vite's log.
pub enum ViteLogOpen {
    /// Open the log only if the gate admits the Vite spawn.
    DuringAdmit,
    /// Open the log on the blocking pool before asking the gate to admit the spawn.
    Reserved,
    /// End startup without opening the log.
    Stopped,
}

/// A start that nothing ends.
impl StartGate for () {
    fn admit(&self, step: &mut dyn FnMut() -> Option<ProcessTree>) -> bool {
        step();
        true
    }
}

/// A running Vite server. On Unix, dropping it leaves the server running. On Windows the
/// server ends with the last clone of `tree`, and so with this process.
#[derive(Debug)]
pub struct UiServer {
    pub child: Child,
    pub tree: ProcessTree,
}

/// Stop any previous server, free the port, install the dependencies that are missing and
/// start Vite. `None` when no server was left running. The log says why, unless `gate`
/// ended the start.
///
/// Run this to its end. Dropping it leaves a child that it started running.
pub async fn spawn(request: SpawnRequest<'_>, gate: &dyn StartGate) -> Option<UiServer> {
    spawn_with(request, gate, Arc::new(SystemProcesses)).await
}

/// [`spawn`], which reaches the processes it did not start through `processes`.
pub async fn spawn_with(
    request: SpawnRequest<'_>,
    gate: &dyn StartGate,
    processes: Arc<dyn Processes>,
) -> Option<UiServer> {
    let processes: Arc<dyn Processes> = match gate.cleanup_gate() {
        Some(gate) => Arc::new(GuardedProcesses {
            inner: processes,
            gate,
        }),
        None => processes,
    };
    stop_previous(&request, &processes).await;
    if !free_port(&request, &processes).await {
        return None;
    }
    if let Some((reason, verb)) = install::plan(request.web_dir) {
        tracing::debug!(target: "gobby.lifecycle.vite_process", "Installing web UI dependencies: {reason}");
        if !run_install(&request, gate, verb).await {
            return None;
        }
    }
    start_vite(&request, gate, &*processes).await
}

/// `src/gobby/cli/utils_ui.py:267`. What it returns decides nothing there either.
async fn stop_previous(request: &SpawnRequest<'_>, processes: &Arc<dyn Processes>) {
    let home = request.home.to_owned();
    let web_dir = request.previous_web_dir.map(Path::to_owned);
    let environment = request.environment.clone();
    let processes = Arc::clone(processes);
    blocking(move || {
        stop_with(
            &StopRequest {
                home: &home,
                web_dir: web_dir.as_deref(),
                environment: &environment,
                quiet: true,
            },
            &*processes,
        )
    })
    .await;
}

/// `src/gobby/cli/utils_ui.py:269-285`: whether Vite can have its port. A web UI server in
/// the folder Vite starts in is ended for it, and nothing else is.
async fn free_port(request: &SpawnRequest<'_>, processes: &Arc<dyn Processes>) -> bool {
    let port = request.port;
    if port::is_available(port) {
        return true;
    }
    let web_dir = request.web_dir.to_owned();
    let found_by = Arc::clone(processes);
    let holder = blocking(move || port::find_holder(&*found_by, port, &web_dir)).await;
    let Some(holder) = holder.flatten() else {
        tracing::error!(
            "Port {port} is in use by a non-Gobby UI process; aborting UI server spawn"
        );
        return false;
    };
    tracing::info!(
        target: "gobby.lifecycle.vite_process",
        "Stopping existing Gobby UI process on port {port}: PID {}",
        holder.pid
    );
    let ended_by = Arc::clone(processes);
    let freed = blocking(move || port::free(&*ended_by, port, holder)).await;
    if freed != Some(true) {
        tracing::error!("Port {port} still in use after cleanup - aborting UI server spawn");
        return false;
    }
    true
}

/// `work` on a thread that may block, or `None` when the runtime shuts down first.
async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    match tokio::task::spawn_blocking(work).await {
        Ok(value) => Some(value),
        Err(error) => match error.try_into_panic() {
            Ok(panic) => std::panic::resume_unwind(panic),
            Err(_) => None,
        },
    }
}

/// Run `npm ci` or `npm install`, and return whether it succeeded
/// (`src/gobby/cli/utils_ui.py:291-302`).
async fn run_install(request: &SpawnRequest<'_>, gate: &dyn StartGate, verb: &str) -> bool {
    let command = || {
        let mut command = npm(request)?;
        command
            .arg(verb)
            .stdin(Stdio::null())
            // Python reads this and never shows it.
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        Ok(command)
    };
    let Some(started) = start_through(gate, command) else {
        return false;
    };
    let (mut child, tree) = match started {
        Ok(started) => started,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            tracing::error!("npm not found - install Node.js/npm and ensure it is on PATH");
            return false;
        }
        Err(error) => {
            tracing::error!(error_kind = ?error.kind(), "Failed to start UI dependency installation");
            return false;
        }
    };
    match tokio::time::timeout(INSTALL_LIMIT, finish(&mut child)).await {
        Err(_) => {
            end(child, &tree).await;
            tracing::error!("UI dependency installation timed out after 120s");
            false
        }
        Ok(Err(error)) => {
            end(child, &tree).await;
            tracing::error!(error_kind = ?error.kind(), "Could not collect UI dependency installation status");
            false
        }
        Ok(Ok((status, _))) if status.success() => true,
        Ok(Ok((status, _))) => {
            tracing::error!(
                exit_code = return_code(status),
                "Failed to install UI dependencies"
            );
            false
        }
    }
}

/// What `child` writes to its error pipe until it is closed, and then how `child` ended.
async fn finish(child: &mut Child) -> io::Result<(ExitStatus, Vec<u8>)> {
    let mut errors = Vec::new();
    if let Some(mut pipe) = child.stderr.take() {
        read_to_end(&mut pipe, &mut errors).await?;
    }
    Ok((child.wait().await?, errors))
}

async fn read_to_end(pipe: &mut ChildStderr, into: &mut Vec<u8>) -> io::Result<()> {
    let mut chunk = [0; 4096];
    loop {
        let mut read = ReadBuf::new(&mut chunk);
        poll_fn(|context| Pin::new(&mut *pipe).poll_read(context, &mut read)).await?;
        if read.filled().is_empty() {
            return Ok(());
        }
        into.extend_from_slice(read.filled());
    }
}

/// `src/gobby/cli/utils_ui.py:304-345`.
async fn start_vite(
    request: &SpawnRequest<'_>,
    gate: &dyn StartGate,
    processes: &dyn Processes,
) -> Option<UiServer> {
    let prepared_log = match gate.prepare_vite() {
        ViteLogOpen::DuringAdmit => None,
        ViteLogOpen::Reserved => {
            let log_file = request.log_file.to_owned();
            match blocking(move || ui_log::open(&log_file)).await? {
                Ok(log) => Some(log),
                Err(error) => {
                    tracing::error!(error_kind = ?error.kind(), "Could not open the UI server log");
                    return None;
                }
            }
        }
        ViteLogOpen::Stopped => return None,
    };
    let port = request.port.to_string();
    let command = move || {
        let log = match &prepared_log {
            Some(log) => log.try_clone()?,
            None => ui_log::open(request.log_file)?,
        };
        let mut command = npm(request)?;
        command
            .args(["run", "dev", "--", "--host", request.host, "--port", &port])
            .env("GOBBY_DAEMON_PORT", request.daemon_port.to_string())
            .env("GOBBY_WS_PORT", request.ws_port.to_string())
            .env("GOBBY_UI_HOST", request.host)
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log);
        Ok(command)
    };
    let (mut child, tree) = match start_through(gate, command)? {
        Ok(started) => started,
        Err(error) => {
            tracing::error!(error_kind = ?error.kind(), "Failed to spawn UI server");
            return None;
        }
    };

    tokio::time::sleep(ALIVE_CHECK).await;
    let checked = match child.try_wait() {
        // The process table drops a pid that is still in its exit path, before a wait can
        // reap it, but a failed lookup reads the same, so the wait is bounded: an exit within
        // it is an early exit, and a child still running after it is kept. The bound is
        // wall-clock time on a blocking thread, which a paused clock cannot skip past. When
        // the bound wins, one more look keeps an exit that raced it from being kept.
        Ok(None) if child.id().is_some_and(|pid| !processes.is_alive(pid)) => {
            tokio::select! {
                exited = child.wait() => exited.map(Some),
                _ = blocking(|| std::thread::sleep(ALIVE_CHECK)) => child.try_wait(),
            }
        }
        checked => checked,
    };
    let running = match checked {
        Ok(None) => child.id(),
        Ok(Some(status)) => {
            // It may have left a child of its own. This comes first because its pid, which
            // is the group's id, is free from here on.
            let _ = tree.kill();
            tracing::error!(
                exit_code = return_code(status),
                "UI server process exited immediately. Check the UI server log"
            );
            return None;
        }
        Err(error) => {
            tracing::error!(error_kind = ?error.kind(), "Could not check UI server process status");
            None
        }
    };
    if let Some(pid) = running {
        let mut written = Ok(());
        let admitted = gate.admit(&mut || {
            written = pid_file::write(request.home, Found::new(processes, pid));
            None
        });
        match written {
            Ok(()) if admitted => return Some(UiServer { child, tree }),
            Ok(()) => {}
            Err(error) => {
                tracing::error!(error_kind = ?error.kind(), "Could not record UI server PID")
            }
        }
    }
    end(child, &tree).await;
    None
}

/// Start the command that `command` makes, in one step of `gate`. `None` when the start is
/// to end.
fn start_through(
    gate: &dyn StartGate,
    command: impl Fn() -> io::Result<Command>,
) -> Option<io::Result<(Child, ProcessTree)>> {
    let mut started = None;
    let admitted = gate.admit(&mut || {
        let result = command().and_then(|mut command| ProcessTree::start(&mut command));
        let tree = result.as_ref().ok().map(|(_, tree)| tree.clone());
        started = Some(result);
        tree
    });
    started.filter(|_| admitted)
}

/// `npm` in the web source folder, with the request's environment and nothing else.
fn npm(request: &SpawnRequest<'_>) -> io::Result<Command> {
    let mut command = Command::new(npm_program(request.environment)?);
    command
        .current_dir(request.web_dir)
        .env_clear()
        .envs(request.environment);
    Ok(command)
}

/// The program to start for `npm`. Unix looks the name up when it starts; Windows cannot run
/// the bare name, so it is looked up here in `environment`.
pub fn npm_program(environment: &Environment) -> io::Result<PathBuf> {
    #[cfg(not(windows))]
    {
        let _ = environment;
        Ok(PathBuf::from("npm"))
    }
    #[cfg(windows)]
    super::windows::resolve_program("npm", environment, Path::is_file)
        .ok_or_else(|| io::ErrorKind::NotFound.into())
}

/// `Popen.returncode`: on Unix the negative of the signal that ended it.
fn return_code(status: ExitStatus) -> i32 {
    #[cfg(unix)]
    if let Some(signal) = std::os::unix::process::ExitStatusExt::signal(&status) {
        return -signal;
    }
    status.code().unwrap_or_default()
}
