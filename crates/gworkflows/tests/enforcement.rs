#[path = "support/driver_cases.rs"]
pub mod driver_cases;
#[path = "support/step_fixtures.rs"]
pub mod step_fixtures;

use std::sync::Arc;

use driver_cases::{Probe, ScriptedDefinitions, event};
use gobby_workflows::condition::HelperError;
use gobby_workflows::condition::rule_queries::{DefinitionRecord, InvalidDefinition};
use gobby_workflows::engine::driver::{DriverError, PassProject};
use gobby_workflows::engine::lifecycle::{EnforcementDenial, EnforcementInput};
use gobby_workflows::engine::native_driver::DefinitionReads;
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::event::{HookEventType, SessionSource};
use serde_json::{Map, Value, json};
use step_fixtures::{
    Decision, Denial, EnforcementSubject, Request, subject, unresolved_definition,
};
use uuid::Uuid;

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
fn registered_observation_outside_allowlist_is_denied() {
    let request = Request {
        tool: "unlisted_observation",
        ..observation()
    };
    assert_eq!(
        subject().evaluate(&request),
        Decision {
            denial: Some(Denial::StepPolicy),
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

/// The block's answer and the definition reads it made, by name and project.
type Checked = (
    Result<Option<EnforcementDenial>, DriverError>,
    Vec<(String, Option<String>)>,
);

/// Runs the unresolved-definition block for a tool call with these session variables.
async fn definition_check(probe: Arc<Probe>, variables: Value, project: PassProject) -> Checked {
    let reader = Arc::clone(&probe);
    let definitions: DefinitionReads =
        Arc::new(move || Box::new(ScriptedDefinitions(Arc::clone(&reader))));
    let mut call = event(SessionSource::Claude);
    call.event_type = HookEventType::BeforeTool;
    let variables = variables.as_object().expect("fixture variables");
    let answer = unresolved_definition(
        &definitions,
        EnforcementInput {
            event: &call,
            session_id: Some(Uuid::from_u128(5)),
            project,
            tool_classes: &ToolClassPolicy::default(),
            data: &Map::new(),
            variables,
        },
    )
    .await;
    let reads = probe.named.lock().expect("fixture reads").clone();
    (answer, reads)
}

fn definition_row(enabled: bool) -> DefinitionRecord {
    DefinitionRecord {
        name: "quartz".to_owned(),
        enabled,
        ..DefinitionRecord::default()
    }
}

/// definition_binding.py:27-44, rule_selection.py:160-168: a named definition with no row or a
/// disabled row blocks the call. The name is used exactly as stored, in the caller's project.
#[tokio::test]
async fn unresolved_named_definition_blocks_the_call() {
    let project = Uuid::from_u128(77);
    let cases = [
        ("missing", "quartz", None),
        ("disabled", "quartz", Some(definition_row(false))),
        ("other case", "Default", None),
        ("blank", " ", None),
    ];
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for (case, name, record) in cases {
        for (scope, read_in) in [
            (PassProject::GlobalOnly, None),
            (PassProject::Project(project), Some(project.to_string())),
        ] {
            let probe = Arc::new(Probe::default());
            if let Some(record) = record.clone() {
                probe
                    .definitions
                    .lock()
                    .expect("fixture definitions")
                    .insert(name.to_owned(), Ok(Some(Ok(record))));
            }
            let (answer, reads) =
                definition_check(probe, json!({"_agent_type": name}), scope).await;
            actual.push((case, answer, reads));
            let denial = EnforcementDenial {
                rule_name: "unresolved-agent-definition",
                reason: format!(
                    "Rule enforced by Gobby: [unresolved-agent-definition]\n\
                     This session's agent definition '{name}' is missing or disabled, so it has \
                     no tool authority. Restore or re-enable the definition from the web UI or \
                     another session, or reassign this seat. Ending the turn stays allowed."
                ),
            };
            expected.push((case, Ok(Some(denial)), vec![(name.to_owned(), read_in)]));
        }
    }
    assert_eq!(actual, expected);
}

/// definition_binding.py:30-31: an enabled row resolves, after one read.
#[tokio::test]
async fn enabled_named_definition_is_admitted_after_one_read() {
    let probe = Arc::new(Probe::default());
    probe
        .definitions
        .lock()
        .expect("fixture definitions")
        .insert("quartz".to_owned(), Ok(Some(Ok(definition_row(true)))));
    let checked = definition_check(
        probe,
        json!({"_agent_type": "quartz"}),
        PassProject::GlobalOnly,
    )
    .await;
    assert_eq!(checked, (Ok(None), vec![("quartz".to_owned(), None)]));
}

/// selectors.py:162: a session that names no definition is unbound, so nothing is read. No row
/// exists here, so a wrongly bound name would be refused.
#[tokio::test]
async fn unbound_session_is_admitted_without_a_read() {
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for variables in [
        json!({}),
        json!({"_agent_type": null}),
        json!({"_agent_type": ""}),
        json!({"_agent_type": "default"}),
        json!({"_agent_type": 7}),
        json!({"_agent_type": ["quartz"]}),
    ] {
        let (answer, reads) = definition_check(
            Arc::new(Probe::default()),
            variables.clone(),
            PassProject::GlobalOnly,
        )
        .await;
        actual.push((variables.clone(), answer, reads));
        expected.push((variables, Ok(None), Vec::new()));
    }
    assert_eq!(actual, expected);
}

/// rule_selection.py:160-170: an invalid body or a failed read gives no answer, so the call is
/// refused with the same errors the driver gives its own definition read.
#[tokio::test]
async fn unreadable_named_definition_is_a_typed_error() {
    let invalid = InvalidDefinition {
        terminal_backend: false,
    };
    let cases = [
        (Ok(Some(Err(invalid))), DriverError::DefinitionsUnavailable),
        (Err(HelperError::Deadline), DriverError::DeadlineExceeded),
        (Err(HelperError::Cancelled), DriverError::DeadlineExceeded),
        (Err(HelperError::Seam), DriverError::SeamUnavailable),
        (Err(HelperError::Exception), DriverError::SeamUnavailable),
        (
            Err(HelperError::UnavailableReader),
            DriverError::SeamUnavailable,
        ),
    ];
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for (stored, error) in cases {
        let probe = Arc::new(Probe::default());
        let case = format!("{stored:?}");
        probe
            .definitions
            .lock()
            .expect("fixture definitions")
            .insert("quartz".to_owned(), stored);
        let (answer, reads) = definition_check(
            probe,
            json!({"_agent_type": "quartz"}),
            PassProject::GlobalOnly,
        )
        .await;
        actual.push((case.clone(), answer, reads));
        expected.push((case, Err(error), vec![("quartz".to_owned(), None)]));
    }
    assert_eq!(actual, expected);
}
