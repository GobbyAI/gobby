use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Result, ensure};

use super::CaseKind;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Verdict {
    Match,
    Mismatch(Vec<String>),
    Unmeasured,
}

impl Verdict {
    pub(super) fn label(&self) -> &'static str {
        match self {
            Self::Match => "match",
            Self::Mismatch(_) => "mismatch",
            Self::Unmeasured => "unmeasured",
        }
    }
}

const ORDINARY_MATCHES: &[&str] = &[
    "claude-first-prompt-activates-deferred-session",
    "claude-session-end",
    "claude-setup",
    "claude-user-prompt-submit",
    "claude-user-prompt-expansion",
    "claude-stop",
    "claude-pre-tool-use",
    "claude-post-tool-use",
    "claude-post-tool-batch",
    "claude-pre-compact",
    "claude-subagent-start",
    "claude-subagent-stop",
    "claude-notification",
    "claude-message-display",
    "claude-directory-added",
    "claude-pre-model-switch",
    "claude-post-model-switch",
    "claude-permission-request",
    "claude-permission-denied",
    "claude-stop-failure",
    "claude-task-created",
    "claude-task-completed",
    "claude-teammate-idle",
    "claude-instructions-loaded",
    "claude-config-change",
    "claude-cwd-changed",
    "claude-file-changed",
    "claude-worktree-create",
    "claude-worktree-remove",
    "claude-elicitation",
    "claude-elicitation-result",
    "grok-post-compact",
    "codex-interrupt",
    "agy-post-invocation",
    "claude-post-tool-use-edit",
];

const BLOCK_METADATA: &[&str] = &[
    "response.metadata._first_hook_for_session",
    "response.metadata._normalized_tool_name",
    "response.metadata.external_id",
    "response.metadata.machine_id",
    "response.metadata.project_id",
    "response.metadata.session_id",
    "response.metadata.session_ref",
];

const START_METADATA: &[&str] = &[
    "response.metadata.is_pre_created",
    "response.metadata.terminal_gobby_session_id",
    "response.metadata.terminal_parent_create_time",
    "response.metadata.terminal_parent_name",
    "response.metadata.terminal_parent_pid",
];

// #27348 owns every ordinary difference pinned here.
const ORDINARY_DIFFERENCES: &[(&str, &[&str])] = &[
    (
        "claude-node-session-missing-row",
        &[
            "raised expected machine_ownership_mismatch, got HTTP 403 Forbidden code claimant_unverified (native session binding)",
        ],
    ),
    ("claude-blocking-webhook-denies-tool", BLOCK_METADATA),
    ("claude-rule-block-short-circuits-handler", BLOCK_METADATA),
    (
        "claude-session-start-system-message",
        &[
            "native_output.hookSpecificOutput.additionalContext",
            "response.metadata.is_pre_created",
            "response.metadata.terminal_gobby_session_id",
            "response.metadata.terminal_parent_create_time",
            "response.metadata.terminal_parent_name",
            "response.metadata.terminal_parent_pid",
        ],
    ),
    (
        "claude-session-start",
        &[
            "response.metadata.external_id",
            "response.metadata.machine_id",
            "response.metadata.project_id",
        ],
    ),
    ("claude-session-start-resumed", START_METADATA),
    (
        "claude-session-start-cleared",
        &[
            "native_output.hookSpecificOutput.additionalContext",
            "response.metadata.terminal_parent_create_time",
            "response.metadata.terminal_parent_name",
            "response.metadata.terminal_parent_pid",
        ],
    ),
    ("codex-session-start-compacted", START_METADATA),
];

const WITNESSED_FAULT_MATCHES: &[&str] = &[
    "failing-worktree-manager",
    "failing-progress-tracker",
    "failing-skill-manager",
    "failing-webhook-dispatcher",
];

const UNMEASURED_FAULTS: &[&str] = &[
    "failing-session-manager",
    "failing-workflow-handler",
    "failing-session-task-manager",
    "failing-task-manager",
    "failing-agent-run-manager",
    "failing-memory-manager",
    "failing-message-processor-resolver",
    "failing-session-coordinator",
    "failing-session-end-auto-link-worker",
    "failing-call-tool",
    "failing-workflow-config-resolver",
    "failing-get-machine-id",
    "failing-resolve-project-id",
    "failing-code-index-trigger",
    "failing-attention-metadata-store",
    "failing-terminal-manager",
    "failing-terminal-runtime-registry",
    "failing-broadcaster",
];

pub(super) fn expected_verdicts(kind: CaseKind) -> BTreeMap<String, Verdict> {
    match kind {
        CaseKind::Ordinary => ORDINARY_MATCHES
            .iter()
            .map(|id| (id.to_string(), Verdict::Match))
            .chain(ORDINARY_DIFFERENCES.iter().map(|(id, fields)| {
                (
                    id.to_string(),
                    Verdict::Mismatch(fields.iter().map(|field| field.to_string()).collect()),
                )
            }))
            .collect(),
        CaseKind::Failure => WITNESSED_FAULT_MATCHES
            .iter()
            .map(|id| (id.to_string(), Verdict::Match))
            .chain(
                UNMEASURED_FAULTS
                    .iter()
                    .map(|id| (id.to_string(), Verdict::Unmeasured)),
            )
            .collect(),
        CaseKind::Direct | CaseKind::Retired => BTreeMap::new(),
    }
}

pub(super) fn check_verdicts(
    expected: &BTreeMap<String, Verdict>,
    observed: &BTreeMap<String, Verdict>,
) -> Result<()> {
    let ids: BTreeSet<_> = expected.keys().chain(observed.keys()).collect();
    let changes: Vec<_> = ids
        .into_iter()
        .filter_map(|id| {
            let want = expected.get(id);
            let got = observed.get(id);
            (want != got).then(|| format!("{id}: expected {want:?}, observed {got:?}"))
        })
        .collect();
    ensure!(changes.is_empty(), "replay outcomes changed: {changes:?}");
    Ok(())
}
