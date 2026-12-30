//! The Cargo and Git children of a cutover.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use gobby_core::child::{
    resolve_executable, run_blocking, Capture, Captured, ChildSpec, EnvPolicy, LeaderExit,
    LookupMode, ProviderEnvironment, RunOutcome, RunSpec,
};
use gobby_core::installed_set::native_bin_name;

use crate::command::operator_dispatch::OperatorContext;

const BUILD_TIMEOUT: Duration = Duration::from_secs(1800);
const GIT_TIMEOUT: Duration = Duration::from_secs(60);
/// Every place that decides the embedded schema. A build from an uncommitted one can yield a
/// daemon whose schema apply cannot succeed.
const SCHEMA_INPUTS: [&str; 3] = [
    "crates/gcore/assets/schema",
    "crates/gcore/src/schema",
    super::PIN,
];

/// One tool run.
struct Job<'j> {
    program: &'j str,
    label: &'j str,
    arguments: &'j [&'j str],
    remove: &'j [&'j str],
    overlay: ProviderEnvironment,
    limit: Duration,
    stdout: Capture,
}

/// Runs the workspace's own tools from its root, with their output made safe to show.
pub(super) struct Tools<'a> {
    root: &'a Path,
    /// Where Cargo builds, told to it explicitly so that both sides name one directory.
    target: PathBuf,
    search_path: Option<&'a OsStr>,
    /// Removes credentials and database addresses from child output.
    redact: &'a dyn Fn(&str) -> String,
}

impl<'a> Tools<'a> {
    pub(super) fn new(
        root: &'a Path,
        context: &'a OperatorContext,
        redact: &'a dyn Fn(&str) -> String,
    ) -> Self {
        let target = context
            .cargo_target_dir
            .as_ref()
            .map_or_else(|| root.join("target"), |value| context.cwd.join(value));
        Self {
            root,
            target,
            search_path: context.search_path.as_deref(),
            redact,
        }
    }

    pub(super) fn artifact(&self, name: &str) -> PathBuf {
        self.target.join("release").join(native_bin_name(name))
    }

    /// Run `cargo` and answer the end of its standard output, unredacted: never show it.
    pub(super) fn cargo(
        &self,
        label: &str,
        arguments: &[&str],
        remove: &[&str],
        mut overlay: ProviderEnvironment,
        limit: Duration,
    ) -> Result<String, String> {
        overlay.insert("CARGO_TARGET_DIR".into(), self.target.clone().into());
        self.run(Job {
            program: "cargo",
            label,
            arguments,
            remove,
            overlay,
            limit,
            stdout: Capture::Tail(2000),
        })
    }

    /// Build packages in release mode.
    pub(super) fn build(&self, label: &str, packages: &[&str]) -> Result<(), String> {
        let mut arguments = vec!["build", "--release", "--locked"];
        arguments.extend_from_slice(packages);
        let overlay = ProviderEnvironment::new();
        self.cargo(label, &arguments, &[], overlay, BUILD_TIMEOUT)
            .map(drop)
    }

    /// The uncommitted schema inputs, as Git names them.
    pub(super) fn dirty_schema_inputs(&self) -> Result<Vec<String>, String> {
        let mut arguments = vec!["status", "--porcelain", "--untracked-files=all", "--"];
        arguments.extend(SCHEMA_INPUTS);
        let status = self.run(Job {
            program: "git",
            label: "schema input status",
            arguments: &arguments,
            remove: &[],
            overlay: ProviderEnvironment::new(),
            limit: GIT_TIMEOUT,
            stdout: Capture::Uncapped,
        })?;
        Ok(status
            .lines()
            .filter_map(|line| line.get(3..))
            .map(|path| path.trim().to_owned())
            .collect())
    }

    fn run(&self, job: Job<'_>) -> Result<String, String> {
        let Job {
            program,
            label,
            limit,
            ..
        } = job;
        let executable = resolve_executable(
            program.as_ref(),
            self.root,
            self.search_path,
            LookupMode::AbsolutePathOnly,
        )
        .ok_or_else(|| format!("{label} could not start: {program} is not on PATH"))?;
        let child = ChildSpec::new(&executable, self.root)
            .args(job.arguments)
            .env(
                std::env::vars_os().collect(),
                EnvPolicy::Inherit {
                    remove: job.remove,
                    overlay: job.overlay,
                },
            );
        let spec = RunSpec {
            child,
            stdin: None,
            stdout: job.stdout,
            // Errors end the output. Redaction keeps a head of 8 KiB, so both tails fit in it.
            stderr: Capture::Tail(6000),
            leader_exit: LeaderExit::AwaitEof,
        };
        match run_blocking(spec, Instant::now() + limit) {
            RunOutcome::Exited {
                code: 0, capture, ..
            } if capture.io.is_none() => Ok(String::from_utf8_lossy(&capture.stdout).into_owned()),
            RunOutcome::Exited { code, capture, .. } => {
                Err(self.failure(label, &capture, &format!("exit {code}")))
            }
            RunOutcome::Signaled {
                signal, capture, ..
            } => Err(self.failure(label, &capture, &format!("signal {signal}"))),
            RunOutcome::TimedOut { .. } => Err(format!(
                "{label} timed out after {} seconds",
                limit.as_secs()
            )),
            RunOutcome::SpawnFailed(error) => Err(format!("{label} could not start: {error}")),
            _ => Err(format!("{label} was stopped")),
        }
    }

    fn failure(&self, label: &str, capture: &Captured, status: &str) -> String {
        let stderr = whole_lines(&capture.stderr, capture.stderr_total);
        let stdout = whole_lines(&capture.stdout, capture.stdout_total);
        let output = format!("{}\n{}", stderr.trim(), stdout.trim());
        let safe = (self.redact)(output.trim());
        let detail = if safe.is_empty() { status } else { &safe };
        format!("{label} failed: {detail}")
    }
}

/// Drop a first line that the tail cut, because a partial address would escape redaction.
fn whole_lines(bytes: &[u8], total: u64) -> String {
    let text = String::from_utf8_lossy(bytes);
    if total > bytes.len() as u64 {
        text.split_once('\n')
            .map_or("", |(_, rest)| rest)
            .to_owned()
    } else {
        text.into_owned()
    }
}
