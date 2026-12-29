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
        latest_model_output_line: Some(9),
        workflow_fingerprint: "step-a",
        work_finished: false,
        task_or_workflow_bound: true,
        requires_gobby_mcp: false,
        gobby_startup_failed: false,
        successful_mcp_call: None,
        now,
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
    let mut fixture = Fixture::default();
    assert_eq!(
        fixture.attempt(observation(), Applied::Acknowledged).await,
        Some(Action::Reprompt),
        "eligible completed turn must write one reprompt"
    );
    let next_turn = Observation {
        completion_line: 12,
        latest_model_output_line: Some(11),
        ..observation()
    };
    assert_eq!(
        fixture.attempt(next_turn, Applied::Acknowledged).await,
        Some(Action::Reprompt),
        "later model output must restore the retry budget"
    );
    assert_eq!(fixture.effects, [Action::Reprompt, Action::Reprompt]);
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
}

#[tokio::test]
async fn test_completed_turn_unresponsive() {
    let mut fixture = Fixture::default();
    fixture.attempt(observation(), Applied::Acknowledged).await;
    let initial = observation();
    let within_deadline = Observation {
        now: initial.now + TimeDelta::seconds(119),
        ..observation()
    };
    assert_eq!(
        fixture
            .attempt(within_deadline, Applied::Acknowledged)
            .await,
        None
    );
    let past_deadline = Observation {
        now: initial.now + TimeDelta::seconds(121),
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
