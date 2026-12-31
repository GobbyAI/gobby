//! The one shared child-process launcher for every native family.
//!
//! A watched child runs under an independent watchdog: the host binary re-enters itself through
//! the private `--child-watchdog <endpoint>` dispatch ([`dispatch_watchdog`]), the watchdog admits
//! only its launching parent on the inherited channel, starts the provider and reaps the
//! provider's tree when the owner stops or goes away.

use std::collections::BTreeMap;
use std::ffi::OsString;

mod cleanup;
pub(crate) mod env;
#[cfg(all(feature = "fake-child", any(target_os = "macos", target_os = "linux")))]
pub mod fake;
mod owned;
mod run;
mod staged;
mod survive;
#[cfg(any(windows, test))]
mod teardown;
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
pub use owned::{OwnedChild, OwnerLoss, StdioSpec, Watchdog};
#[cfg(unix)]
pub use run::run_cooperative;
pub use run::{
    CancelSignal, Capture, Captured, ChildError, ChildSpec, Cleanup, LeaderExit, RunOutcome,
    RunSpec, SpawnFailure, StopLadder, run, run_blocking, run_blocking_cancellable,
    run_with_checked_stdin,
};
pub use staged::{LinePredicate, StageCause, StagedInput, run_staged};
#[cfg(all(unix, feature = "acp-client"))]
pub(crate) use unix::peer_pid;
#[cfg(unix)]
pub use unix::wait_child_exit_unreaped;
pub use watchdog::{FRAME_LIMIT, WATCHDOG_ARG, WATCHDOG_REFUSED, dispatch_watchdog};

#[cfg(windows)]
pub use crate::windows_security::OwnerOnlySecurity;
#[cfg(any(unix, windows))]
pub use platform::watchdog_main;

/// The exact environment a child runs with; nothing else is inherited.
pub type ProviderEnvironment = BTreeMap<OsString, OsString>;

/// No watchdog is wired for this target, so every invocation is refused.
#[cfg(not(any(unix, windows)))]
#[must_use]
pub fn watchdog_main(_endpoint: &std::ffi::OsStr) -> i32 {
    WATCHDOG_REFUSED
}
