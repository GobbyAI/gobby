//! `ui.pid`, which names the running server.

use std::io;
use std::path::{Path, PathBuf};

use super::processes::{Found, Processes};
use crate::bootstrap::run_mode::python_strip;
use crate::json::{Json, python_float_repr};

pub(super) fn path(home: &Path) -> PathBuf {
    home.join("ui.pid")
}

/// What `ui.pid` says.
#[derive(Clone, Copy, Debug)]
pub(super) struct Record {
    pub(super) pid: u32,
    started_at: Option<f64>,
}

impl Record {
    /// `_read_ui_pid_record` (`src/gobby/cli/utils_ui.py:28-42`), or why the file is
    /// malformed. Unlike there, text that is an integer but not JSON is malformed, and so is
    /// a pid that no process can have: `kill` reads 0 and below as groups of processes.
    pub(super) fn parse(bytes: &[u8]) -> Result<Self, String> {
        let text = std::str::from_utf8(bytes).map_err(|error| error.to_string())?;
        let value = Json::parse(python_strip(text)).map_err(|error| error.to_string())?;
        let Json::Object(members) = value else {
            return Err("UI PID file must contain an object".to_owned());
        };
        let member = |wanted: &str| {
            let found = members.iter().find(|(name, _)| name == wanted);
            found.map_or(&Json::Null, |(_, value)| value)
        };
        let Json::Int(digits) = member("pid") else {
            return Err("UI PID file is missing an integer pid".to_owned());
        };
        let pid = digits.parse().ok().filter(|&pid| pid > 0);
        let pid = pid.ok_or_else(|| format!("no process has PID {digits}"))?;
        let started_at = match member("started_at") {
            Json::Null => None,
            // Python's bool is an int.
            Json::Bool(flag) => Some(f64::from(u8::from(*flag))),
            // Digits always parse. If they did not, no start time would match.
            Json::Int(digits) => Some(digits.parse().unwrap_or(f64::NAN)),
            Json::Float(number) => Some(*number),
            Json::Str(_) | Json::Array(_) | Json::Object(_) => {
                return Err("UI PID file started_at must be numeric".to_owned());
            }
        };
        Ok(Self { pid, started_at })
    }

    /// `_process_start_matches` (`src/gobby/cli/utils_ui.py:57-63`): whether the process that
    /// started at `started` is the recorded one, with less than 1.0 s between the two.
    pub(super) fn start_matches(&self, started: Option<f64>) -> bool {
        self.started_at
            .is_none_or(|recorded| started.is_some_and(|started| (recorded - started).abs() < 1.0))
    }
}

/// `_get_ui_pid` (`src/gobby/cli/ui.py:72-83`): the recorded pid while that process runs.
pub fn running_pid(home: &Path, processes: &dyn Processes) -> Option<u32> {
    let record = Record::parse(&std::fs::read(path(home)).ok()?).ok()?;
    let runs =
        processes.is_alive(record.pid) && record.start_matches(processes.start_time(record.pid));
    runs.then_some(record.pid)
}

/// `_write_ui_pid_record` (`src/gobby/cli/utils_ui.py:45-54`).
pub(super) fn write(home: &Path, server: Found) -> io::Result<()> {
    let pid = server.pid;
    let started_at = server
        .started
        .map_or_else(|| "null".to_owned(), python_float_repr);
    let text = format!(r#"{{"pid": {pid}, "started_at": {started_at}}}"#);
    std::fs::write(path(home), text)
}

/// Remove `ui.pid` from the Gobby home. It may be missing, as in `unlink(missing_ok=True)`
/// (`src/gobby/cli/utils_ui.py:428`).
pub fn remove(home: &Path) -> io::Result<()> {
    match std::fs::remove_file(path(home)) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}
