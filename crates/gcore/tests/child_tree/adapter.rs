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

    /// The survivable policy.
    pub fn survive() -> OwnerLoss {
        OwnerLoss::Survive
    }

    /// Hands `child`'s tree over so it outlives the handle.
    pub fn detach(child: OwnedChild) -> Result<(), ChildError> {
        child.detach()
    }
}

/// The shared fake child driver a consumer test launches in place of a real CLI: the
/// harness-free `fake_child_driver` target.
#[cfg(all(feature = "fake-child", any(target_os = "macos", target_os = "linux")))]
pub mod fake {
    use std::path::PathBuf;

    pub use gobby_core::child::fake::Record;

    /// The driver executable, named by `GOBBY_TEST_FAKE_CHILD`.
    pub fn driver() -> PathBuf {
        PathBuf::from(std::env::var_os("GOBBY_TEST_FAKE_CHILD").expect(
            "GOBBY_TEST_FAKE_CHILD names the fake_child_driver test binary; cargo nextest sets \
             it through the gcore-child-fixtures setup script in .config/nextest.toml",
        ))
    }
}

/// What the Windows teardown tests run against.
#[cfg(windows)]
pub mod windows {
    pub use gobby_core::child::{
        ChildSpec, OwnedChild, OwnerLoss, StdioSpec, StopLadder, Watchdog,
    };
}
