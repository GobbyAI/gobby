use std::ffi::{OsStr, OsString};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use gobby_core::bootstrap::{self, HubDatabaseBootstrap};
use gobby_core::child::{
    Capture, Captured, ChildSpec, Cleanup, EnvPolicy, LeaderExit, RunOutcome, RunSpec,
};
use gobby_core::pid_file::{probe_daemon_lock, CheckedDaemonIdentity, ProbeState};

use crate::command::comms::Console;
use crate::command::daemon_probe::serving_daemon;
use crate::command::offline_operation::{self, Interrupt};
use crate::command::operator::{escape_terminal_multiline, OperatorClient};
use crate::command::protected_runs::clear_proved_runs;
use crate::command::restart::host::prove_start;
use crate::command::{start, stop};

use super::workflow::{failed, Host, DATABASE_ENV};
use super::{OperatorContext, OperatorOutput};

#[cfg(test)]
mod tests;

const PREFLIGHT_LIMIT: Duration = Duration::from_secs(120);
const OUTPUT_LIMIT: usize = 64 * 1024;

pub(super) struct LiveHost<'a> {
    context: &'a OperatorContext,
    identity: OnceLock<CheckedDaemonIdentity>,
    bootstrap: OnceLock<HubDatabaseBootstrap>,
    interrupt: Interrupt,
    cleanup_unconfirmed: AtomicBool,
}

impl<'a> LiveHost<'a> {
    pub(super) fn new(context: &'a OperatorContext) -> Self {
        Self {
            context,
            identity: OnceLock::new(),
            bootstrap: OnceLock::new(),
            interrupt: Interrupt::default(),
            cleanup_unconfirmed: AtomicBool::new(false),
        }
    }

    fn pid_file(&self) -> PathBuf {
        self.context.gobby_home.join("gobby.pid")
    }

    fn original(&self) -> Result<&CheckedDaemonIdentity, String> {
        self.identity
            .get()
            .ok_or_else(|| "No admitted daemon identity".into())
    }

    fn configuration(&self) -> Result<&HubDatabaseBootstrap, String> {
        self.bootstrap
            .get()
            .ok_or_else(|| "No admitted daemon bootstrap".into())
    }

    fn client(&self) -> Result<OperatorClient, String> {
        let bootstrap = self.configuration()?;
        let url =
            gobby_core::daemon_url::local_daemon_url(&bootstrap.bind_host, bootstrap.daemon_port);
        OperatorClient::for_local_listener(
            &url,
            &self.context.gobby_home,
            &self.context.bootstrap_path(),
        )
        .map_err(|error| error.message)
    }

    async fn prove_original(&self) -> Result<(), String> {
        let port = self.configuration()?.daemon_port;
        if serving_daemon(&self.pid_file(), port).await?.as_ref() == Some(self.original()?) {
            Ok(())
        } else {
            Err("the daemon identity changed before hub backup".into())
        }
    }

    async fn state(&self) -> Result<ProbeState, String> {
        let path = self.pid_file();
        tokio::task::spawn_blocking(move || probe_daemon_lock(&path))
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| format!("Cannot inspect the daemon singleton: {error}"))
    }
}

impl Host for LiveHost<'_> {
    fn variable(&self, name: &str) -> Option<OsString> {
        std::env::var_os(name)
    }

    fn admission(&self) -> Result<(), String> {
        gobby_core::activation::refusal("hub-backup", false)
            .map_or(Ok(()), |reason| Err(reason.into()))
    }

    async fn daemon_running(&self) -> Result<bool, String> {
        match self.state().await? {
            ProbeState::Absent | ProbeState::StaleReservation => Ok(false),
            ProbeState::Daemon => {
                let bootstrap = start::host_bootstrap(self.context)?;
                let identity = serving_daemon(&self.pid_file(), bootstrap.daemon_port)
                    .await?
                    .ok_or("The running daemon's identity or listener could not be proved")?;
                self.bootstrap
                    .set(bootstrap)
                    .map_err(|_| "The daemon bootstrap was already captured")?;
                self.identity
                    .set(identity)
                    .map_err(|_| "The daemon identity was already captured")?;
                Ok(true)
            }
            _ => Err("The daemon singleton is busy or transitioning".into()),
        }
    }

    async fn start_proof(&self) -> Result<(), String> {
        let proof = prove_start(self.context, false, &mut OperatorOutput::default()).await?;
        if &proof == self.configuration()? {
            Ok(())
        } else {
            Err("The daemon bootstrap changed before the start proof".into())
        }
    }

    async fn handoff(&self, force: bool, wait: bool) -> Result<(), String> {
        if force {
            return Ok(());
        }
        let daemon = self.context.gdaemon().map_err(|error| error.message)?;
        let mut arguments = vec!["handoff-guard"];
        let limit = if wait {
            arguments.push("--wait");
            Duration::from_secs(31 * 60)
        } else {
            Duration::from_secs(60)
        };
        start::oneshot(
            daemon.path(),
            self.context,
            self.configuration()?,
            arguments,
            limit,
        )
        .await?;
        Ok(())
    }

    async fn protected_runs(&self, force: bool, wait: bool) -> Result<Vec<String>, String> {
        self.prove_original().await?;
        let client = self.client()?;
        let mut messages = Vec::new();
        let cleared = clear_proved_runs(
            &client,
            async || self.prove_original().await,
            force,
            wait,
            |message, _| messages.push(message.into()),
        )
        .await;
        if cleared {
            Ok(messages)
        } else {
            Err(messages.join("\n"))
        }
    }

    async fn stop(&self, force: bool, wait: bool) -> Result<(), String> {
        if self.interrupt.token().is_cancelled() {
            return Err("Hub backup was interrupted before shutdown".into());
        }
        self.admission()?;
        let client = self.client()?;
        // Force has already passed the proven protected-run policy. Forward it so the
        // route does not refuse the very run the operator approved interrupting.
        stop::stop_checked(
            self.context,
            &client,
            self.original()?,
            force,
            wait,
            async || {
                self.prove_original().await?;
                self.interrupt.arm()?;
                if self.interrupt.token().is_cancelled() {
                    return Err("Hub backup was interrupted before shutdown".into());
                }
                Ok(())
            },
        )
        .await
    }

    async fn original_daemon_gone(&self) -> Result<bool, String> {
        offline_operation::original_daemon_gone(self.pid_file(), self.original()?.clone()).await
    }

    async fn one_shot(&self, command: &mut Command) -> OperatorOutput {
        let daemon = match self.context.gdaemon() {
            Ok(daemon) => daemon,
            Err(error) => return OperatorOutput::from_error(error),
        };
        if !daemon.path().is_absolute() {
            return failed("The gdaemon executable path must be absolute");
        }
        let mut environment = start::launch_environment(self.context);
        for (name, value) in command.get_envs() {
            if let Some(value) = value {
                environment.insert(name.to_owned(), value.to_owned());
            }
        }
        let inherited = start::inherited_environment()
            .into_iter()
            .filter(|(name, _)| name != DATABASE_ENV)
            .collect();
        let child = ChildSpec::new(daemon.path().as_os_str(), &self.context.cwd)
            .args(command.get_args())
            .env(
                inherited,
                EnvPolicy::Inherit {
                    remove: &["GOBBY_BACKEND_COMMAND"],
                    overlay: environment,
                },
            );
        let spec = RunSpec {
            child,
            stdin: None,
            stdout: Capture::Head(OUTPUT_LIMIT),
            stderr: Capture::Head(OUTPUT_LIMIT),
            leader_exit: LeaderExit::Return,
        };
        let action = command.get_args().nth(1);
        let result = if action == Some(OsStr::new("preflight")) {
            gobby_core::child::run(
                spec,
                Instant::now() + PREFLIGHT_LIMIT,
                self.interrupt.token().clone(),
            )
            .await
        } else {
            if let Err(reason) = self.interrupt.arm() {
                return failed(&reason);
            }
            gobby_core::child::run_cooperative(spec, self.interrupt.token().clone()).await
        };
        let bootstrap = bootstrap::private::read(&self.context.bootstrap_path()).ok();
        let (code, capture, cleanup) = match result {
            RunOutcome::Exited {
                code,
                capture,
                cleanup,
            } => (code, capture, cleanup),
            RunOutcome::Signaled {
                signal,
                capture,
                cleanup,
            } => (signal.saturating_add(128), capture, cleanup),
            RunOutcome::Cancelled { capture, cleanup } => {
                return self.interrupted(capture, cleanup, bootstrap.as_ref());
            }
            RunOutcome::TimedOut { .. } => return failed("The hub-backup child timed out"),
            _ => return failed("The hub-backup child could not complete"),
        };
        if action == Some(OsStr::new("run")) && self.interrupt.token().is_cancelled() {
            return self.interrupted(capture, cleanup, bootstrap.as_ref());
        }
        if cleanup == Cleanup::Unconfirmed {
            self.cleanup_unconfirmed.store(true, Ordering::Relaxed);
            return failed("The hub-backup child did not confirm exit");
        }
        child_output(code, capture, bootstrap.as_ref())
    }

    async fn start(&self) -> Result<(), String> {
        if self.cleanup_unconfirmed.load(Ordering::Relaxed) {
            return Err("the hub-backup child did not confirm exit".into());
        }
        match self.state().await? {
            ProbeState::Absent => {}
            _ => return Err("a daemon or reservation already owns the singleton".into()),
        }
        let output = start::start(&[], self.context, true).await;
        if output.exit == 0 {
            Ok(())
        } else {
            Err(output.stderr.trim().to_owned())
        }
    }

    fn confirm_restore(&self) -> Result<bool, String> {
        Console::stdin()
            .map_err(|error| error.to_string())?
            .confirm("Restore PostgreSQL and files_home from this hub backup?")
            .map_err(|stop| {
                let output = OperatorOutput::from(stop);
                if output.stderr.is_empty() {
                    "Restore was not confirmed".into()
                } else {
                    output.stderr.trim().to_owned()
                }
            })
    }
}

impl LiveHost<'_> {
    fn interrupted(
        &self,
        capture: Captured,
        cleanup: Cleanup,
        bootstrap: Option<&HubDatabaseBootstrap>,
    ) -> OperatorOutput {
        if cleanup == Cleanup::Unconfirmed {
            self.cleanup_unconfirmed.store(true, Ordering::Relaxed);
        }
        let mut output = failed("Hub backup was interrupted");
        output.exit = 130;
        output
            .stderr
            .push_str(&child_stderr(&capture.stderr, bootstrap));
        output
    }
}

fn child_output(
    code: i32,
    capture: Captured,
    bootstrap: Option<&HubDatabaseBootstrap>,
) -> OperatorOutput {
    if capture.io.is_some()
        || capture.stdout_total != capture.stdout.len() as u64
        || capture.stderr_total != capture.stderr.len() as u64
    {
        return failed("The hub-backup child output was incomplete");
    }
    let Ok(stdout) = String::from_utf8(capture.stdout) else {
        return failed("The hub-backup child gave invalid output");
    };
    OperatorOutput {
        exit: code,
        stdout,
        stderr: child_stderr(&capture.stderr, bootstrap),
    }
}

fn child_stderr(bytes: &[u8], bootstrap: Option<&HubDatabaseBootstrap>) -> String {
    let stderr = String::from_utf8_lossy(bytes);
    match bootstrap {
        Some(bootstrap) => start::startup_text(&stderr, bootstrap),
        None => escape_terminal_multiline(&stderr).into_owned(),
    }
}
