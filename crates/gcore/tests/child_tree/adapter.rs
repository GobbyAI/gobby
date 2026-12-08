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

/// The shared fake child driver a consumer test launches in place of a real CLI. Until it
/// exists, the driver is the child-tree fixture, which hosts the watchdog but plays no script and
/// writes no record.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub mod fake {
    use std::ffi::OsString;
    use std::path::{Path, PathBuf};

    /// The driver executable.
    pub fn driver() -> PathBuf {
        super::super::fixture()
    }

    /// What one launch of the driver received.
    pub struct Record {
        /// Its arguments, `argv[0]` as given.
        pub argv: Vec<OsString>,
        /// Its working directory.
        pub cwd: PathBuf,
        /// Its environment.
        pub env: Vec<(OsString, OsString)>,
        /// Its standard input, when its script read it and it reached its exit.
        pub stdin: Option<Vec<u8>>,
        /// The names in its working directory, when it reached its exit.
        pub cwd_files: Option<Vec<OsString>>,
        /// The grandchild its script left, once started.
        pub grandchild: Option<i32>,
    }

    impl Record {
        /// The record of launch `launch` (from 1) of the driver linked into `dir`.
        pub fn read(_dir: &Path, _launch: usize) -> Option<Self> {
            None
        }
    }
}

/// What the Windows teardown tests run against.
#[cfg(windows)]
pub mod windows {
    pub use gobby_core::child::{
        ChildSpec, OwnedChild, OwnerLoss, StdioSpec, StopLadder, Watchdog,
    };
}
