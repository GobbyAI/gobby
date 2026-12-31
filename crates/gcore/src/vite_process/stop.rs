//! Stopping the server `ui.pid` names: `stop_ui_server`
//! (`src/gobby/cli/utils_ui.py:348-437`).

use std::ffi::OsStr;
use std::io;
use std::path::Path;
use std::time::Duration;

use super::pid_file::{self, Record};
use super::processes::{Fate, Found, is_ui_server};
use super::{Environment, Processes, SystemProcesses};
use crate::bootstrap::run_mode::python_strip;

/// The server has 5 s to exit, with a look every 0.1 s (`src/gobby/cli/utils_ui.py:408-412`).
const POLL: Duration = Duration::from_millis(100);
const POLLS: u32 = 50;
/// The wait after the last SIGKILL (`src/gobby/cli/utils_ui.py:424`).
const AFTER_KILL: Duration = Duration::from_millis(500);

/// Which server to stop.
#[derive(Clone, Copy, Debug)]
pub struct StopRequest<'a> {
    /// The Gobby home, which holds `ui.pid`.
    pub home: &'a Path,
    /// The web source folder the server must run in, or `None` when there is none to
    /// compare with.
    pub web_dir: Option<&'a Path>,
    pub environment: &'a Environment,
    /// Log nothing about the server.
    pub quiet: bool,
}

/// Stop the server `ui.pid` names. Blocks for up to 5.5 s.
///
/// False when the process it names was left running, because it is not that server, has no
/// start time that can be read or could not be signalled. Then `ui.pid` is kept.
pub fn stop(request: &StopRequest<'_>) -> bool {
    stop_with(request, &SystemProcesses)
}

/// [`stop`], which reaches the server through `processes`.
pub fn stop_with(request: &StopRequest<'_>, processes: &dyn Processes) -> bool {
    if is_test_protected(request.environment) {
        tracing::warn!("stop_ui_server called during test - skipping");
        return true;
    }
    stop_recorded(request, processes).unwrap_or_else(|error| {
        if !request.quiet {
            tracing::debug!(target: "gobby.lifecycle.vite_process", error_kind = ?error.kind(), "Error stopping UI server");
        }
        false
    })
}

fn stop_recorded(request: &StopRequest<'_>, processes: &dyn Processes) -> io::Result<bool> {
    let &StopRequest {
        home,
        web_dir,
        quiet,
        ..
    } = request;
    let record = match std::fs::read(pid_file::path(home)) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if !quiet {
                tracing::debug!(target: "gobby.lifecycle.vite_process", "UI server not running (no PID file)");
            }
            return Ok(true);
        }
        Err(error) => Err(error.to_string()),
        Ok(bytes) => Record::parse(&bytes),
    };
    let record = match record {
        Ok(record) => record,
        Err(_) => {
            if !quiet {
                tracing::debug!(target: "gobby.lifecycle.vite_process", "Error reading UI PID file");
            }
            return processes.remove_pid_file(home).map(|()| true);
        }
    };
    let pid = record.pid;
    // This comes before every check, so each is of this process or of one that is not
    // signalled.
    let server = Found::new(processes, pid);
    if !processes.is_alive(pid) {
        if !quiet {
            tracing::debug!(target: "gobby.lifecycle.vite_process", "UI server not running (stale PID file with PID {pid})");
        }
        return processes.remove_pid_file(home).map(|()| true);
    }

    // Python goes on without a start time when none was recorded either
    // (`src/gobby/cli/utils_ui.py:58-59`).
    if server.started.is_none() || !record.start_matches(server.started) {
        if !quiet {
            tracing::warn!(
                "Refusing to stop PID {pid} from ui.pid: process start time does not match"
            );
        }
        return Ok(false);
    }
    if !is_ui_server(processes, pid, web_dir) {
        if !quiet {
            tracing::warn!(
                "Refusing to stop PID {pid} from ui.pid: process identity does not match Gobby UI"
            );
        }
        return Ok(false);
    }
    let children = Found::descendants(processes, pid);
    match server.fate(processes) {
        Fate::Running => {}
        // The descendants may be those of the process that has its pid now.
        Fate::Exited => return processes.remove_pid_file(home).map(|()| true),
        Fate::Unknown => return Ok(false),
    }
    let Some(children) = children else {
        return processes.remove_pid_file(home).map(|()| true);
    };

    match processes.terminate(pid) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return processes.remove_pid_file(home).map(|()| true);
        }
        result => result?,
    }
    if !quiet {
        tracing::info!(target: "gobby.lifecycle.vite_process", "Stopping UI server (PID {pid})");
    }
    for _ in 0..POLLS {
        processes.sleep(POLL);
        if server.fate(processes) == Fate::Exited {
            break;
        }
    }
    for child in children {
        if child.is_running(processes) {
            // It may have exited since.
            let _ = processes.kill(child.pid);
        }
    }
    match server.fate(processes) {
        Fate::Running => {
            if processes.kill(pid).is_ok() {
                processes.sleep(AFTER_KILL);
            }
        }
        Fate::Exited => {}
        Fate::Unknown => return Ok(false),
    }
    processes.remove_pid_file(home).map(|()| true)
}

/// `is_test_protect_enabled` (`src/gobby/utils/env.py:16-28`).
fn is_test_protected(environment: &Environment) -> bool {
    environment
        .get(OsStr::new("GOBBY_TEST_PROTECT"))
        .is_some_and(|value| {
            let value = value.to_string_lossy().to_lowercase();
            !["", "0", "false", "no", "off"].contains(&python_strip(&value))
        })
}
