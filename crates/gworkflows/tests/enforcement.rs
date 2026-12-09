#[path = "support/step_fixtures.rs"]
pub mod step_fixtures;

use step_fixtures::{Decision, Denial, EnforcementSubject, Request, subject};

fn observation() -> Request<'static> {
    Request {
        tool: "sample_observation",
        registered: true,
        read_only: false,
        neutral: false,
        agent_denied: &[],
        step_denied: &[],
        step_allowed: &["sample_observation"],
    }
}

#[test]
fn explicit_deny_wins_over_neutral_readonly_and_allowlist() {
    let request = Request {
        read_only: true,
        neutral: true,
        step_denied: &["sample_observation"],
        ..observation()
    };
    let actual = subject().evaluate(&request);
    assert_eq!(
        actual,
        Decision {
            denial: Some(Denial::StepPolicy),
            dispatch_eligible: false,
        },
        "an explicit step restriction must be honored"
    );
}

#[test]
fn agent_denial_precedes_step_permission() {
    let request = Request {
        agent_denied: &["sample_observation"],
        ..observation()
    };
    assert_eq!(
        subject().evaluate(&request),
        Decision {
            denial: Some(Denial::AgentPolicy),
            dispatch_eligible: false,
        }
    );
}

#[test]
fn unregistered_observation_is_not_declared() {
    let request = Request {
        tool: "unlisted_observation",
        registered: false,
        ..observation()
    };
    assert_eq!(
        subject().evaluate(&request),
        Decision {
            denial: Some(Denial::NotDeclared),
            dispatch_eligible: false,
        }
    );
}

#[test]
fn declared_observation_is_eligible() {
    assert_eq!(
        subject().evaluate(&observation()),
        Decision {
            denial: None,
            dispatch_eligible: true,
        }
    );
}
