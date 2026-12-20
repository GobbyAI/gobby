//! Declarations of the `run_command` ports: the process adapter boundary and the host that
//! materializes skill scripts, writes audits, delivers background results and spawns background
//! work. No process implementation lives here; effect policy lives in the rule pass.

use std::collections::{BTreeMap, HashSet};
use std::path::{Component, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gobby_core::route_family::BoxFut;
use uuid::Uuid;

/// Captured stdout bound (`run_command.py:21`).
pub const STDOUT_LIMIT_BYTES: usize = 256 * 1024;
/// Captured stderr bound (`run_command.py:22`).
pub const STDERR_LIMIT_BYTES: usize = 64 * 1024;

/// A materialized skill script. The adapter re-resolves `script` inside `scripts_dir` under its
/// launch guard immediately before spawn and appends the resolved path to argv
/// (`run_command_effects.py:233-241`, `run_command.py:111-132`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptTarget {
    pub scripts_dir: PathBuf,
    pub script: String,
}

impl ScriptTarget {
    /// Resolve a regular file without following links at or below the scripts directory.
    /// Materialization supplies the published directory. The runner repeats this check
    /// while holding the cache root lock through spawn.
    pub fn checked_path(&self) -> Option<PathBuf> {
        let mut path = self.scripts_dir.clone();
        if !path.symlink_metadata().ok()?.is_dir() {
            return None;
        }
        let mut components = std::path::Path::new(&self.script).components().peekable();
        while let Some(Component::Normal(component)) = components.next() {
            path.push(component);
            let metadata = path.symlink_metadata().ok()?;
            if components.peek().is_none() {
                return metadata.is_file().then_some(path);
            }
            if !metadata.is_dir() {
                return None;
            }
        }
        None
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandRequest {
    pub argv: Vec<String>,
    /// The caller-verified checkout of the admitted project.
    pub cwd: PathBuf,
    /// Authorized overrides, layered in order over the adapter's base environment.
    pub env: BTreeMap<String, String>,
    pub stdin: Vec<u8>,
    pub timeout: Duration,
    pub stdout_limit: usize,
    pub stderr_limit: usize,
    pub script: Option<ScriptTarget>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stream {
    Stdout,
    Stderr,
}

impl Stream {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stdout => "stdout",
            Self::Stderr => "stderr",
        }
    }
}

/// A child that ran to exit within its bounds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandResult {
    pub exit_status: Option<i32>,
    pub stdout: Vec<u8>,
    pub stdout_bytes: usize,
    pub stderr_bytes: usize,
}

/// A child that did not run to exit within its bounds; the adapter has killed and reaped it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandRunnerError {
    SeamUnavailable,
    /// Launch, pipe or wait failed (`spawn_error`).
    Failed {
        stdout_bytes: usize,
        stderr_bytes: usize,
    },
    TimedOut {
        stdout_bytes: usize,
        stderr_bytes: usize,
    },
    OutputLimit {
        stream: Stream,
        stdout_bytes: usize,
        stderr_bytes: usize,
    },
}

pub trait CommandRunner: Send + Sync {
    fn run<'a>(
        &'a self,
        request: CommandRequest,
    ) -> BoxFut<'a, Result<CommandResult, CommandRunnerError>>;
}

/// `RunCommandStatus` (`run_command.py:24-34`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunCommandStatus {
    Success,
    SpawnError,
    NonzeroExit,
    Timeout,
    OutputLimit,
    InvalidOutput,
    DeadlineExhausted,
    SkillResolutionError,
    SkillResolutionTimeout,
}

impl RunCommandStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::SpawnError => "spawn_error",
            Self::NonzeroExit => "nonzero_exit",
            Self::Timeout => "timeout",
            Self::OutputLimit => "output_limit",
            Self::InvalidOutput => "invalid_output",
            Self::DeadlineExhausted => "deadline_exhausted",
            Self::SkillResolutionError => "skill_resolution_error",
            Self::SkillResolutionTimeout => "skill_resolution_timeout",
        }
    }
}

/// `RunCommandPhase` (`run_command.py:35`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunCommandPhase {
    SkillResolution,
    Execution,
}

impl RunCommandPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SkillResolution => "skill_resolution",
            Self::Execution => "execution",
        }
    }
}

/// One `workflow_audit_log` effect row (`run_command_effects.py:377-412`): metadata only, never
/// argv, input or child output.
#[derive(Debug, Clone, PartialEq)]
pub struct RunCommandAudit {
    pub platform_session_id: Uuid,
    pub rule_name: String,
    pub rule_id: Uuid,
    pub status: RunCommandStatus,
    pub phase: RunCommandPhase,
    pub skill: Option<String>,
    pub script: Option<String>,
    pub duration: Duration,
    pub exit_code: Option<i32>,
    pub stdout_bytes: usize,
    pub stderr_bytes: usize,
    pub timeout: Duration,
    pub overflow_stream: Option<Stream>,
    pub background: bool,
}

/// A resolved skill's materialized scripts root and its authorized environment overrides.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaterializedScripts {
    pub scripts_dir: PathBuf,
    pub environment: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MaterializeFailed;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpawnRefused;

/// The host capabilities a `run_command` effect composes.
pub trait RunCommandHost: Send + Sync {
    /// The monotonic clock the effect's budget arithmetic reads.
    fn now(&self) -> Instant;
    fn runner(&self) -> Arc<dyn CommandRunner>;
    fn materialize<'a>(
        &'a self,
        skill: &'a str,
        project_id: Option<Uuid>,
    ) -> BoxFut<'a, Result<MaterializedScripts, MaterializeFailed>>;
    /// Best effort: a failed write changes nothing.
    fn audit(&self, record: RunCommandAudit) -> BoxFut<'_, ()>;
    /// A `command_result` message from the session to itself; best effort.
    fn deliver(&self, platform_session_id: Uuid, context: String) -> BoxFut<'_, ()>;
    /// Runs `work` detached on the host runtime.
    fn spawn(&self, work: BoxFut<'static, ()>) -> Result<(), SpawnRefused>;
}

/// The background dedupe key. A verified session's work and unverified work never share a key.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum BackgroundKey {
    Verified {
        platform_session_id: Uuid,
        rule_id: Uuid,
    },
    Unverified {
        project_id: Option<Uuid>,
        session_id: String,
        rule_id: Uuid,
    },
}

/// The in-flight background commands, kept by the host across passes.
/// As in Python, jobs are deduplicated per key with no global cap across keys.
#[derive(Debug, Default)]
pub struct BackgroundCommands {
    pub(super) live: Mutex<HashSet<BackgroundKey>>,
}

/// What one event lends the `run_command` effect.
pub struct RunCommandScope {
    pub host: Arc<dyn RunCommandHost>,
    pub background: Arc<BackgroundCommands>,
    /// The normalized event's session id.
    pub session_id: String,
    /// The verified platform session, when one is bound to `session_id`.
    pub platform_session_id: Option<Uuid>,
    /// The hook's shared blocking-effect deadline (`effect_deadline.py`); `None` leaves each
    /// effect its own cap.
    pub blocking_deadline: Option<Instant>,
    /// A verified local checkout supplied by the native hook owner.
    pub checkout: Option<String>,
}
