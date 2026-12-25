//! Run one admitted command and keep ownership until its output and exit are settled.

use std::ffi::OsString;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gobby_core::child::{
    ChildSpec, EnvPolicy, OwnedChild, OwnerLoss, ProviderEnvironment, StdioSpec, StopLadder,
    Watchdog,
};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_skills::script_cache::lock_root_async;
use gobby_workflows::engine::external_commands::{
    CommandRequest, CommandResult, CommandRunner, CommandRunnerError, Stream,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::runtime::{Handle, RuntimeFlavor};

use crate::front_door::hook_execution::replay::{replay_binding, replay_deadline};

pub(super) struct Runner {
    pub(super) environment: ProviderEnvironment,
    pub(super) watchdog: PathBuf,
    pub(super) pool: Arc<Pool>,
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
        Box::pin(async move {
            let Some(deadline) = replay_deadline() else {
                // Background effects run in their own command-owner task.
                return self.execute(request).await;
            };
            if let Some((session, scope)) = replay_binding() {
                let admitted = self
                    .pool
                    .transaction::<_, anyhow::Error, _>(None, async |tx| {
                        let row = tx
                            .query_opt(
                                "SELECT id FROM sessions WHERE id = $1 AND machine_id = $2
                                 AND project_id = $3",
                                &[&session, &scope.machine_id, &scope.project_id],
                            )
                            .await?;
                        Ok(row.is_some())
                    })
                    .await
                    .map_err(|_| CommandRunnerError::SeamUnavailable)?;
                if !admitted {
                    return Err(CommandRunnerError::SeamUnavailable);
                }
            }
            self.execute_owned(request, deadline)
        })
    }
}

impl Runner {
    /// A replay's future can be cancelled, but its foreground process must stop and be
    /// reaped before that cancellation can release the inbox claim.
    fn execute_owned(
        &self,
        mut request: CommandRequest,
        deadline: Instant,
    ) -> Result<CommandResult, CommandRunnerError> {
        request.timeout = request
            .timeout
            .min(deadline.saturating_duration_since(Instant::now()));
        if request.timeout.is_zero() {
            return Err(CommandRunnerError::TimedOut {
                stdout_bytes: 0,
                stderr_bytes: 0,
            });
        }
        let runtime = Handle::current();
        match runtime.runtime_flavor() {
            RuntimeFlavor::CurrentThread => std::thread::scope(|scope| {
                scope
                    .spawn(move || {
                        let runtime = tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build()
                            .map_err(|_| CommandRunnerError::SeamUnavailable)?;
                        runtime.block_on(self.execute(request))
                    })
                    .join()
                    .unwrap_or(Err(CommandRunnerError::SeamUnavailable))
            }),
            _ => tokio::task::block_in_place(|| runtime.block_on(self.execute(request))),
        }
    }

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
