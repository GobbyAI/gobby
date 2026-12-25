//! Pending shell workdir proof over a cached, verified rollout prefix.
//!
//! TDD shape only: the behavior lands in the fix commit that follows the tests.

use std::collections::HashMap;
use std::path::Path;

use gobby_ingress::adapters::codex::PendingShell;

use super::{CallInput, PendingSnapshot};

/// One answer of the matcher: the proof or the refusal, and whether a re-read may change it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Answer {
    pub(super) shell: PendingShell,
    pub(super) retryable: bool,
}

/// Verified rollout prefixes shared by every Codex delivery of this process.
#[derive(Default)]
pub struct ShellProofCache {}

impl ShellProofCache {
    /// Length of the prefix verified for `path`, without refreshing its recency.
    pub fn verified_len(&self, _path: &Path) -> Option<u64> {
        None
    }

    /// Records parsed into the entry for `path` since it was created.
    pub fn parsed_records(&self, _path: &Path) -> Option<u64> {
        None
    }
}

/// Match `command` against the pending calls of `chain`.
pub(super) fn match_pending(
    _chain: &PendingSnapshot,
    _calls: &HashMap<String, CallInput>,
    _command: &str,
) -> Answer {
    Answer {
        shell: PendingShell::Refused {
            reason: String::new(),
        },
        retryable: false,
    }
}
