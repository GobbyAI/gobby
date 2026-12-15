//! The native test-schema sweep: the daemon's own binary as a bounded child process.
//!
//! The step runs `<current_exe> schema sweep-test-schemas --age-hours 24`, the CLI handler
//! below, as a child that is killed and reaped at its 300 s run limit and when the lease
//! stops. Running it as a child keeps no blocking thread in the daemon.

use std::env;
use std::ffi::OsString;
use std::io;
use std::path::PathBuf;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use anyhow::{Context, Result};
use gobby_core::degradation::redact_database_url;
use gobby_core::postgres::connect_readwrite;
use gobby_core::schema::{SchemaRunner, sweep_test_schemas as sweep_orphaned_test_schemas};
use gobby_core::write_fence::{EPOCH_ENV, TOKEN_ENV, WriteFence};
use time::OffsetDateTime;
use tokio::process::Child;

use crate::periodic::registry::{
    Cadence, GroupOrigin, GroupSpec, NativeFuture, NativeOutcome, NativeStep, NativeStop,
    SegmentSpec,
};
use crate::startup::hub::{
    DATABASE_URL_ENV, DriverFailure, resolve_database_url, verify_database_identity,
};

/// The loop-list group.
pub const SWEEP_GROUP: &str = "test-schema-sweep";
/// The loop-list step.
pub const SWEEP_STEP: &str = "sweep-test-schemas";
/// Python's retention.
pub const SWEEP_AGE_HOURS: u64 = 24;
/// A run is killed at this bound, as Python's `spawn.run(timeout=300)` is.
pub const SWEEP_RUN_LIMIT: Duration = Duration::from_secs(300);
/// The next run starts this long after a run finishes.
pub const SWEEP_INTERVAL: Duration = Duration::from_secs(3600);

/// The cutover's expected-identity override, which a sweep child never inherits.
const EXPECTED_SCHEMA_IDENTITY_ENV: &str = "GOBBY_EXPECTED_SCHEMA_IDENTITY";

/// The program the sweep runs: the daemon's own executable, never a `PATH` lookup.
pub fn sweep_program() -> io::Result<PathBuf> {
    env::current_exe()
}

/// The sweep CLI's argv after the program.
pub fn sweep_args() -> Vec<OsString> {
    let age_hours = SWEEP_AGE_HOURS.to_string();
    [
        "schema",
        "sweep-test-schemas",
        "--age-hours",
        age_hours.as_str(),
    ]
    .into_iter()
    .map(OsString::from)
    .collect()
}

/// How the sweep child is launched. It has no `Debug`, so formatting it cannot print the
/// database URL. The [`Command`](tokio::process::Command) that [`SweepLauncher::command`]
/// builds carries that URL in its environment and its `Debug` output shows it, so that
/// command is never formatted or logged.
#[derive(Clone, PartialEq, Eq)]
pub struct SweepLauncher {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    /// The daemon's own database URL, which the child is pinned to.
    pub database_url: String,
    /// The lease lifetime's write fence, which the child's drops run under.
    pub fence: Option<WriteFence>,
}

impl SweepLauncher {
    /// The production launcher: [`sweep_program`] with [`sweep_args`], pinned to the
    /// daemon's own `database_url` and the lease lifetime's `fence`.
    pub fn production(database_url: &str, fence: Option<WriteFence>) -> io::Result<Self> {
        Ok(Self {
            program: sweep_program()?,
            args: sweep_args(),
            database_url: database_url.to_owned(),
            fence,
        })
    }

    /// The child command, killed when dropped.
    ///
    /// The environment is the one Python's `_run_gdaemon` passes: [`DATABASE_URL_ENV`] is set
    /// to the daemon's own database URL, so the child sweeps the database the daemon serves
    /// and never an inherited one, and the expected-identity override is removed.
    pub fn command(&self) -> tokio::process::Command {
        let mut command = tokio::process::Command::new(&self.program);
        command
            .args(&self.args)
            .env(DATABASE_URL_ENV, &self.database_url)
            .env_remove(EXPECTED_SCHEMA_IDENTITY_ENV)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .kill_on_drop(true);
        // The child's drops run under the lifetime's fence; without one it inherits none.
        match &self.fence {
            Some(fence) => {
                command
                    .env(EPOCH_ENV, fence.epoch().to_string())
                    .env(TOKEN_ENV, fence.token());
            }
            None => {
                command.env_remove(EPOCH_ENV).env_remove(TOKEN_ENV);
            }
        }
        command
    }
}

/// The sweep's group: one native segment, at startup then [`SWEEP_INTERVAL`] after each finish,
/// on a hub only.
pub fn sweep_group() -> GroupSpec {
    GroupSpec {
        group: SWEEP_GROUP.to_owned(),
        origin: GroupOrigin::LeaseNative,
        segments: vec![SegmentSpec::Native {
            step: SWEEP_STEP.to_owned(),
            skip_rest_on_error: false,
            error_scope: "sweep".to_owned(),
        }],
        slots: Vec::new(),
        node_slots: None,
        hub_only: true,
        // The 300 s bound belongs to the child (SWEEP_RUN_LIMIT), not to the iteration.
        iteration_timeout: None,
        cadence: Cadence {
            first_run: Duration::ZERO,
            next: SWEEP_INTERVAL,
        },
    }
}

/// The native sweep step over a launcher.
pub struct SweepStep {
    launcher: SweepLauncher,
}

impl SweepStep {
    pub fn new(launcher: SweepLauncher) -> Self {
        Self { launcher }
    }
}

/// A running sweep child. A run that is dropped before it reaped its child (the driver's
/// iteration deadline, or an abort) kills the child and reaps it on a task of its own.
struct RunningChild(Option<Child>);

impl RunningChild {
    async fn wait(&mut self) -> io::Result<ExitStatus> {
        let Some(child) = self.0.as_mut() else {
            return Err(io::Error::other("the sweep child was already reaped"));
        };
        let status = child.wait().await;
        self.0 = None;
        status
    }

    /// Kills the child and reaps it.
    async fn kill(&mut self) {
        if let Some(child) = self.0.as_mut() {
            if let Err(error) = child.kill().await {
                tracing::warn!(%error, "failed to kill the test-schema sweep child");
            }
            self.0 = None;
        }
    }
}

impl Drop for RunningChild {
    fn drop(&mut self) {
        let Some(mut child) = self.0.take() else {
            return;
        };
        let _ = child.start_kill();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let _ = child.wait().await;
            });
        }
    }
}

fn failed(error: String) -> NativeOutcome {
    NativeOutcome {
        ok: false,
        error: Some(error),
        next_delay: None,
        count: None,
    }
}

impl NativeStep for SweepStep {
    fn run(&self, mut stop: NativeStop) -> NativeFuture {
        let spawned = self.launcher.command().spawn();
        Box::pin(async move {
            let mut child = match spawned {
                Ok(child) => RunningChild(Some(child)),
                Err(error) => return failed(format!("failed to launch the sweep: {error}")),
            };
            tokio::select! {
                status = child.wait() => match status {
                    Ok(status) if status.success() => NativeOutcome {
                        ok: true,
                        error: None,
                        next_delay: None,
                        count: None,
                    },
                    Ok(status) => failed(format!("the sweep exited with {status}")),
                    Err(error) => failed(format!("failed to wait for the sweep: {error}")),
                },
                () = tokio::time::sleep(SWEEP_RUN_LIMIT) => {
                    child.kill().await;
                    failed(format!("the sweep was killed at its {}s run limit", SWEEP_RUN_LIMIT.as_secs()))
                }
                () = stop.stopped() => {
                    child.kill().await;
                    failed("the sweep was killed when the lease stopped".to_owned())
                }
            }
        })
    }
}

/// `gdaemon schema sweep-test-schemas --age-hours <age_hours>`: drops the aged, unlocked
/// test schemas of a hub whose schema identity matches this binary.
pub fn run_sweep_cli(age_hours: u64) -> Result<()> {
    let age_seconds =
        i64::try_from(age_hours.saturating_mul(60 * 60)).context("--age-hours is too large")?;
    let cutoff_epoch = OffsetDateTime::now_utc()
        .unix_timestamp()
        .checked_sub(age_seconds)
        .context("--age-hours is too large")?;
    // A daemon-launched sweep is handed its lifetime's fence; an operator's run has none.
    let fence = WriteFence::from_env(&|name| env::var(name).ok()).map_err(anyhow::Error::msg)?;
    let database_url = resolve_database_url()?;
    let mut client = connect_readwrite(&database_url).map_err(|_| {
        anyhow::anyhow!(
            "failed to connect to the Gobby PostgreSQL hub at {}",
            redact_database_url(&database_url)
        )
    })?;
    let schema = client
        .query_one("SELECT current_schema()", &[])?
        .get::<_, Option<String>>(0)
        .context("PostgreSQL connection has no current schema")?;
    verify_database_identity(&mut SchemaRunner::new(&mut client, &schema)?, true)
        .map_err(DriverFailure::redact)?;
    let dropped = sweep_orphaned_test_schemas(&mut client, cutoff_epoch, fence.as_ref())?;
    println!("swept {dropped} orphaned PostgreSQL test schema(s)");
    Ok(())
}

#[cfg(all(test, unix))]
#[path = "sweep/tests.rs"]
mod tests;
