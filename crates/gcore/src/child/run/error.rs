//! The engine's failure classes.

use std::fmt;

/// A fixed failure class. Its text never carries a path, argument or environment value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChildError {
    ExecutableNotFound,
    CwdNotFound,
    InvalidSpec,
    LaunchFailed,
    AdmissionRefused,
    MalformedFrame,
    FrameTooLarge,
    UnsupportedVersion,
    ContainmentFailed,
    IoFailed,
    CleanupFailed,
}

impl fmt::Display for ChildError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::ExecutableNotFound => "the child executable was not found",
            Self::CwdNotFound => "the child working directory was not found",
            Self::InvalidSpec => "the child launch specification is invalid",
            Self::LaunchFailed => "the child could not be launched",
            Self::AdmissionRefused => "the child watchdog refused its peer",
            Self::MalformedFrame => "the child watchdog received a malformed frame",
            Self::FrameTooLarge => "the child watchdog frame exceeds its limit",
            Self::UnsupportedVersion => "the child watchdog protocol version is unsupported",
            Self::ContainmentFailed => "the child could not be contained",
            Self::IoFailed => "the child's standard streams failed",
            Self::CleanupFailed => "the child tree could not be confirmed stopped",
        })
    }
}

impl std::error::Error for ChildError {}

/// A failed launch: its class, and the OS error number of the failed step when it had one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpawnFailure {
    pub error: ChildError,
    pub os: Option<i32>,
}

impl From<ChildError> for SpawnFailure {
    fn from(error: ChildError) -> Self {
        Self { error, os: None }
    }
}

impl From<SpawnFailure> for ChildError {
    fn from(failure: SpawnFailure) -> Self {
        failure.error
    }
}
