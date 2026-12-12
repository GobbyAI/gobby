//! Declaration of the process adapter boundary. No process implementation lives here.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use gobby_core::route_family::BoxFut;

pub struct CommandRequest {
    pub argv: Vec<String>,
    pub cwd: PathBuf,
    pub env: BTreeMap<String, String>,
    pub timeout: Duration,
    pub output_limit: usize,
}

pub struct CommandResult {
    pub exit_status: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub timed_out: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandRunnerError {
    SeamUnavailable,
    Failed,
}

pub trait CommandRunner: Send + Sync {
    fn run<'a>(
        &'a self,
        request: CommandRequest,
    ) -> BoxFut<'a, Result<CommandResult, CommandRunnerError>>;
}
