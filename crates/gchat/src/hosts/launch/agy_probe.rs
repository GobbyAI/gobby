#[cfg(unix)]
use std::ffi::OsString;
#[cfg(unix)]
use std::path::PathBuf;
#[cfg(unix)]
use std::time::Duration;

#[cfg(unix)]
use gobby_core::child::ProviderEnvironment;

#[cfg(unix)]
use super::{AgyHookProof, SandboxSnapshot, TurnIdentity};

#[derive(Debug, PartialEq, Eq)]
enum ListingError {
    InvalidResponse,
    ManagedGateMissing,
}

fn validate_hook_listing(
    _output: &[u8],
    _registration_source: &str,
    _managed_command: &str,
) -> Result<(), ListingError> {
    Err(ListingError::InvalidResponse)
}

#[cfg(unix)]
struct PreparedAgyProbe {
    target: TurnIdentity,
    executable: PathBuf,
    executable_hash: [u8; 32],
    cwd: PathBuf,
    chat_environment: ProviderEnvironment,
    slash_commands_enabled: bool,
    hook_registration: PathBuf,
    installed_ghook: PathBuf,
    sandbox_argv: Vec<OsString>,
    srt_config: PathBuf,
    srt_config_hash: [u8; 32],
    sandbox: SandboxSnapshot,
    timeout: Duration,
}

#[cfg(unix)]
#[derive(Debug, PartialEq, Eq)]
enum ProbeError {
    Unavailable,
    SlashCommandsDisabled,
    DisabledHookEnvironment,
    MissingRegistration,
    UnpinnedSandbox,
    UnsupportedVersion,
    ExecutableChanged,
    InvalidListing,
    TimedOut,
}

#[cfg(unix)]
async fn issue_agy_hook_proof(_prepared: PreparedAgyProbe) -> Result<AgyHookProof, ProbeError> {
    Err(ProbeError::Unavailable)
}

#[path = "agy_probe/tests.rs"]
mod tests;
