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

/// The owned streaming half.
#[cfg(unix)]
pub mod owned {
    pub use gobby_core::child::{
        ChildError, ChildSpec, OwnedChild, OwnerLoss, StdioSpec, StopLadder, Watchdog,
    };

    /// The survivable policy. Until it exists this stands in with the watched one, which reaps
    /// the tree on owner loss.
    pub fn survive() -> OwnerLoss {
        OwnerLoss::ReapTree {
            watchdog: Watchdog::new(crate::fixture()),
        }
    }

    /// Hands `child`'s tree over so it outlives the handle. Until it exists this stands in with
    /// dropping the handle, which reaps the tree.
    pub fn detach(child: OwnedChild) -> Result<(), ChildError> {
        drop(child);
        Ok(())
    }
}

/// What the Windows teardown tests run against.
#[cfg(windows)]
pub mod windows {
    pub use gobby_core::child::{
        ChildSpec, OwnedChild, OwnerLoss, StdioSpec, StopLadder, Watchdog,
    };
}
