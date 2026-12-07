//! What the child-tree tests run against: the shared child entry.

pub use gobby_core::child::{
    BASE_ENV_ALLOW, EnvPolicy, KeyCase, LookupMode, ProviderEnvironment, compose_env,
    compose_env_with, is_drive_relative, resolve_executable,
};
/// The one-shot half, exercised on Unix.
#[cfg(unix)]
pub use gobby_core::child::{
    CancelSignal, Capture, Captured, ChildError, ChildSpec, Cleanup, LeaderExit, RunOutcome,
    RunSpec, StopLadder, run, run_blocking,
};

/// The owned streaming half: the closest behavior before the shared engine owned it, the landed
/// watched launch. It ignores the stream modes (the watchdog's streams are always piped) and the
/// ladder (the landed watchdog runs TERM, two seconds, KILL), maps every launch failure to
/// `LaunchFailed`, and a dropped handle leaves its watchdog for the runtime to reap.
#[cfg(unix)]
pub mod owned {
    use std::ffi::OsString;
    use std::path::PathBuf;
    use std::process::ExitStatus;

    pub use gobby_core::child::{ChildError, StopLadder};
    use gobby_core::child::{
        EnvPolicy, ProviderEnvironment, Supervised, WATCHDOG_ARG, compose_env, launch_watched,
    };
    use tokio::process::{ChildStderr, ChildStdin, ChildStdout};

    #[expect(dead_code, reason = "the prior launch ignored the stream modes")]
    pub enum StdioSpec {
        Piped,
        Inherit,
        Null,
        File(std::fs::File),
    }

    pub struct ChildSpec<'a> {
        program: OsString,
        args: Vec<OsString>,
        cwd: PathBuf,
        base: ProviderEnvironment,
        policy: EnvPolicy<'a>,
    }

    impl ChildSpec<'_> {
        pub fn new(program: impl Into<OsString>, cwd: impl Into<PathBuf>) -> Self {
            Self {
                program: program.into(),
                args: Vec::new(),
                cwd: cwd.into(),
                base: ProviderEnvironment::new(),
                policy: EnvPolicy::Clear {
                    allow: &[],
                    overlay: ProviderEnvironment::new(),
                },
            }
        }

        pub fn args<I, S>(mut self, args: I) -> Self
        where
            I: IntoIterator<Item = S>,
            S: Into<OsString>,
        {
            self.args = args.into_iter().map(Into::into).collect();
            self
        }

        pub fn stop(self, _ladder: StopLadder) -> Self {
            self
        }

        pub fn stdin(self, _mode: StdioSpec) -> Self {
            self
        }

        pub fn stdout(self, _mode: StdioSpec) -> Self {
            self
        }

        pub fn stderr(self, _mode: StdioSpec) -> Self {
            self
        }
    }

    pub struct Watchdog {
        executable: PathBuf,
    }

    impl Watchdog {
        pub fn new(executable: impl Into<PathBuf>) -> Self {
            Self {
                executable: executable.into(),
            }
        }
    }

    pub enum OwnerLoss {
        ReapTree { watchdog: Watchdog },
    }

    pub struct OwnedChild(Supervised);

    impl OwnedChild {
        pub async fn spawn(spec: ChildSpec<'_>, loss: OwnerLoss) -> Result<Self, ChildError> {
            let OwnerLoss::ReapTree { watchdog } = loss;
            let env = compose_env(&spec.base, &spec.policy);
            let mut argv = vec![spec.program];
            argv.extend(spec.args);
            launch_watched(
                &watchdog.executable,
                WATCHDOG_ARG.as_ref(),
                &argv,
                &env,
                &spec.cwd,
            )
            .await
            .map(Self)
            .map_err(|_| ChildError::LaunchFailed)
        }

        pub fn take_stdin(&mut self) -> Option<ChildStdin> {
            self.0.watchdog.stdin.take()
        }

        pub fn take_stdout(&mut self) -> Option<ChildStdout> {
            self.0.watchdog.stdout.take()
        }

        pub fn take_stderr(&mut self) -> Option<ChildStderr> {
            self.0.watchdog.stderr.take()
        }

        /// The landed ladder: the watchdog's own TERM handling, whatever `ladder` asks.
        pub async fn stop(&mut self, _ladder: StopLadder) -> Result<(), ChildError> {
            self.0.terminate();
            Ok(())
        }

        pub async fn wait(&mut self) -> Result<ExitStatus, ChildError> {
            self.0
                .watchdog
                .wait()
                .await
                .map_err(|_| ChildError::IoFailed)
        }
    }
}
