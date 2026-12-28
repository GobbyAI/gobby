//! The static group and segment table: every recurring Python job, as the loop list names it.
//!
//! Each row is one Python loop iteration. Fixed first-run offsets are recorded in the table
//! for native scheduling. Worker admission takes its first runs from `periodic.schedule`.

use std::time::Duration;

use gobby_core::family::ConfigEpoch;
use gobby_core::recovery_step::RecoverySlot as S;

use crate::periodic::natives::DEFINITION_PURGE;
use crate::periodic::registry::{Cadence, GroupOrigin, GroupSpec, SegmentSpec};
use crate::periodic::sweep::sweep_group;

/// One segment of a row: a run of Python steps, or one native step with its skip rule and
/// error scope.
enum Seg {
    Python(&'static [&'static str]),
    Native(&'static str, bool, &'static str),
}

/// One row of the table: group, first run ms, next ms, iteration timeout ms, slots, node
/// slots, hub only, segments.
#[derive(Clone, Copy)]
struct Row(
    &'static str,
    u64,
    u64,
    Option<u64>,
    &'static [S],
    Option<&'static [S]>,
    bool,
    &'static [Seg],
);

const DAY: u64 = 86_400_000;
const HOUR: u64 = 3_600_000;
const MINUTE: u64 = 60_000;

/// The configuration consumed by a group's native schedule.
#[derive(Default)]
pub(super) struct NativeScheduleRule {
    pub(super) enabled_key: Option<&'static str>,
    pub(super) first_run_from_interval: bool,
    pub(super) initial_delay_key: Option<&'static str>,
    interval: Option<(&'static str, u64)>,
}

impl NativeScheduleRule {
    pub(super) fn interval(&self, epoch: &ConfigEpoch) -> Option<Duration> {
        let (key, unit_ms) = self.interval?;
        let count = epoch
            .active_values
            .get(key)?
            .as_u64()
            .filter(|count| *count > 0)?;
        count.checked_mul(unit_ms).map(Duration::from_millis)
    }
}

pub(super) fn native_schedule_rule(group: &str) -> NativeScheduleRule {
    let mut rule = NativeScheduleRule::default();
    match group {
        "session-expire" => {
            rule.interval = Some(("session_lifecycle.expire_check_interval_minutes", MINUTE));
        }
        "session-kg" => {
            rule.interval = Some(("knowledge_graph_queue.interval_minutes", MINUTE));
        }
        "system-automation" => {
            rule.interval = Some(("system_loops.automation.interval_seconds", 1_000));
        }
        "code-index-maintenance" => {
            rule.interval = Some(("code_index.maintenance_interval_seconds", 1_000));
            rule.enabled_key = Some("code_index.enabled");
            rule.first_run_from_interval = true;
        }
        "provider-capability-refresh" => {
            rule.enabled_key = Some("provider_capabilities.refresh_enabled");
        }
        "remote-run-reconcile" => {
            rule.initial_delay_key = Some("node_reports.reconcile_initial_delay_seconds");
            rule.interval = Some(("node_reports.reconcile_interval_seconds", 1_000));
        }
        _ => {}
    }
    rule
}

/// Every op group after the native test-schema sweep, in loop-list order.
#[rustfmt::skip]
static ROWS: &[Row] = &[
    Row("metrics-cleanup", 24_000, DAY, None, &[], None, true, &[Seg::Python(&["tool-metrics-cleanup"])]),
    Row("tool-result-cleanup", 18_000, DAY, None, &[], None, true, &[Seg::Python(&["tool-result-cleanup"])]),
    Row("workflow-audit-cleanup", 0, DAY, None, &[], None, true, &[Seg::Python(&["workflow-audit-retention"])]),
    Row("metrics-archive", 165_000, DAY, None, &[], None, true, &[Seg::Python(&["metrics-archive"])]),
    Row("span-cleanup", 0, DAY, None, &[], None, true, &[Seg::Python(&["span-cleanup"])]),
    Row("unmodeled-observation-cleanup", 0, DAY, None, &[], None, true, &[Seg::Python(&["unmodeled-observation-cleanup"])]),
    Row("loop-progress-cleanup", 0, DAY, None, &[], None, true, &[Seg::Python(&["loop-progress-cleanup"])]),
    Row("memory-reconcile", 221_000, DAY, None, &[], None, true, &[Seg::Python(&["memory-reconcile"])]),
    Row("skill-retention-purge", 71_000, DAY, None, &[], None, true, &[Seg::Python(&["skill-retention-purge"])]),
    Row("chat-attachment-cleanup", 0, HOUR, None, &[], None, true, &[Seg::Python(&["chat-attachment-sweep"])]),
    Row("metric-snapshot", 0, MINUTE, None, &[], None, true, &[Seg::Python(&["metric-snapshot"])]),
    Row("resource-monitor", 0, 5 * MINUTE, None, &[], None, false, &[Seg::Python(&["resource-monitor"])]),
    Row("approval-timeout-expiry", MINUTE, MINUTE, None, &[S::PipelineRecovery], None, true, &[Seg::Python(&["approval-timeout-expiry"])]),
    Row("hook-inbox-drain", 0, MINUTE, None, &[], None, false, &[Seg::Python(&["hook-inbox-drain", "hook-inbox-prune"])]),
    Row("hook-quarantine-retention", 0, HOUR, None, &[], None, false, &[Seg::Python(&["hook-quarantine-retention"])]),
    Row("hook-receipt-retention", 0, HOUR, None, &[], None, true, &[Seg::Python(&["hook-receipt-retention"])]),
    Row("zombie-message-cleanup", 0, 6 * HOUR, None, &[], None, true, &[Seg::Python(&["zombie-message-cleanup"])]),
    Row("comms-message-cleanup", 194_000, DAY, None, &[], None, true, &[Seg::Python(&[
        "comms-messages", "comms-message-attachment-files", "delivered-mailbox-retention",
        "comms-old-attachments",
    ])]),
    Row("expired-isolation-cleanup", HOUR, HOUR, None, &[], None, false, &[Seg::Python(&[
        "expired-worktrees", "expired-clones", "remote-workspace-expiry",
        "missing-isolation-records", "isolation-registry-reconcile",
    ])]),
    Row("session-expire", 0, HOUR, None, &[S::CoreServices], Some(&[S::NodeMachineLocalLifecycle]), false, &[
        Seg::Python(&[
            "idle-inactive-sessions", "expire-orphaned-handoffs", "compact-workflow-prune",
            "expired-session-state", "expire-stale-sessions", "retire-hook-effects",
            "prune-startup-marks", "prune-thread-hosts", "expire-empty-sessions", "prune-empty-sessions",
        ]),
        Seg::Native(DEFINITION_PURGE, false, "definition-purge"),
        Seg::Python(&["dream-hidden-purge", "dream-run-history-prune", "prompt-file-cleanup"]),
    ]),
    Row("session-process", 0, 5 * MINUTE, None, &[S::CoreServices], Some(&[S::NodeMachineLocalLifecycle]), false, &[Seg::Python(&["transcript-processing"])]),
    Row("session-kg", 0, 30 * MINUTE, None, &[S::CoreServices], None, true, &[Seg::Python(&["graph-queue"])]),
    Row("agent-monitor", 5_000, 30_000, None, &[S::AgentLifecycleMonitor], None, false, &[
        Seg::Native("credential-rotation", true, "reconcile-callback"),
        Seg::Native("reconciliation-pending-reclassify", true, "reconcile-callback"),
        Seg::Python(&[
            "parked-non-task-resume", "reconcile-pending-terminations",
            "reap-stale-pending", "trust-prompts", "loop-prompts", "approval-prompts",
            "queued-continuation-prompts", "periodic-enters", "attention-agents",
            "unhealthy-agents", "daemon-stop-orphans", "terminal-run-sessions",
            "initialization-timeout", "idle-agents", "provider-stalls", "completed-task-agents",
            "autonomous-stuck-agents", "dispatch-mutex-refresh", "acknowledged-stale-sweep",
        ]),
    ]),
    Row("cron-tick", 0, MINUTE, None, &[S::CronScheduler], None, true, &[Seg::Python(&["check-due-jobs"])]),
    Row("cron-cleanup", 6 * HOUR, 6 * HOUR, None, &[S::CronScheduler], None, true, &[Seg::Python(&["run-history-cleanup"])]),
    Row("system-automation", 0, MINUTE, Some(120_000), &[S::SystemAutomationStart, S::PipelineRecovery], None, true, &[Seg::Python(&["stale-claim-sweep", "pipeline-maintenance"])]),
    Row("model-metadata-refresh", 0, DAY, None, &[], None, true, &[Seg::Python(&["fetch-models", "replace-model-metadata", "coverage-audit"])]),
    Row("provider-capability-refresh", 0, DAY, None, &[], None, true, &[Seg::Python(&["provider-capability-refresh"])]),
    Row("mcp-oauth-keepalive", 0, MINUTE, None, &[], None, false, &[Seg::Python(&["oauth-keepalive"])]),
    Row("code-index-maintenance", HOUR, HOUR, None, &[], None, true, &[Seg::Python(&["code-index-maintenance"])]),
    Row("service-health", 0, MINUTE, None, &[], None, true, &[Seg::Python(&["graph-ping"])]),
];

impl Row {
    fn spec(&self) -> GroupSpec {
        let Self(group, first_run_ms, next_ms, timeout_ms, slots, node_slots, hub_only, segments) =
            *self;
        GroupSpec {
            group: group.to_owned(),
            origin: GroupOrigin::WorkerRow,
            segments: segments
                .iter()
                .map(|segment| match segment {
                    Seg::Python(steps) => SegmentSpec::Python {
                        steps: steps.iter().map(|step| (*step).to_owned()).collect(),
                    },
                    Seg::Native(step, skip_rest_on_error, error_scope) => SegmentSpec::Native {
                        step: (*step).to_owned(),
                        skip_rest_on_error: *skip_rest_on_error,
                        error_scope: (*error_scope).to_owned(),
                    },
                })
                .collect(),
            slots: slots.to_vec(),
            node_slots: node_slots.map(<[S]>::to_vec),
            hub_only,
            iteration_timeout: timeout_ms.map(Duration::from_millis),
            cadence: Cadence {
                first_run: Duration::from_millis(first_run_ms),
                next: Duration::from_millis(next_ms),
            },
        }
    }
}

/// The skip rule and error scope of the Python steps whose rule is not `(false, "pass")`,
/// as the loop list gives them: (group, step, skip rest on error, error scope). A `None`
/// step sets the group's default, and a named step overrides it. A native registration
/// that replaces a Python step keeps its rule.
static RULES: &[(&str, Option<&str>, bool, &str)] = &[
    ("hook-inbox-drain", None, true, "pass"),
    ("comms-message-cleanup", None, true, "pass"),
    ("expired-isolation-cleanup", None, true, "pass"),
    ("session-expire", None, true, "expire-pass"),
    (
        "session-expire",
        Some("retire-hook-effects"),
        false,
        "expire-pass",
    ),
    (
        "session-expire",
        Some("dream-hidden-purge"),
        false,
        "dream-purge",
    ),
    (
        "session-expire",
        Some("dream-run-history-prune"),
        false,
        "dream-purge",
    ),
    (
        "session-expire",
        Some("prompt-file-cleanup"),
        false,
        "prompt-files",
    ),
    ("agent-monitor", None, true, "monitor-pass"),
    (
        "agent-monitor",
        Some("parked-non-task-resume"),
        false,
        "resume-callback",
    ),
    (
        "agent-monitor",
        Some("acknowledged-stale-sweep"),
        false,
        "monitor-pass",
    ),
    ("system-automation", None, true, "tick"),
    ("model-metadata-refresh", None, true, "pass"),
    (
        "model-metadata-refresh",
        Some("coverage-audit"),
        false,
        "pass",
    ),
];

/// The skip rule and error scope of the Python step `step` of `group`.
pub(crate) fn python_rule(group: &str, step: &str) -> (bool, &'static str) {
    let rule = |wanted: Option<&str>| {
        RULES
            .iter()
            .find(|(name, named, ..)| *name == group && *named == wanted)
            .map(|&(.., skip_rest_on_error, error_scope)| (skip_rest_on_error, error_scope))
    };
    rule(Some(step))
        .or_else(|| rule(None))
        .unwrap_or((false, "pass"))
}

/// Whether the native step `step` of `group`, in `error_scope`, still runs after a Python
/// segment of the group ended with `skip_rest`: only when no Python step of the group shares
/// its scope, neither the rule it keeps for `step` nor any rule the loop list gives the group.
pub(crate) fn outlasts_python_skip(group: &str, step: &str, error_scope: &str) -> bool {
    error_scope != python_rule(group, step).1
        && !RULES
            .iter()
            .any(|&(name, _, _, scope)| name == group && scope == error_scope)
}

/// The lease's group table: the native test-schema sweep, then every op group.
pub fn groups() -> Vec<GroupSpec> {
    std::iter::once(sweep_group())
        .chain(ROWS.iter().map(Row::spec))
        .collect()
}

#[cfg(test)]
#[path = "steps/tests.rs"]
mod tests;
