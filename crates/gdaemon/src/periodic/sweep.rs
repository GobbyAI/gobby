//! The native test-schema sweep: the daemon's own binary as a bounded child process
//! (R4-44, R4-49, R4-50).

use std::ffi::OsString;
use std::io;
use std::path::PathBuf;
use std::time::Duration;

use crate::periodic::registry::{
    Cadence, GroupSpec, NativeFuture, NativeOutcome, NativeStep, NativeStop, SegmentSpec,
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

/// The program the sweep runs: the daemon's own executable.
pub fn sweep_program() -> io::Result<PathBuf> {
    Ok(PathBuf::new())
}

/// The sweep CLI's argv after the program.
pub fn sweep_args() -> Vec<OsString> {
    Vec::new()
}

/// How the sweep child is launched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SweepLauncher {
    pub program: PathBuf,
    pub args: Vec<OsString>,
}

impl SweepLauncher {
    /// The production launcher: [`sweep_program`] with [`sweep_args`].
    pub fn production() -> io::Result<Self> {
        Ok(Self {
            program: sweep_program()?,
            args: sweep_args(),
        })
    }

    /// The child command, killed when dropped.
    pub fn command(&self) -> tokio::process::Command {
        tokio::process::Command::new(&self.program)
    }
}

/// The sweep's group: one native segment, at startup then [`SWEEP_INTERVAL`] after each finish,
/// on a hub only.
pub fn sweep_group() -> GroupSpec {
    GroupSpec {
        group: SWEEP_GROUP.to_owned(),
        segments: vec![SegmentSpec::Native {
            step: SWEEP_STEP.to_owned(),
            skip_rest_on_error: false,
        }],
        slots: Vec::new(),
        node_slots: None,
        hub_only: true,
        iteration_timeout: Some(SWEEP_RUN_LIMIT),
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

impl NativeStep for SweepStep {
    fn run(&self, stop: NativeStop) -> NativeFuture {
        let _ = (&self.launcher, stop);
        Box::pin(async {
            NativeOutcome {
                ok: false,
                error: None,
            }
        })
    }
}

#[cfg(all(test, unix))]
#[path = "sweep/tests.rs"]
mod tests;
