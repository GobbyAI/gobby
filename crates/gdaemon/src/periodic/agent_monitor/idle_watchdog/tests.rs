use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use gobby_agents::host::{ComposerActivity, ComposerState};
use gobby_agents::runs::RunStatus;
use gobby_agents::watchdog_recovery::Failure;
use gobby_agents::watchdog_recovery::provider::Seat;
use gobby_sessions::tail_cursor::{WatchdogSnapshot, read_watchdog};
use gobby_sessions::transcripts::paths::TranscriptFolders;
use serde_json::{Value, json};
use tempfile::TempDir;

use super::*;

const STAMP: &str = "2026-12-30T07:00:00Z";
const SETTLE: Duration = Duration::from_millis(200);
static EMPTY: ComposerActivity = ComposerActivity {
    state: ComposerState::Empty,
    blocked_reason: None,
    open_turn_fingerprint: None,
};

fn timestamp() -> DateTime<Utc> {
    STAMP.parse().expect("fixture timestamp")
}

fn observation() -> ObservationSet<'static> {
    ObservationSet {
        enabled: true,
        coordination_wait: false,
        pane: Pane::Idle,
        interactive_idle_ttl_expired: false,
        recent: false,
        live_transcript: false,
        queued_prompt: false,
        idle_retry: IdleRetry::Due,
        completed: None,
        work_binding: Some(WorkBinding {
            run_task_id: None,
            claimed_tasks: &[],
            step: None,
        }),
        provider: ProviderObservation {
            seat: Seat::Spawned {
                status: RunStatus::Running,
            },
            source: "codex",
            transcript: Path::new("no-transcript.jsonl"),
            snapshot: None,
            pane_capacity: false,
            pane_active: false,
            parked: false,
            focused: false,
            live_turn: false,
            composer: Some(&EMPTY),
            stale: true,
            work_finished: false,
            now: timestamp() + TimeDelta::seconds(150),
            attempt_not_before: timestamp(),
            max_reprompt_attempts: 1,
            reasoning_settle: None,
        },
    }
}

async fn transcript(
    home: &TempDir,
    source: &str,
    relative: &str,
    records: &[Value],
) -> (PathBuf, WatchdogSnapshot) {
    let path = home.path().join(relative);
    tokio::fs::create_dir_all(path.parent().expect("fixture transcript folder"))
        .await
        .expect("create fixture transcript folder");
    let lines = records.iter().map(Value::to_string).collect::<Vec<_>>();
    tokio::fs::write(&path, format!("{}\n", lines.join("\n")))
        .await
        .expect("write fixture transcript");
    let folders = TranscriptFolders::new(home.path(), None);
    let snapshot = read_watchdog(&folders, source, &path)
        .await
        .expect("read fixture transcript through its provider reader");
    (path, snapshot)
}

async fn dispatched(state: &mut Watchdog, observed: ObservationSet<'_>) -> Option<Effect> {
    let mut effects = Vec::new();
    let outcome = state
        .check(observed, async |effect| {
            effects.push(effect);
            Applied::Acknowledged
        })
        .await;
    assert_eq!(effects.as_slice(), outcome.as_slice());
    outcome
}

#[tokio::test]
async fn idle_scan_preserves_python_gate_order_and_dispatches_the_selected_owner_only() {
    let home = TempDir::new().expect("fixture home");
    let (claude_path, claude_failure) = transcript(
        &home,
        "claude",
        ".claude/projects/project/session.jsonl",
        &[
            json!({"type": "user", "timestamp": STAMP,
                   "message": {"role": "user", "content": "continue"}}),
            json!({"type": "assistant", "timestamp": STAMP, "isApiErrorMessage": true,
                   "apiErrorStatus": 502, "message": {"role": "assistant",
                   "content": [{"type": "text", "text": "fixture diagnostic"}]}}),
            json!({"type": "system", "subtype": "turn_duration", "timestamp": STAMP,
                   "durationMs": 150, "messageCount": 2}),
        ],
    )
    .await;
    let (reasoning_path, reasoning) = transcript(
        &home,
        "codex",
        ".codex/sessions/rollout-reasoning.jsonl",
        &[json!({"type": "response_item", "timestamp": STAMP,
                 "payload": {"type": "reasoning", "role": "assistant"}})],
    )
    .await;

    for (label, observed, expected) in [
        (
            "disabled",
            ObservationSet {
                enabled: false,
                ..observation()
            },
            None,
        ),
        (
            "coordination wait",
            ObservationSet {
                coordination_wait: true,
                ..observation()
            },
            None,
        ),
        (
            "interactive without expired TTL",
            ObservationSet {
                provider: ProviderObservation {
                    seat: Seat::Interactive,
                    ..observation().provider
                },
                ..observation()
            },
            None,
        ),
        (
            "interactive with expired TTL",
            ObservationSet {
                interactive_idle_ttl_expired: true,
                provider: ProviderObservation {
                    seat: Seat::Interactive,
                    ..observation().provider
                },
                ..observation()
            },
            Some(Effect::IdleReprompt),
        ),
        (
            "unknown pane",
            ObservationSet {
                pane: Pane::Unknown,
                ..observation()
            },
            None,
        ),
        (
            "recent plain idle",
            ObservationSet {
                recent: true,
                ..observation()
            },
            None,
        ),
        (
            "parked plain idle",
            ObservationSet {
                provider: ProviderObservation {
                    parked: true,
                    ..observation().provider
                },
                ..observation()
            },
            None,
        ),
        (
            "turn in flight",
            ObservationSet {
                provider: ProviderObservation {
                    live_turn: true,
                    ..observation().provider
                },
                ..observation()
            },
            None,
        ),
        (
            "Grok transcript activity",
            ObservationSet {
                live_transcript: true,
                provider: ProviderObservation {
                    source: "grok",
                    ..observation().provider
                },
                ..observation()
            },
            None,
        ),
        (
            "queued prompt suppresses idle failure",
            ObservationSet {
                queued_prompt: true,
                idle_retry: IdleRetry::Exhausted,
                ..observation()
            },
            None,
        ),
        (
            "exhaustion without a queued prompt",
            ObservationSet {
                idle_retry: IdleRetry::Exhausted,
                ..observation()
            },
            Some(Effect::IdleExhausted),
        ),
        (
            "exhaustion completes finished work first",
            ObservationSet {
                idle_retry: IdleRetry::Exhausted,
                provider: ProviderObservation {
                    work_finished: true,
                    ..observation().provider
                },
                ..observation()
            },
            Some(Effect::IdleComplete),
        ),
        (
            "queued prompt does not suppress reprompt",
            ObservationSet {
                queued_prompt: true,
                ..observation()
            },
            Some(Effect::IdleReprompt),
        ),
        (
            "context full fails",
            ObservationSet {
                pane: Pane::ContextFull,
                ..observation()
            },
            Some(Effect::ContextFull),
        ),
        (
            "recent Claude still fails on a terminal error",
            ObservationSet {
                recent: true,
                provider: ProviderObservation {
                    source: "claude",
                    transcript: &claude_path,
                    snapshot: Some(&claude_failure),
                    stale: false,
                    ..observation().provider
                },
                ..observation()
            },
            Some(Effect::Provider(ProviderAction::FailProvider)),
        ),
        (
            "stale reasoning uses the settle path",
            ObservationSet {
                provider: ProviderObservation {
                    transcript: &reasoning_path,
                    snapshot: Some(&reasoning),
                    reasoning_settle: Some(SETTLE),
                    ..observation().provider
                },
                ..observation()
            },
            Some(Effect::Provider(ProviderAction::InterruptReasoning {
                settle: SETTLE,
            })),
        ),
    ] {
        assert_eq!(
            dispatched(&mut Watchdog::new(), observed).await,
            expected,
            "{label}"
        );
    }
}

#[tokio::test]
async fn failed_work_lookup_permits_neither_mcp_startup_failure_nor_completion() {
    let mut watchdog = Watchdog::new();
    let observed = || {
        let mut observed = completed_turn();
        observed.work_binding = None;
        let completed = observed.completed.as_mut().unwrap();
        completed.work_finished = true;
        completed.gobby_startup_failed = true;
        completed.successful_mcp_call = Some(false);
        observed
    };
    assert_eq!(
        dispatched(&mut watchdog, observed()).await,
        Some(Effect::CompletedTurn(Action::Reprompt))
    );
    let mut exhausted = observed();
    exhausted.completed.as_mut().unwrap().completion_line += 1;
    assert_eq!(
        dispatched(&mut watchdog, exhausted).await,
        Some(Effect::CompletedTurn(Action::Fail(Failure::Exhausted)))
    );
}

fn completed_turn() -> ObservationSet<'static> {
    let mut observed = observation();
    let now = observed.provider.now;
    observed.completed = Some(Observation {
        status: RunStatus::Running,
        parked: false,
        focused: false,
        live_turn: false,
        composer: Some(&EMPTY),
        remote: false,
        interactive_without_idle_ttl: false,
        transcript: "completed-fixture.jsonl",
        completion_line: 10,
        completed_at: timestamp(),
        workflow_fingerprint: Some("fixture-step"),
        work_finished: false,
        task_or_workflow_bound: true,
        requires_gobby_mcp: false,
        gobby_startup_failed: false,
        successful_mcp_call: None,
        now,
        awake_elapsed: Duration::from_secs(600),
        idle_timeout: Duration::from_secs(120),
        max_reprompt_attempts: 1,
    });
    observed
}

#[tokio::test]
async fn mcp_startup_failure_distinguishes_the_current_step_run_task_and_claims() {
    let task = Uuid::from_u128(10);
    let claimed = [task];
    let step = |current: &str| StoredStepPolicy {
        id: Uuid::from_u128(20),
        agent_name: "synthetic-watchdog".into(),
        updated_at: timestamp(),
        current_step: Some(current.into()),
        step_entered_at: Some(timestamp()),
        total_action_count: 1,
        variables: Default::default(),
        snapshot: json!({"steps": [
            {"name": "mcp", "allowed_tools": "all", "on_mcp_success": [
                {"server": "synthetic-mcp", "tool": "verify", "variable": "verified"}
            ]},
            {"name": "local", "exit_when": "variables.get('finished')"}
        ]}),
        installed: None,
        definition: None,
    };
    let mcp = step("mcp");
    let local = step("local");
    let startup_failure = Action::Fail(Failure::GobbyMcpStartup);
    for (name, step, run_task_id, expected) in [
        (
            "MCP step with run task",
            Some(&mcp),
            Some(task),
            startup_failure,
        ),
        (
            "local step without run task",
            Some(&local),
            None,
            Action::Reprompt,
        ),
        ("run task without step", None, Some(task), Action::Reprompt),
        ("session claim alone", None, None, startup_failure),
    ] {
        let mut observed: ObservationSet<'_> = completed_turn();
        let completed = observed.completed.as_mut().unwrap();
        completed.gobby_startup_failed = true;
        completed.successful_mcp_call = Some(false);
        observed.work_binding = Some(WorkBinding {
            run_task_id,
            claimed_tasks: &claimed,
            step,
        });
        assert_eq!(
            dispatched(&mut Watchdog::new(), observed).await,
            Some(Effect::CompletedTurn(expected)),
            "{name}"
        );
    }
}

#[tokio::test]
async fn exhausted_reprompts_treat_session_claims_as_bound_work() {
    let claim = [Uuid::from_u128(10)];
    for (claimed_tasks, expected) in [
        (&claim[..], Action::Fail(Failure::Exhausted)),
        (&[][..], Action::Complete),
    ] {
        let binding = Some(WorkBinding {
            run_task_id: None,
            claimed_tasks,
            step: None,
        });
        let mut watchdog = Watchdog::new();
        let mut initial: ObservationSet<'_> = completed_turn();
        initial.work_binding = binding;
        assert_eq!(
            dispatched(&mut watchdog, initial).await,
            Some(Effect::CompletedTurn(Action::Reprompt)),
            "the completed turn takes its one reprompt"
        );
        let mut observed: ObservationSet<'_> = completed_turn();
        observed.work_binding = binding;
        observed.completed.as_mut().unwrap().completion_line += 1;
        assert_eq!(
            dispatched(&mut watchdog, observed).await,
            Some(Effect::CompletedTurn(expected)),
            "exhaustion checks live claimed work"
        );
    }
}

#[tokio::test]
async fn disabled_scan_and_coordination_wait_discard_the_retry_budget() {
    let reprompt = Some(Effect::CompletedTurn(Action::Reprompt));
    for (label, interrupted) in [
        (
            "disabled",
            ObservationSet {
                enabled: false,
                ..completed_turn()
            },
        ),
        (
            "waiting",
            ObservationSet {
                coordination_wait: true,
                ..completed_turn()
            },
        ),
    ] {
        let mut watchdog = Watchdog::new();
        assert_eq!(
            dispatched(&mut watchdog, completed_turn()).await,
            reprompt,
            "{label}"
        );
        assert_eq!(
            dispatched(&mut watchdog, completed_turn()).await,
            None,
            "{label}"
        );
        assert_eq!(
            dispatched(&mut watchdog, interrupted).await,
            None,
            "{label}"
        );
        assert_eq!(
            dispatched(&mut watchdog, completed_turn()).await,
            reprompt,
            "{label}"
        );
    }
}

#[tokio::test]
async fn verified_quota_precedes_recent_and_parked_gates_and_prefers_finished_work() {
    let home = TempDir::new().expect("fixture home");
    let (path, quota) = transcript(
        &home,
        "codex",
        ".codex/sessions/rollout-quota.jsonl",
        &[
            json!({"type": "event_msg", "timestamp": STAMP,
                   "payload": {"type": "task_started"}}),
            json!({"type": "event_msg", "timestamp": STAMP,
                   "payload": {"type": "task_complete",
                               "error": {"codex_error_info": "usage_limit_exceeded"}}}),
        ],
    )
    .await;
    for (work_finished, expected) in [
        (false, ProviderAction::FailQuota),
        (true, ProviderAction::Complete),
    ] {
        let observed = ObservationSet {
            recent: true,
            coordination_wait: true,
            provider: ProviderObservation {
                transcript: &path,
                snapshot: Some(&quota),
                parked: true,
                stale: false,
                work_finished,
                ..observation().provider
            },
            ..observation()
        };
        assert_eq!(
            dispatched(&mut Watchdog::new(), observed).await,
            Some(Effect::Provider(expected)),
            "verified quota is considered before ordinary idle admission"
        );
    }
}
