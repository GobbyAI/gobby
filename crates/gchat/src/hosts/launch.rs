//! Inputs resolved by the chat router before it starts a provider.
use std::path::PathBuf;
use std::time::SystemTime;

use serde_json::Value;

use crate::wire::HistoryMessage;
use crate::ws_config::ChatMode;
use crate::ws_turn::TurnIdentity;

#[path = "launch/agy_digest.rs"]
mod agy_digest;
pub use agy_digest::{hook_environment_hash, hook_registration_hash, sandbox_policy_hash};

#[cfg(any(unix, test))]
#[path = "launch/agy_probe.rs"]
mod agy_probe;
#[cfg(unix)]
pub use agy_probe::{AGY_LAUNCH_NONCE_ENV, PreparedAgyProbe, ProbeError, issue_agy_hook_proof};

pub struct ProviderLaunch {
    pub cwd: PathBuf,
    pub workspace_generation: u64,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub permission_mode: ChatMode,
    pub sandbox: SandboxSnapshot,
    pub daemon_port: u16,
    pub websocket_port: u16,
    pub provider_resume_id: Option<String>,
    pub session_ref: Option<String>,
    pub source_session_id: Option<String>,
    pub history: LaunchHistory,
    pub system_prompt_override: Option<String>,
    pub agy_hook_proof: Option<AgyHookProof>,
}

/// The policy pinned when the chat session was created.
pub struct SandboxSnapshot {
    pub policy_hash: String,
    pub policy: SandboxPolicy,
}

pub enum SandboxPolicy {
    Disabled,
    Enabled(Value),
}

pub enum LaunchHistory {
    None,
    Loaded(Vec<HistoryMessage>),
    /// The host still owes history on a later attempt.
    Unreadable,
}

/// Single-use AGY launch authority issued for one prepared provider launch.
pub struct AgyHookProof {
    binding: AgyLaunchBinding,
}

impl AgyHookProof {
    /// Consume the proof when comparing it with the prepared launch.
    #[must_use]
    pub fn matches(self, actual: &AgyLaunchBinding) -> bool {
        &self.binding == actual
    }

    #[cfg(test)]
    pub(crate) fn for_test(binding: AgyLaunchBinding) -> Self {
        Self { binding }
    }
}

/// Identity of the prepared AGY launch, independent of permission to start it.
#[derive(PartialEq, Eq)]
pub struct AgyLaunchBinding {
    pub provider: String,
    /// The session ID in this identity is the run identity for a chat launch.
    pub target: TurnIdentity,
    pub executable: PathBuf,
    pub executable_identity: AgyExecutableIdentity,
    pub cwd: PathBuf,
    pub hook_registration: [u8; 32],
    pub hook_environment: [u8; 32],
    pub sandbox_policy: [u8; 32],
}

/// File identity and metadata of the canonical executable.
#[derive(PartialEq, Eq)]
pub struct AgyExecutableIdentity {
    pub volume: u64,
    pub file: u64,
    pub size: u64,
    pub modified: SystemTime,
}

#[cfg(test)]
mod agy_hook_proof_tests {
    use super::*;
    use std::time::{Duration, UNIX_EPOCH};

    fn binding() -> AgyLaunchBinding {
        AgyLaunchBinding {
            provider: "agy".into(),
            target: TurnIdentity {
                conversation_id: "conversation".into(),
                project_id: "project".into(),
                session_id: "session".into(),
            },
            executable: PathBuf::from("/test/bin/agy"),
            executable_identity: AgyExecutableIdentity {
                volume: 1,
                file: 2,
                size: 3,
                modified: UNIX_EPOCH,
            },
            cwd: PathBuf::from("/test/workspace"),
            hook_registration: [1; 32],
            hook_environment: [2; 32],
            sandbox_policy: [3; 32],
        }
    }

    #[test]
    fn agy_hook_proof_accepts_the_exact_binding() {
        assert!(AgyHookProof::for_test(binding()).matches(&binding()));
    }

    #[test]
    fn agy_hook_proof_refuses_each_changed_field() {
        type Change = (&'static str, fn(&mut AgyLaunchBinding));
        let changes: &[Change] = &[
            ("provider", |b| b.provider = "other".into()),
            ("conversation", |b| b.target.conversation_id.push('2')),
            ("project", |b| b.target.project_id.push('2')),
            ("session/run", |b| b.target.session_id.push('2')),
            ("binary path", |b| b.executable.push("other")),
            ("binary volume", |b| b.executable_identity.volume += 1),
            ("binary file", |b| b.executable_identity.file += 1),
            ("binary size", |b| b.executable_identity.size += 1),
            ("binary modification time", |b| {
                b.executable_identity.modified += Duration::from_secs(1);
            }),
            ("working directory", |b| b.cwd.push("other")),
            ("hook registration", |b| b.hook_registration[0] ^= 1),
            ("hook environment", |b| b.hook_environment[0] ^= 1),
            ("sandbox policy", |b| b.sandbox_policy[0] ^= 1),
        ];
        for (field, change) in changes {
            let mut actual = binding();
            change(&mut actual);
            assert!(
                !AgyHookProof::for_test(binding()).matches(&actual),
                "accepted a different {field}"
            );
        }
    }
}
