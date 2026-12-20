//! Run one admitted command and keep ownership until its output and exit are settled.

use std::ffi::OsString;
use std::io;
use std::path::PathBuf;
use std::time::Duration;

use gobby_core::child::{
    ChildSpec, EnvPolicy, OwnedChild, OwnerLoss, ProviderEnvironment, StdioSpec, StopLadder,
    Watchdog,
};
use gobby_core::route_family::BoxFut;
use gobby_skills::script_cache::lock_root_async;
use gobby_workflows::engine::external_commands::{
    CommandRequest, CommandResult, CommandRunner, CommandRunnerError, Stream,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};

pub(super) struct Runner {
    pub(super) environment: ProviderEnvironment,
    pub(super) watchdog: PathBuf,
}

enum Failure {
    Io,
    Overflow(Stream),
}

impl CommandRunner for Runner {
    fn run(
        &self,
        request: CommandRequest,
    ) -> BoxFut<'_, Result<CommandResult, CommandRunnerError>> {
        Box::pin(self.execute(request))
    }
}

impl Runner {
    async fn execute(&self, request: CommandRequest) -> Result<CommandResult, CommandRunnerError> {
        let mut owner = None;
        let mut stdout = Vec::new();
        let (mut stdout_bytes, mut stderr_bytes) = (0, 0);
        let stop = StopLadder::immediate_force(Duration::from_secs(1));
        let result = tokio::time::timeout(request.timeout, async {
            let mut argv = request.argv.into_iter().map(OsString::from);
            let program = argv.next().ok_or(Failure::Io)?;
            let mut args: Vec<_> = argv.collect();
            let guard = if let Some(target) = request.script {
                let root = target
                    .scripts_dir
                    .parent()
                    .and_then(std::path::Path::parent)
                    .ok_or(Failure::Io)?;
                let guard = lock_root_async(root).await.map_err(|_| Failure::Io)?;
                args.push(target.checked_path().ok_or(Failure::Io)?.into_os_string());
                Some(guard)
            } else {
                None
            };
            let spec = ChildSpec::new(program, request.cwd)
                .args(args)
                .env(
                    self.environment.clone(),
                    EnvPolicy::Inherit {
                        remove: &["CLAUDECODE"],
                        overlay: request
                            .env
                            .into_iter()
                            .map(|(key, value)| (key.into(), value.into()))
                            .collect(),
                    },
                )
                .stdin(StdioSpec::Piped)
                .stdout(StdioSpec::Piped)
                .stderr(StdioSpec::Piped)
                .stop(stop);
            let child = owner.insert(
                OwnedChild::spawn(
                    spec,
                    OwnerLoss::ReapTree {
                        watchdog: Watchdog::new(&self.watchdog),
                    },
                )
                .await
                .map_err(|_| Failure::Io)?,
            );
            drop(guard);
            let mut stdin = child.take_stdin().ok_or(Failure::Io)?;
            let out = child.take_stdout().ok_or(Failure::Io)?;
            let err = child.take_stderr().ok_or(Failure::Io)?;
            let write = async move {
                // The child may finish without reading the request. Drop the pipe in either
                // case so a child reading to EOF can proceed.
                match stdin.write_all(&request.stdin).await {
                    Ok(()) => Ok(()),
                    Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
                    Err(_) => Err(Failure::Io),
                }
            };
            let wait = async { child.wait().await.map_err(|_| Failure::Io) };
            let (_, (), (), exit) = tokio::try_join!(
                write,
                drain(
                    out,
                    &mut stdout_bytes,
                    request.stdout_limit,
                    Stream::Stdout,
                    Some(&mut stdout)
                ),
                drain(
                    err,
                    &mut stderr_bytes,
                    request.stderr_limit,
                    Stream::Stderr,
                    None
                ),
                wait
            )?;
            let code = exit.code();
            #[cfg(unix)]
            let code = {
                use std::os::unix::process::ExitStatusExt;
                code.or_else(|| exit.signal().map(|signal| -signal))
            };
            Ok(code)
        })
        .await;

        if !matches!(result, Ok(Ok(_)))
            && let Some(child) = &mut owner
        {
            let _ = child.stop(stop).await;
        }
        match result {
            Ok(Ok(exit_status)) => Ok(CommandResult {
                exit_status,
                stdout,
                stdout_bytes,
                stderr_bytes,
            }),
            Ok(Err(Failure::Io)) => Err(CommandRunnerError::Failed {
                stdout_bytes,
                stderr_bytes,
            }),
            Ok(Err(Failure::Overflow(stream))) => Err(CommandRunnerError::OutputLimit {
                stream,
                stdout_bytes,
                stderr_bytes,
            }),
            Err(_) => Err(CommandRunnerError::TimedOut {
                stdout_bytes,
                stderr_bytes,
            }),
        }
    }
}

async fn drain(
    mut pipe: impl AsyncRead + Unpin,
    observed: &mut usize,
    limit: usize,
    stream: Stream,
    mut capture: Option<&mut Vec<u8>>,
) -> Result<(), Failure> {
    let mut buffer = [0; 8192];
    loop {
        let count = pipe.read(&mut buffer).await.map_err(|_| Failure::Io)?;
        if count == 0 {
            return Ok(());
        }
        *observed += count;
        if *observed > limit {
            return Err(Failure::Overflow(stream));
        }
        if let Some(capture) = &mut capture {
            capture.extend_from_slice(&buffer[..count]);
        }
    }
}
