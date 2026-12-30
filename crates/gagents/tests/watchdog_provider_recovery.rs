use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use gobby_agents::host::{ComposerActivity, ComposerState};
use gobby_agents::runs::RunStatus;
use gobby_agents::watchdog_recovery::Applied;
use gobby_agents::watchdog_recovery::provider::{
    ProviderAction as Action, ProviderObservation, ProviderRecovery, Seat,
};
use gobby_sessions::tail_cursor::{WatchdogSnapshot, read_watchdog};
use gobby_sessions::transcripts::paths::TranscriptFolders;
use serde_json::{Value, json};
use tempfile::TempDir;

const TIMESTAMP: &str = "2026-12-29T22:59:59Z";
const SETTLE: Duration = Duration::from_millis(200);
static EMPTY_COMPOSER: ComposerActivity = ComposerActivity {
    state: ComposerState::Empty,
    blocked_reason: None,
    open_turn_fingerprint: None,
};

fn timestamp() -> DateTime<Utc> {
    TIMESTAMP.parse().unwrap()
}

fn event(kind: &str, payload: Value) -> Value {
    let mut payload = payload;
    payload["type"] = kind.into();
    json!({"type": "event_msg", "timestamp": TIMESTAMP, "payload": payload})
}

fn item(kind: &str, role: &str) -> Value {
    json!({
        "type": "response_item",
        "timestamp": TIMESTAMP,
        "payload": {"type": kind, "role": role}
    })
}

fn capacity_turn() -> [Value; 3] {
    [
        event("task_started", json!({})),
        event(
            "error",
            json!({
                "message": "Selected model is at capacity. Please try a different model.",
                "codex_error_info": "server_overloaded"
            }),
        ),
        event("task_complete", json!({})),
    ]
}

fn followed_by_capacity_with(output: Value) -> Vec<Value> {
    let mut records = [capacity_turn(), capacity_turn()].concat();
    records.insert(4, output);
    records
}

fn codex_quota_turn() -> [Value; 2] {
    [
        event("task_started", json!({})),
        event(
            "task_complete",
            json!({"error": {"codex_error_info": "usage_limit_exceeded"}}),
        ),
    ]
}

struct Transcript {
    _home: TempDir,
    folders: TranscriptFolders,
    path: PathBuf,
    source: &'static str,
}

impl Transcript {
    fn new() -> Self {
        Self::for_source("codex", ".codex/sessions/rollout-fixture.jsonl")
    }

    fn for_source(source: &'static str, relative: &str) -> Self {
        let home = TempDir::new().unwrap();
        let path = home.path().join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        Self {
            folders: TranscriptFolders::new(home.path(), None),
            _home: home,
            path,
            source,
        }
    }

    async fn snapshot(&self, records: &[Value]) -> WatchdogSnapshot {
        let mut content = String::new();
        for record in records {
            content.push_str(&record.to_string());
            content.push('\n');
        }
        fs::write(&self.path, content).unwrap();
        read_watchdog(&self.folders, self.source, &self.path)
            .await
            .expect("read isolated transcript fixture")
    }
}

fn observation<'a>(path: &'a Path, snapshot: &'a WatchdogSnapshot) -> ProviderObservation<'a> {
    ProviderObservation {
        seat: Seat::Spawned {
            status: RunStatus::Running,
        },
        source: "codex",
        transcript: path,
        snapshot: Some(snapshot),
        pane_capacity: false,
        pane_active: false,
        parked: false,
        focused: false,
        live_turn: false,
        composer: Some(&EMPTY_COMPOSER),
        stale: false,
        work_finished: false,
        now: timestamp() + TimeDelta::seconds(1),
        attempt_not_before: timestamp() - TimeDelta::seconds(20),
        max_reprompt_attempts: 1,
        reasoning_settle: None,
    }
}

#[derive(Default)]
struct Effects {
    recovery: ProviderRecovery,
    actions: Vec<Action>,
}

impl Effects {
    async fn attempt(
        &mut self,
        observation: ProviderObservation<'_>,
        result: Applied,
    ) -> Option<Action> {
        self.recovery
            .recover(observation, async |action| {
                self.actions.push(action);
                result
            })
            .await
    }
}

#[tokio::test]
async fn capacity_requires_two_signals_and_an_eligible_seat() {
    let transcript = Transcript::new();
    let capacity = transcript.snapshot(&capacity_turn()).await;
    let quoted = transcript
        .snapshot(&[
            event("task_started", json!({})),
            event(
                "agent_message",
                json!({"message": "Selected model is at capacity. Please try a different model."}),
            ),
            event("task_complete", json!({})),
        ])
        .await;
    let draft = ComposerActivity {
        state: ComposerState::Draft,
        blocked_reason: None,
        open_turn_fingerprint: None,
    };
    let eligible = ProviderObservation {
        pane_capacity: true,
        ..observation(&transcript.path, &capacity)
    };
    let mut effects = Effects::default();
    for refused in [
        observation(&transcript.path, &capacity),
        ProviderObservation {
            snapshot: Some(&quoted),
            ..eligible
        },
        ProviderObservation {
            focused: true,
            ..eligible
        },
        ProviderObservation {
            live_turn: true,
            ..eligible
        },
        ProviderObservation {
            parked: true,
            ..eligible
        },
        ProviderObservation {
            composer: Some(&draft),
            ..eligible
        },
        ProviderObservation {
            seat: Seat::Spawned {
                status: RunStatus::Success,
            },
            ..eligible
        },
    ] {
        assert_eq!(effects.attempt(refused, Applied::Acknowledged).await, None);
        assert!(effects.actions.is_empty(), "refusal must request no write");
    }
    assert_eq!(
        effects.attempt(eligible, Applied::Acknowledged).await,
        Some(Action::RepromptCapacity),
        "verified capacity must retry even on a recent session"
    );
}

#[tokio::test]
async fn capacity_deduplicates_acknowledged_error_and_user_input_cannot_reset() {
    let transcript = Transcript::new();
    let first = transcript.snapshot(&capacity_turn()).await;
    let next = transcript
        .snapshot(&followed_by_capacity_with(item("message", "user")))
        .await;
    let initially = ProviderObservation {
        pane_capacity: true,
        ..observation(&transcript.path, &first)
    };
    let mut effects = Effects::default();
    effects.attempt(initially, Applied::Acknowledged).await;
    assert_eq!(
        effects.attempt(initially, Applied::Acknowledged).await,
        None
    );
    assert_eq!(
        effects
            .attempt(
                ProviderObservation {
                    snapshot: Some(&next),
                    ..initially
                },
                Applied::Acknowledged,
            )
            .await,
        Some(Action::FailCapacity),
        "user input must not reset the consumed capacity retry"
    );
    assert_eq!(
        effects.actions,
        [Action::RepromptCapacity, Action::FailCapacity]
    );
}

#[tokio::test]
async fn spawned_capacity_exhaustion_with_a_draft_or_unknown_composer_requests_only_finish() {
    let transcript = Transcript::new();
    let first = transcript.snapshot(&capacity_turn()).await;
    let next = transcript
        .snapshot(&followed_by_capacity_with(item("message", "user")))
        .await;
    let initially = ProviderObservation {
        pane_capacity: true,
        ..observation(&transcript.path, &first)
    };

    for state in [ComposerState::Draft, ComposerState::Unknown] {
        let composer = ComposerActivity {
            state,
            blocked_reason: None,
            open_turn_fingerprint: None,
        };
        let mut effects = Effects::default();
        assert_eq!(
            effects.attempt(initially, Applied::Acknowledged).await,
            Some(Action::RepromptCapacity)
        );
        let exhausted = ProviderObservation {
            snapshot: Some(&next),
            composer: Some(&composer),
            ..initially
        };
        assert_eq!(
            effects.attempt(exhausted, Applied::Acknowledged).await,
            Some(Action::FailCapacity),
            "exhaustion can finish without writing to the composer"
        );
        assert_eq!(
            effects.actions,
            [Action::RepromptCapacity, Action::FailCapacity]
        );
    }
}

#[tokio::test]
async fn capacity_model_output_resets_success_budget() {
    let transcript = Transcript::new();
    let first = transcript.snapshot(&capacity_turn()).await;
    let next = transcript
        .snapshot(&followed_by_capacity_with(item("message", "assistant")))
        .await;
    let initially = ProviderObservation {
        pane_capacity: true,
        ..observation(&transcript.path, &first)
    };
    let mut effects = Effects::default();
    effects.attempt(initially, Applied::Acknowledged).await;
    effects
        .attempt(
            ProviderObservation {
                snapshot: Some(&next),
                ..initially
            },
            Applied::Acknowledged,
        )
        .await;
    assert_eq!(
        effects.actions,
        [Action::RepromptCapacity, Action::RepromptCapacity],
        "new model output restores the retry budget"
    );
}

#[tokio::test]
async fn capacity_refusal_keeps_budget_but_delivery_failures_are_bounded() {
    let transcript = Transcript::new();
    let capacity = transcript.snapshot(&capacity_turn()).await;
    let observed = ProviderObservation {
        pane_capacity: true,
        ..observation(&transcript.path, &capacity)
    };
    let mut effects = Effects::default();
    assert_eq!(effects.attempt(observed, Applied::Refused).await, None);
    let mut delivery = Vec::new();
    let outcome = effects
        .recovery
        .recover(observed, async |action| {
            delivery.push(action);
            if action == Action::RepromptCapacity {
                Applied::Undelivered
            } else {
                Applied::Acknowledged
            }
        })
        .await;
    assert_eq!(
        outcome,
        Some(Action::FailCapacityDelivery),
        "exhausting the delivery budget must fail within the same check"
    );
    assert_eq!(effects.actions, [Action::RepromptCapacity]);
    assert_eq!(
        delivery,
        [Action::RepromptCapacity, Action::FailCapacityDelivery],
        "a prior refusal must leave room for a delivery attempt"
    );
}

#[tokio::test]
async fn standalone_capacity_preserves_draft_and_retry_on_a_refreshed_observation() {
    let transcript = Transcript::new();
    let capacity = transcript.snapshot(&capacity_turn()).await;
    let observed = ProviderObservation {
        seat: Seat::Interactive,
        pane_capacity: true,
        ..observation(&transcript.path, &capacity)
    };
    let draft = ComposerActivity {
        state: ComposerState::Draft,
        blocked_reason: None,
        open_turn_fingerprint: None,
    };
    let held = ComposerActivity {
        state: ComposerState::Held {
            text: "daemon continuation".into(),
            unsubmitted: true,
        },
        ..draft.clone()
    };
    let waiting = Action::WaitForInteractiveComposer {
        error_line: capacity.current_provider_error().unwrap().event.line,
    };
    let mut effects = Effects::default();
    assert_eq!(
        effects
            .attempt(
                ProviderObservation {
                    composer: Some(&draft),
                    ..observed
                },
                Applied::Acknowledged,
            )
            .await,
        Some(waiting)
    );
    assert_eq!(effects.actions, [waiting], "a draft must receive no write");
    assert_eq!(effects.attempt(observed, Applied::Refused).await, None);
    assert_eq!(
        effects
            .attempt(
                ProviderObservation {
                    composer: Some(&held),
                    ..observed
                },
                Applied::Acknowledged,
            )
            .await,
        Some(Action::RepromptCapacity),
        "a refused recheck must leave interactive capacity eligible to retry"
    );
    assert_eq!(
        effects.actions,
        [waiting, Action::RepromptCapacity, Action::RepromptCapacity]
    );
}

#[tokio::test]
async fn standalone_capacity_exhaustion_blocks_without_ending_a_run() {
    let transcript = Transcript::new();
    let capacity = transcript.snapshot(&capacity_turn()).await;
    let next = transcript
        .snapshot(&[capacity_turn(), capacity_turn()].concat())
        .await;
    let observed = ProviderObservation {
        seat: Seat::Interactive,
        pane_capacity: true,
        ..observation(&transcript.path, &capacity)
    };
    let mut effects = Effects::default();
    effects.attempt(observed, Applied::Acknowledged).await;
    assert_eq!(
        effects
            .attempt(
                ProviderObservation {
                    snapshot: Some(&next),
                    ..observed
                },
                Applied::Acknowledged,
            )
            .await,
        Some(Action::BlockInteractiveCapacity),
        "standalone exhaustion must request generation-fenced attention"
    );
    assert_eq!(
        effects.actions,
        [Action::RepromptCapacity, Action::BlockInteractiveCapacity]
    );

    let latest = transcript
        .snapshot(&followed_by_capacity_with(item("message", "assistant")))
        .await;
    let mut delivery = Effects::default();
    let observed = ProviderObservation {
        max_reprompt_attempts: 2,
        ..observed
    };
    assert_eq!(delivery.attempt(observed, Applied::Undelivered).await, None);
    let resumed = ProviderObservation {
        snapshot: Some(&latest),
        ..observed
    };
    assert_eq!(delivery.attempt(resumed, Applied::Undelivered).await, None);
    let outcome = delivery
        .recovery
        .recover(resumed, async |action| {
            delivery.actions.push(action);
            if action == Action::RepromptCapacity {
                Applied::Undelivered
            } else {
                Applied::Acknowledged
            }
        })
        .await;
    assert_eq!(outcome, Some(Action::BlockInteractiveCapacity));
}

#[tokio::test]
async fn only_stale_codex_reasoning_interrupts_with_the_configured_settle() {
    let transcript = Transcript::new();
    let reasoning = transcript.snapshot(&[item("reasoning", "assistant")]).await;
    let eligible = ProviderObservation {
        stale: true,
        reasoning_settle: Some(SETTLE),
        ..observation(&transcript.path, &reasoning)
    };
    let mut effects = Effects::default();
    for refused in [
        ProviderObservation {
            stale: false,
            ..eligible
        },
        ProviderObservation {
            reasoning_settle: None,
            ..eligible
        },
        ProviderObservation {
            source: "claude",
            ..eligible
        },
        ProviderObservation {
            live_turn: true,
            ..eligible
        },
    ] {
        assert_eq!(effects.attempt(refused, Applied::Acknowledged).await, None);
        assert!(
            effects.actions.is_empty(),
            "refusal must request no interrupt"
        );
    }
    assert_eq!(effects.attempt(eligible, Applied::Undelivered).await, None);
    assert_eq!(
        effects.attempt(eligible, Applied::Acknowledged).await,
        Some(Action::InterruptReasoning { settle: SETTLE }),
        "only acknowledged reasoning interruption counts as recovery"
    );
}

#[tokio::test]
async fn quota_uses_a_fresh_completed_error_from_this_attempt() {
    let transcript = Transcript::new();
    let quota = transcript.snapshot(&codex_quota_turn()).await;
    let verified = observation(&transcript.path, &quota);
    let mut effects = Effects::default();
    for refused in [
        ProviderObservation {
            snapshot: None,
            ..verified
        },
        ProviderObservation {
            attempt_not_before: timestamp() + TimeDelta::milliseconds(1),
            ..verified
        },
        ProviderObservation {
            now: timestamp() + TimeDelta::days(1),
            ..verified
        },
        ProviderObservation {
            pane_active: true,
            ..verified
        },
    ] {
        assert_eq!(effects.attempt(refused, Applied::Acknowledged).await, None);
        assert!(
            effects.actions.is_empty(),
            "unverified quota must request no effect"
        );
    }
    assert_eq!(
        effects.attempt(verified, Applied::Acknowledged).await,
        Some(Action::FailQuota),
        "verified quota must fail a current run without an idle delay"
    );
}

#[tokio::test]
async fn quota_rejects_future_evidence_and_expires_after_900_seconds() {
    let transcript = Transcript::new();
    let quota = transcript.snapshot(&codex_quota_turn()).await;
    let observed = observation(&transcript.path, &quota);

    for now in [
        timestamp() - TimeDelta::milliseconds(1),
        timestamp() + TimeDelta::seconds(900) + TimeDelta::milliseconds(1),
    ] {
        let mut effects = Effects::default();
        let observation = ProviderObservation { now, ..observed };
        assert_eq!(
            effects.attempt(observation, Applied::Acknowledged).await,
            None
        );
        assert!(
            effects.actions.is_empty(),
            "refused quota must have no effect"
        );
    }

    let mut effects = Effects::default();
    let at_limit = ProviderObservation {
        now: timestamp() + TimeDelta::seconds(900),
        ..observed
    };
    assert_eq!(
        effects.attempt(at_limit, Applied::Acknowledged).await,
        Some(Action::FailQuota),
        "quota at the freshness limit is still actionable"
    );
}

#[tokio::test]
async fn terminal_provider_error_completes_finished_work_and_fails_unfinished_work() {
    let transcript = Transcript::for_source("claude", ".claude/projects/project/session.jsonl");
    let terminal = transcript
        .snapshot(&[
            json!({"type": "user", "timestamp": TIMESTAMP,
                   "message": {"role": "user", "content": "continue"}}),
            json!({"type": "assistant", "timestamp": TIMESTAMP, "isApiErrorMessage": true,
                   "apiErrorStatus": 502, "message": {"role": "assistant",
                   "content": [{"type": "text", "text": "fixture diagnostic"}]}}),
            json!({"type": "system", "subtype": "turn_duration", "timestamp": TIMESTAMP,
                   "durationMs": 150, "messageCount": 2}),
        ])
        .await;
    let observed = ProviderObservation {
        source: "claude",
        ..observation(&transcript.path, &terminal)
    };
    let mut finished = Effects::default();
    let mut unfinished = Effects::default();
    finished
        .attempt(
            ProviderObservation {
                work_finished: true,
                ..observed
            },
            Applied::Acknowledged,
        )
        .await;
    unfinished.attempt(observed, Applied::Acknowledged).await;
    assert_eq!(
        (finished.actions, unfinished.actions),
        (vec![Action::Complete], vec![Action::FailProvider]),
        "finished work takes precedence over a hard provider error"
    );
    let codex = Transcript::new();
    let quota = codex.snapshot(&codex_quota_turn()).await;
    let mut finished = Effects::default();
    assert_eq!(
        finished
            .attempt(
                ProviderObservation {
                    work_finished: true,
                    ..observation(&codex.path, &quota)
                },
                Applied::Acknowledged,
            )
            .await,
        Some(Action::Complete),
        "finished work takes precedence over verified quota exhaustion"
    );
}
