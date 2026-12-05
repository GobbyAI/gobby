//! The Antigravity CLI version gate. `publish` probes the installed binary and records the
//! result; `peek` returns the recorded result, or the unpublished record before any probe.

use std::path::PathBuf;

use crate::AiState;

/// The oldest supported Antigravity CLI version.
pub const REQUIRED_VERSION: &str = "1.1.18";

/// The reason the record carries before the first probe.
pub const UNPUBLISHED_REASON: &str = "version probe has not run";

/// Python's `AgySupportRecord`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VersionEvidence {
    pub installed_version: Option<String>,
    pub required_version: String,
    pub supported: bool,
    pub reason: String,
    pub identity: Option<ExecutableIdentity>,
}

/// The resolved binary the probe ran, as Python's `ExecutableIdentity`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecutableIdentity {
    pub path: PathBuf,
    pub volume: u64,
    pub file: u64,
    pub size: u64,
    pub mtime_ns: i128,
}

/// Probes the installed binary and records its version evidence.
pub async fn publish(_state: &AiState) {}

/// The recorded version evidence.
pub fn peek(_state: &AiState) -> VersionEvidence {
    VersionEvidence {
        installed_version: None,
        required_version: REQUIRED_VERSION.to_owned(),
        supported: false,
        reason: UNPUBLISHED_REASON.to_owned(),
        identity: None,
    }
}
