use std::io;
use std::time::{Duration, Instant};

use gobby_core::child::{
    self, CancelSignal, Capture, ChildError, ChildSpec, EnvPolicy, LeaderExit, ProviderEnvironment,
    RunOutcome, RunSpec, StopLadder,
};
use gobby_pipelines::executor::{BoxFuture, CommandRunner, ExecOutcome, ExecRequest};
use gobby_pipelines::render::filter_env;

// Keep the start of each stream while the child runner drains the remainder.
const MAX_EXEC_STREAM_BYTES: usize = 64 * 1024;

/// Runs an exec step in an owned child group with an explicit filtered environment.
pub struct PipelineCommandRunner {
    environment: ProviderEnvironment,
}

impl PipelineCommandRunner {
    pub fn new(environment: Vec<(String, String)>) -> Self {
        Self {
            environment: filter_env(environment, None)
                .into_iter()
                .map(|(name, value)| (name.into(), value.into()))
                .collect(),
        }
    }
}

impl CommandRunner for PipelineCommandRunner {
    fn run(&self, request: ExecRequest) -> BoxFuture<'_, ExecOutcome> {
        Box::pin(async move {
            let Some((program, args)) = request.argv.split_first() else {
                return ExecOutcome::SpawnFailed(io::ErrorKind::InvalidInput.into());
            };
            let Some(deadline) = Duration::try_from_secs_f64(request.timeout_seconds)
                .ok()
                .and_then(|duration| Instant::now().checked_add(duration))
            else {
                return ExecOutcome::SpawnFailed(io::ErrorKind::InvalidInput.into());
            };
            let cwd = match std::env::current_dir() {
                Ok(cwd) => cwd,
                Err(error) => return ExecOutcome::SpawnFailed(error.kind().into()),
            };
            let child = ChildSpec::new(program.as_str(), cwd)
                .args(args.iter().map(String::as_str))
                .env(
                    ProviderEnvironment::new(),
                    EnvPolicy::Clear {
                        allow: &[],
                        overlay: self.environment.clone(),
                    },
                )
                .stop(StopLadder::graceful(
                    Duration::from_millis(200),
                    Duration::from_secs(1),
                ));
            let run = RunSpec {
                child,
                stdin: None,
                stdout: Capture::Head(MAX_EXEC_STREAM_BYTES),
                stderr: Capture::Head(MAX_EXEC_STREAM_BYTES),
                leader_exit: LeaderExit::AwaitEof,
            };
            match child::run(run, deadline, CancelSignal::new()).await {
                RunOutcome::Exited { code, capture, .. } => ExecOutcome::Exited {
                    code,
                    stdout: capture.stdout,
                    stderr: capture.stderr,
                },
                RunOutcome::Signaled {
                    signal, capture, ..
                } => ExecOutcome::Signaled {
                    signal,
                    stdout: capture.stdout,
                    stderr: capture.stderr,
                },
                RunOutcome::TimedOut { .. } | RunOutcome::Cancelled { .. } => ExecOutcome::TimedOut,
                RunOutcome::StageUnmet { .. } => spawn_failure(ChildError::InvalidSpec),
                RunOutcome::SpawnFailed(error) => spawn_failure(error),
            }
        })
    }
}

fn spawn_failure(error: ChildError) -> ExecOutcome {
    // A raw errno would make the executor include the rendered program in its error.
    let kind = match error {
        ChildError::ExecutableNotFound | ChildError::CwdNotFound => io::ErrorKind::NotFound,
        ChildError::InvalidSpec => io::ErrorKind::InvalidInput,
        ChildError::AdmissionRefused => io::ErrorKind::PermissionDenied,
        _ => io::ErrorKind::Other,
    };
    ExecOutcome::SpawnFailed(kind.into())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use gobby_pipelines::executor::{ChildEnvironment, ChildWorkingDirectory};

    #[tokio::test]
    async fn high_volume_exec_keeps_only_the_head_of_each_stream() {
        let runner = PipelineCommandRunner::new(Vec::new());
        let result = runner
            .run(ExecRequest {
                argv: vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    concat!(
                        "printf stdout && /usr/bin/head -c 1048576 /dev/zero && ",
                        "printf stderr >&2 && /usr/bin/head -c 1048576 /dev/zero >&2"
                    )
                    .into(),
                ],
                timeout_seconds: 10.0,
                environment: ChildEnvironment::Inherit,
                working_directory: ChildWorkingDirectory::Inherit,
            })
            .await;
        let ExecOutcome::Exited {
            code: 0,
            stdout,
            stderr,
        } = result
        else {
            panic!("high-volume child did not finish successfully: {result:?}");
        };
        assert_eq!((stdout.len(), stderr.len()), (64 * 1024, 64 * 1024));
        assert!(stdout.starts_with(b"stdout"));
        assert!(stderr.starts_with(b"stderr"));
    }
}
