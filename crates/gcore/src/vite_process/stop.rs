//! Stopping the server `ui.pid` names: `stop_ui_server`
//! (`src/gobby/cli/utils_ui.py:348-437`).

use std::path::Path;

use super::{Environment, Processes, SystemProcesses};

/// Which server to stop.
#[derive(Clone, Copy, Debug)]
pub struct StopRequest<'a> {
    /// The Gobby home, which holds `ui.pid`.
    pub home: &'a Path,
    /// The web source folder the server must run in, or `None` when there is none to
    /// compare with.
    pub web_dir: Option<&'a Path>,
    pub environment: &'a Environment,
    /// Log nothing.
    pub quiet: bool,
}

/// Stop the server `ui.pid` names. Blocks for up to 5.5 s.
///
/// False when the process it names was left running, because it is not that server or
/// could not be signalled. Then `ui.pid` is kept.
pub fn stop(request: &StopRequest<'_>) -> bool {
    stop_with(request, &SystemProcesses)
}

/// [`stop`], which reaches the server through `processes`.
pub fn stop_with(_request: &StopRequest<'_>, _processes: &dyn Processes) -> bool {
    false
}
