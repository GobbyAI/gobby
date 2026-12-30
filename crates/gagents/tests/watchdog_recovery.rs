use std::future::ready;
use std::time::Duration;

use chrono::{TimeDelta, TimeZone, Utc};
use gobby_agents::host::{ComposerActivity, ComposerState};
use gobby_agents::runs::RunStatus;
use gobby_agents::watchdog_recovery::{
    Action, Applied, CompletedTurnRecovery, Failure, Observation,
};

fn observation() -> Observation<'static> {
    let now = Utc.timestamp_opt(1_800_000_000, 0).single().unwrap();
    Observation {
        status: RunStatus::Running,
        parked: false,
        focused: false,
        live_turn: false,
        composer: None,
        remote: false,
        interactive_without_idle_ttl: false,
        transcript: "synthetic.jsonl",
        completion_line: 10,
        completed_at: now - TimeDelta::minutes(10),
        workflow_fingerprint: Some("step-a"),
        work_finished: false,
        task_or_workflow_bound: true,
        requires_gobby_mcp: false,
        gobby_startup_failed: false,
        successful_mcp_call: None,
        now,
        awake_elapsed: Duration::from_secs(600),
        idle_timeout: Duration::from_secs(120),
        max_reprompt_attempts: 1,
    }
}

#[derive(Default)]
struct Fixture {
    recovery: CompletedTurnRecovery,
    effects: Vec<Action>,
}

impl Fixture {
    async fn attempt(&mut self, observation: Observation<'_>, result: Applied) -> Option<Action> {
        self.recovery
            .recover(observation, |action| {
                self.effects.push(action);
                ready(result)
            })
            .await
    }
}

#[tokio::test]
async fn test_completed_turn_recovery() {
    for (fingerprint, expected) in [
        (Some("step-a"), Action::Fail(Failure::Exhausted)),
        (Some("step-b"), Action::Reprompt),
        (None, Action::Fail(Failure::Exhausted)),
    ] {
        let mut fixture = Fixture::default();
        let initial = observation();
        assert_eq!(
            fixture.attempt(initial, Applied::Acknowledged).await,
            Some(Action::Reprompt),
            "eligible completed turn must write one reprompt"
        );
        let later_completion = Observation {
            completion_line: 12,
            completed_at: observation().completed_at + TimeDelta::seconds(1),
            workflow_fingerprint: fingerprint,
            ..observation()
        };
        assert_eq!(
            fixture
                .attempt(later_completion, Applied::Acknowledged)
                .await,
            Some(expected),
            "only confirmed workflow progress resets the budget: {fingerprint:?}"
        );
        assert_eq!(fixture.effects, [Action::Reprompt, expected]);
    }
}

#[tokio::test]
async fn test_idle_reprompt_delivery_budget() {
    let mut fixture = Fixture::default();
    assert_eq!(fixture.attempt(observation(), Applied::Refused).await, None);
    let elapsed = Observation {
        awake_elapsed: Duration::from_secs(900),
        max_reprompt_attempts: 2,
        ..observation()
    };
    assert_eq!(fixture.attempt(elapsed, Applied::Undelivered).await, None);
    let retry = Observation {
        awake_elapsed: Duration::from_secs(1_200),
        max_reprompt_attempts: 2,
        ..observation()
    };
    assert_eq!(
        fixture.attempt(retry, Applied::Acknowledged).await,
        Some(Action::Reprompt),
        "refusal and undelivered write set neither the completed-turn budget nor its deadline"
    );
    let first_miss = Observation {
        completion_line: 11,
        awake_elapsed: Duration::from_secs(1_201),
        max_reprompt_attempts: 2,
        ..observation()
    };
    assert_eq!(
        fixture.attempt(first_miss, Applied::Undelivered).await,
        None
    );
    assert_eq!(fixture.effects, [Action::Reprompt; 4]);

    let second_miss = Observation {
        completion_line: 11,
        awake_elapsed: Duration::from_secs(1_202),
        max_reprompt_attempts: 2,
        ..observation()
    };
    let mut final_effects = Vec::new();
    assert_eq!(
        fixture
            .recovery
            .recover(second_miss, |action| {
                final_effects.push(action);
                ready(if action == Action::Reprompt {
                    Applied::Undelivered
                } else {
                    Applied::Acknowledged
                })
            })
            .await,
        Some(Action::Fail(Failure::UndeliverableReprompt)),
        "only consecutive undelivered writes spend the delivery budget"
    );
    assert_eq!(
        final_effects,
        [
            Action::Reprompt,
            Action::Fail(Failure::UndeliverableReprompt)
        ]
    );
}

#[tokio::test]
async fn test_completed_turn_mcp_gate() {
    let startup_failure = Observation {
        requires_gobby_mcp: true,
        gobby_startup_failed: true,
        successful_mcp_call: Some(false),
        ..observation()
    };
    let mut fixture = Fixture::default();
    assert_eq!(
        fixture
            .attempt(startup_failure, Applied::Acknowledged)
            .await,
        Some(Action::Fail(Failure::GobbyMcpStartup)),
        "confirmed failed Gobby startup with no successful MCP call must fail before reprompt"
    );
    assert_eq!(fixture.effects, [Action::Fail(Failure::GobbyMcpStartup)]);
    let mut fixture = Fixture::default();
    let no_startup_failure = Observation {
        requires_gobby_mcp: true,
        successful_mcp_call: Some(false),
        ..observation()
    };
    assert_eq!(
        fixture
            .attempt(no_startup_failure, Applied::Acknowledged)
            .await,
        Some(Action::Reprompt)
    );
    let mut fixture = Fixture::default();
    let unavailable_lookup = Observation {
        workflow_fingerprint: None,
        requires_gobby_mcp: true,
        gobby_startup_failed: true,
        successful_mcp_call: Some(false),
        ..observation()
    };
    assert_eq!(
        fixture
            .attempt(unavailable_lookup, Applied::Acknowledged)
            .await,
        Some(Action::Reprompt)
    );
    assert_eq!(fixture.effects, [Action::Reprompt]);
}

#[tokio::test]
async fn test_completed_turn_unresponsive() {
    let mut fixture = Fixture::default();
    fixture.attempt(observation(), Applied::Acknowledged).await;
    let initial = observation();
    let after_sleep = Observation {
        now: initial.now + TimeDelta::hours(2),
        awake_elapsed: initial.awake_elapsed,
        ..observation()
    };
    assert_eq!(
        fixture.attempt(after_sleep, Applied::Acknowledged).await,
        None
    );
    let within_deadline = Observation {
        now: initial.now + TimeDelta::hours(2) + TimeDelta::seconds(119),
        awake_elapsed: initial.awake_elapsed + Duration::from_secs(119),
        ..observation()
    };
    assert_eq!(
        fixture
            .attempt(within_deadline, Applied::Acknowledged)
            .await,
        None
    );
    let past_deadline = Observation {
        now: initial.now + TimeDelta::hours(2) + TimeDelta::seconds(121),
        awake_elapsed: initial.awake_elapsed + Duration::from_secs(121),
        ..observation()
    };
    assert_eq!(
        fixture.attempt(past_deadline, Applied::Acknowledged).await,
        Some(Action::Fail(Failure::UnansweredReprompt)),
        "unchanged turn past the reprompt deadline must fail once"
    );
    assert_eq!(
        fixture.effects,
        [Action::Reprompt, Action::Fail(Failure::UnansweredReprompt)]
    );
}

#[tokio::test]
async fn test_composer_gate() {
    let mut fixture = Fixture::default();
    for state in [ComposerState::Draft, ComposerState::Unknown] {
        let composer = ComposerActivity {
            state,
            blocked_reason: None,
            open_turn_fingerprint: None,
        };
        let blocked = Observation {
            composer: Some(&composer),
            ..observation()
        };
        assert_eq!(fixture.attempt(blocked, Applied::Acknowledged).await, None);
    }
    assert!(
        fixture.effects.is_empty(),
        "a refused composer must invoke no effect"
    );
    let empty = ComposerActivity {
        state: ComposerState::Empty,
        blocked_reason: None,
        open_turn_fingerprint: None,
    };
    let eligible = Observation {
        composer: Some(&empty),
        ..observation()
    };
    assert_eq!(
        fixture.attempt(eligible, Applied::Acknowledged).await,
        Some(Action::Reprompt),
        "an empty composer must remain eligible"
    );
    assert_eq!(fixture.effects, [Action::Reprompt]);
}

#[tokio::test]
async fn test_idle_handback_completion() {
    let mut fixture = Fixture::default();
    let finished = Observation {
        work_finished: true,
        requires_gobby_mcp: true,
        gobby_startup_failed: true,
        successful_mcp_call: Some(false),
        ..observation()
    };
    assert_eq!(
        fixture.attempt(finished, Applied::Acknowledged).await,
        Some(Action::Complete),
        "authoritative finished work must complete before MCP failure or reprompt"
    );
    assert_eq!(fixture.effects, [Action::Complete]);
}

#[tokio::test]
async fn test_idle_unbound_completion() {
    let mut fixture = Fixture::default();
    let unbound = Observation {
        task_or_workflow_bound: false,
        ..observation()
    };
    fixture.attempt(unbound, Applied::Acknowledged).await;
    let exhausted = Observation {
        task_or_workflow_bound: false,
        completion_line: 11,
        ..observation()
    };
    assert_eq!(
        fixture.attempt(exhausted, Applied::Acknowledged).await,
        Some(Action::Complete),
        "unbound healthy work must complete on budget exhaustion"
    );
    assert_eq!(fixture.effects, [Action::Reprompt, Action::Complete]);
}

#[tokio::test]
async fn test_idle_unbound_lookup_failure_preserves_budget_without_completing() {
    let mut fixture = Fixture::default();
    let unbound = Observation {
        task_or_workflow_bound: false,
        ..observation()
    };
    fixture.attempt(unbound, Applied::Acknowledged).await;
    let exhausted = Observation {
        task_or_workflow_bound: false,
        workflow_fingerprint: None,
        completion_line: 11,
        ..observation()
    };
    assert_eq!(
        fixture.attempt(exhausted, Applied::Acknowledged).await,
        Some(Action::Fail(Failure::Exhausted)),
        "lookup failure cannot establish that an exhausted run is unbound"
    );
    assert_eq!(
        fixture.effects,
        [Action::Reprompt, Action::Fail(Failure::Exhausted)]
    );
}

#[tokio::test]
async fn test_parked_and_in_flight() {
    let mut fixture = Fixture::default();
    for refusing in [
        Observation {
            parked: true,
            ..observation()
        },
        Observation {
            focused: true,
            ..observation()
        },
        Observation {
            live_turn: true,
            ..observation()
        },
        Observation {
            status: RunStatus::Success,
            ..observation()
        },
        Observation {
            interactive_without_idle_ttl: true,
            ..observation()
        },
    ] {
        assert_eq!(fixture.attempt(refusing, Applied::Acknowledged).await, None);
        assert!(
            fixture.effects.is_empty(),
            "refusal must invoke no write or terminal effect"
        );
    }
    assert_eq!(
        fixture.attempt(observation(), Applied::Acknowledged).await,
        Some(Action::Reprompt),
        "recovery must resume once the run is eligible"
    );
    assert_eq!(fixture.effects, [Action::Reprompt]);
}
