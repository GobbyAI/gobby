//! Dormant `gobby hooks run`: a stage's verification commands from `.gobby/project.json`, run
//! and printed as `src/gobby/cli/extensions.py` and `src/gobby/hooks/verification_runner.py`
//! run and print them.

use std::ffi::OsString;
use std::io::{self, IsTerminal};
use std::path::Path;
use std::process::Stdio;

use crate::command::operator::OperatorOutput;

#[cfg(all(test, unix))]
#[path = "../../../tests/hooks_run_verb.rs"]
mod tests;

/// What a run takes from the gclient process: the environment its commands inherit, a stdin
/// for each command, and whether stdout is a terminal that takes Click's colours.
pub(super) struct Host {
    pub(super) environment: Vec<(OsString, OsString)>,
    pub(super) stdin: Box<dyn Fn() -> Stdio + Send + Sync>,
    pub(super) color: bool,
}

impl Host {
    pub(super) fn current() -> Self {
        Self {
            environment: std::env::vars_os().collect(),
            stdin: Box::new(Stdio::inherit),
            color: io::stdout().is_terminal(),
        }
    }
}

/// `gobby hooks run`.
pub(super) async fn run(arguments: &[&str], cwd: &Path, host: &Host) -> OperatorOutput {
    let _ = (arguments, cwd, &host.environment, &host.stdin, host.color);
    OperatorOutput {
        exit: 2,
        ..OperatorOutput::default()
    }
}
