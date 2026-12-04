//! Starting the server: `spawn_ui_server` (`src/gobby/cli/utils_ui.py:256-345`).

use std::io;
use std::path::Path;
use std::sync::Arc;

use super::{Environment, Processes, SystemProcesses};

/// What to start, and where its files go.
#[derive(Clone, Copy, Debug)]
pub struct SpawnRequest<'a> {
    /// The address Vite listens on.
    pub host: &'a str,
    pub port: u16,
    /// The web source folder, which holds `package.json`.
    pub web_dir: &'a Path,
    /// The Gobby home, which holds `ui.pid`.
    pub home: &'a Path,
    pub log_file: &'a Path,
    pub daemon_port: u16,
    pub ws_port: u16,
    pub environment: &'a Environment,
}

/// Lets the owner of a start end it.
pub trait StartGate: Send + Sync {
    /// Run `step` and return true, or return false without running it once the start is
    /// to end.
    ///
    /// There are up to three steps: start the install, open the log and start Vite, and
    /// write `ui.pid`. An owner that runs steps under the lock it sets its stop flag under
    /// knows every child. A step that starts a child returns its tree, which the owner may
    /// kill at any time. When `ui.pid` is refused, the start ends and reaps Vite itself.
    fn admit(&self, step: &mut dyn FnMut() -> Option<ProcessTree>) -> bool;
}

/// A start that nothing ends.
impl StartGate for () {
    fn admit(&self, step: &mut dyn FnMut() -> Option<ProcessTree>) -> bool {
        step();
        true
    }
}

/// A started child with everything below it: a process group on Unix, a job object on
/// Windows.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct ProcessTree {}

impl ProcessTree {
    /// End every process of the tree at once.
    pub fn kill(&self) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

/// A running Vite server. Dropping it leaves the server running.
#[derive(Debug)]
pub struct UiServer {
    pub child: tokio::process::Child,
    pub tree: ProcessTree,
}

/// Stop any previous server, free the port, install the dependencies that are missing and
/// start Vite. `None` when no server was left running. The log says why, unless `gate`
/// ended the start.
pub async fn spawn(request: SpawnRequest<'_>, gate: &dyn StartGate) -> Option<UiServer> {
    spawn_with(request, gate, Arc::new(SystemProcesses)).await
}

/// [`spawn`], which reaches the processes it did not start through `processes`.
pub async fn spawn_with(
    _request: SpawnRequest<'_>,
    _gate: &dyn StartGate,
    _processes: Arc<dyn Processes>,
) -> Option<UiServer> {
    None
}
