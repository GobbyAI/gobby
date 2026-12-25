//! Narrow AGY host used only by the catalog collector.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use gobby_ai::host::{
    AiHost, CommandError, CommandOutput, HostRequest, HostResponse, TransportError,
};
use gobby_core::child::{
    CancelSignal, Capture, ChildSpec, EnvPolicy, LeaderExit, RunOutcome, RunSpec, run,
};
use gobby_core::route_family::BoxFut;

const MAX_OUTPUT: usize = 1024 * 1024;
const MAX_TIME: Duration = Duration::from_secs(30);
const ENV: &[&str] = &[
    "HOME",
    "USERPROFILE",
    "USER",
    "LOGNAME",
    "PATH",
    "SYSTEMROOT",
];

pub(super) struct CatalogHost(pub(super) Arc<dyn AiHost>);

impl AiHost for CatalogHost {
    fn send(&self, _: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        Box::pin(async { Err(super::cli::unavailable()) })
    }

    fn run(
        &self,
        argv: &[&str],
        timeout: Duration,
    ) -> BoxFut<'_, Result<CommandOutput, CommandError>> {
        let args = argv.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>();
        Box::pin(async move {
            let args: Vec<_> = args.iter().map(String::as_str).collect();
            let executable = self.which("agy").ok_or(CommandError::NotFound)?;
            let executable = tokio::fs::canonicalize(executable)
                .await
                .map_err(|_| CommandError::NotFound)?;
            let command_args = match args.as_slice() {
                ["agy", "--output-format", "json", "models"] => &args[1..],
                [command, "--version"] if Path::new(command) == executable => &args[1..],
                _ => return Err(unavailable()),
            };
            let env = super::cli::environment();
            let spec = RunSpec {
                child: ChildSpec::new(executable, Path::new("/"))
                    .args(command_args)
                    .env(
                        env,
                        EnvPolicy::Clear {
                            allow: ENV,
                            overlay: [("GOBBY_HOOKS_DISABLED".into(), "1".into())].into(),
                        },
                    ),
                stdin: None,
                stdout: Capture::Head(MAX_OUTPUT),
                stderr: Capture::Head(MAX_OUTPUT),
                leader_exit: LeaderExit::AwaitEof,
            };
            let deadline = Instant::now() + timeout.min(MAX_TIME);
            let (code, output) = match run(spec, deadline, CancelSignal::new()).await {
                RunOutcome::Exited { code, capture, .. } => (Some(code), capture),
                RunOutcome::Signaled { capture, .. } => (None, capture),
                RunOutcome::TimedOut { .. } => return Err(CommandError::Timeout),
                _ => return Err(unavailable()),
            };
            if output.io.is_some()
                || output.stdout_total > MAX_OUTPUT as u64
                || output.stderr_total > MAX_OUTPUT as u64
            {
                return Err(unavailable());
            }
            Ok(CommandOutput {
                code,
                stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            })
        })
    }

    fn which(&self, name: &str) -> Option<PathBuf> {
        (name == "agy").then(|| self.0.which(name)).flatten()
    }

    fn jitter(&self, low: f64, _: f64) -> f64 {
        low
    }
}

fn unavailable() -> CommandError {
    CommandError::Other("AGY catalog command unavailable".into())
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    /// Resolves `agy` to a synthetic executable.
    struct FixtureHost(PathBuf);

    impl AiHost for FixtureHost {
        fn send(&self, _: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
            unreachable!("the catalog host sends no request")
        }

        fn run(&self, _: &[&str], _: Duration) -> BoxFut<'_, Result<CommandOutput, CommandError>> {
            unreachable!("the catalog host runs its own child")
        }

        fn which(&self, _: &str) -> Option<PathBuf> {
            Some(self.0.clone())
        }

        fn jitter(&self, low: f64, _: f64) -> f64 {
            low
        }
    }

    #[tokio::test]
    async fn agy_catalog_child_runs_with_hooks_disabled() {
        let home = tempfile::tempdir().expect("a temporary home");
        let agy = home.path().join("agy");
        std::fs::write(
            &agy,
            "#!/bin/sh\nprintf '%s' \"${GOBBY_HOOKS_DISABLED-unset}\"\n",
        )
        .expect("the synthetic agy");
        std::fs::set_permissions(&agy, std::fs::Permissions::from_mode(0o755))
            .expect("an executable agy");

        let output = CatalogHost(Arc::new(FixtureHost(agy)))
            .run(
                &["agy", "--output-format", "json", "models"],
                Duration::from_secs(30),
            )
            .await
            .expect("the synthetic agy runs");

        assert_eq!((output.code, output.stdout.as_str()), (Some(0), "1"));
    }
}
