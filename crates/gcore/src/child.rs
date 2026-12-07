//! The one shared child-process launcher for every native family.
//!
//! A watched child runs under an independent watchdog: the host binary re-enters itself through
//! the private `--child-watchdog <endpoint>` dispatch ([`dispatch_watchdog`]), the watchdog admits
//! only its launching parent on the inherited channel, starts the provider and reaps the
//! provider's tree when the owner stops or goes away.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io;

mod cleanup;
pub(crate) mod env;
mod run;
mod watchdog;

#[cfg(unix)]
mod unix;
#[cfg(unix)]
use unix as platform;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
mod windows_spawn;
#[cfg(windows)]
use windows as platform;

pub use env::{
    BASE_ENV_ALLOW, EnvPolicy, KeyCase, LookupMode, compose_env, compose_env_with,
    is_drive_relative, resolve_executable,
};
pub use run::{
    CancelSignal, Capture, Captured, ChildError, ChildSpec, Cleanup, LeaderExit, RunOutcome,
    RunSpec, StopLadder, run, run_blocking,
};
pub use watchdog::{FRAME_LIMIT, WATCHDOG_ARG, WATCHDOG_REFUSED, dispatch_watchdog};

#[cfg(any(unix, windows))]
pub use platform::{Supervised, launch_watched, watchdog_main};
#[cfg(windows)]
pub use windows::OwnerOnlySecurity;

/// The exact environment a child runs with; nothing else is inherited.
pub type ProviderEnvironment = BTreeMap<OsString, OsString>;

/// Why a watched launch did not start its provider.
#[derive(Debug)]
pub enum LaunchError {
    /// The watchdog channel could not be created or prepared.
    Channel(io::Error),
    /// The watchdog process could not be started.
    Start(io::Error),
    /// The launch request or its reply could not be exchanged.
    Exchange(io::Error),
    /// The watchdog reported that the provider could not be started.
    Provider(String),
    /// The watchdog exited before it reported the provider launch.
    Exited,
    /// The channel was opened by a process other than the watchdog.
    Refused,
}

/// No watchdog is wired for this target, so every invocation is refused.
#[cfg(not(any(unix, windows)))]
#[must_use]
pub fn watchdog_main(_endpoint: &std::ffi::OsStr) -> i32 {
    WATCHDOG_REFUSED
}
