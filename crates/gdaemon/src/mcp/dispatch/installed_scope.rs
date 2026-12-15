use gobby_templates::agent_model::{AgentDefinitionBody, InputMode};
use gobby_templates::{AgentDefinitionIdentity, EffectiveAgentDefinition};
use gobby_workflows::condition::rule_queries::RuleSelection;
use gobby_workflows::engine::compiled::RevisionVector;
use serde_json::{Value, json};
use uuid::Uuid;

use super::PolicyError;

/// Session and project facts supplied by admission, with its verified spawned relation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct AdmittedScopeSession {
    session_id: Uuid,
    project_id: Uuid,
    is_spawned_agent: bool,
}

#[derive(Debug, PartialEq, Eq)]
struct InstalledScopeSnapshot {
    session: AdmittedScopeSession,
    definition: AgentDefinitionIdentity,
    revision: RevisionVector,
    selection: RuleSelection,
    audience: Option<String>,
}

/// Projects the effective installed row already resolved for the admitted session.
fn project_installed_scope(
    session: AdmittedScopeSession,
    definition: EffectiveAgentDefinition,
    before: RevisionVector,
    after: RevisionVector,
) -> Result<InstalledScopeSnapshot, PolicyError> {
    if before != after {
        return Err(PolicyError::Unavailable);
    }

    let EffectiveAgentDefinition {
        identity,
        enabled,
        mut body,
    } = definition;
    if !enabled
        || identity
            .project_id
            .as_deref()
            .is_some_and(|project| project.parse::<Uuid>().ok() != Some(session.project_id))
    {
        return Err(PolicyError::Refused);
    }

    body.insert("name".into(), Value::String(identity.name.clone()));
    let definition = AgentDefinitionBody::validate(Value::Object(body), InputMode::IgnoreExtras)
        .map_err(|_| PolicyError::Refused)?;
    let workflows = &definition.normalized()["workflows"];
    let audience = match workflows.pointer("/variables/_audience") {
        Some(Value::String(audience)) => Some(audience.clone()),
        Some(_) => return Err(PolicyError::Refused),
        None => None,
    };
    let selection = RuleSelection {
        name: identity.name.clone(),
        rules: strings(&workflows["rules"]),
        include: strings(&workflows["rule_selectors"]["include"]),
        exclude: strings(&workflows["rule_selectors"]["exclude"]),
    };

    Ok(InstalledScopeSnapshot {
        session,
        definition: identity,
        revision: before,
        selection,
        audience,
    })
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

async fn resolve_installed_scope(
    _session: AdmittedScopeSession,
    _read_revision: impl AsyncFnMut() -> Result<RevisionVector, PolicyError>,
    _read_effective_definition: impl AsyncFnOnce(
        AdmittedScopeSession,
    ) -> Result<EffectiveAgentDefinition, PolicyError>,
) -> Result<InstalledScopeSnapshot, PolicyError> {
    Err(PolicyError::Unavailable)
}

fn fixture(
    variables: Value,
) -> (
    AdmittedScopeSession,
    EffectiveAgentDefinition,
    RevisionVector,
) {
    let session = AdmittedScopeSession {
        session_id: Uuid::from_u128(1),
        project_id: Uuid::from_u128(2),
        is_spawned_agent: true,
    };
    let identity = AgentDefinitionIdentity {
        id: Uuid::from_u128(3).to_string(),
        name: "fixture-definition".into(),
        project_id: Some(session.project_id.to_string()),
        step_workflow_id: Some(Uuid::from_u128(4).to_string()),
    };
    let revision = RevisionVector {
        rules: 11,
        agents: 22,
        step_workflows: 33,
    };
    let definition = EffectiveAgentDefinition {
        identity,
        enabled: true,
        body: json!({
            "prompts": {"agent": "Fixture prompt"},
            "workflows": {
                "rules": ["fixture-rule"],
                "rule_selectors": {
                    "include": ["tag:fixture-include"],
                    "exclude": ["tag:fixture-exclude"]
                },
                "variables": variables
            }
        })
        .as_object()
        .expect("the fixture definition body is an object")
        .clone(),
    };
    (session, definition, revision)
}

#[test]
fn admitted_installed_scope_snapshot_preserves_verified_audience() {
    let (session, definition, revision) = fixture(json!({"_audience": "fixture-audience"}));
    let identity = definition.identity.clone();
    assert_eq!(
        project_installed_scope(session, definition, revision, revision),
        Ok(InstalledScopeSnapshot {
            session,
            definition: identity,
            revision,
            selection: RuleSelection {
                name: "fixture-definition".into(),
                rules: vec!["fixture-rule".into()],
                include: vec!["tag:fixture-include".into()],
                exclude: vec!["tag:fixture-exclude".into()],
            },
            audience: Some("fixture-audience".into()),
        })
    );
}

#[test]
fn admitted_installed_scope_snapshot_records_verified_absence() {
    let (session, definition, revision) = fixture(json!({}));
    let snapshot = project_installed_scope(session, definition, revision, revision)
        .expect("an installed definition without an audience still yields a verified snapshot");
    assert_eq!(snapshot.audience, None);
}

#[test]
fn admitted_installed_scope_snapshot_rejects_revision_drift() {
    let (session, definition, before) = fixture(json!({"_audience": "fixture-audience"}));
    let after = RevisionVector {
        step_workflows: before.step_workflows + 1,
        ..before
    };
    assert_eq!(
        project_installed_scope(session, definition, before, after),
        Err(PolicyError::Unavailable)
    );
}

#[test]
fn admitted_installed_scope_snapshot_refuses_disabled_winning_row() {
    let (session, mut definition, revision) = fixture(json!({"_audience": "fixture-audience"}));
    definition.enabled = false;
    assert_eq!(
        project_installed_scope(session, definition, revision, revision),
        Err(PolicyError::Refused)
    );
}

#[test]
fn admitted_installed_scope_snapshot_refuses_foreign_definition_project() {
    let (session, mut definition, revision) = fixture(json!({"_audience": "fixture-audience"}));
    definition.identity.project_id = Some(Uuid::from_u128(5).to_string());
    assert_eq!(
        project_installed_scope(session, definition, revision, revision),
        Err(PolicyError::Refused)
    );
}

#[test]
fn admitted_installed_scope_snapshot_refuses_non_string_audience() {
    let (session, definition, revision) = fixture(json!({"_audience": 7}));
    assert_eq!(
        project_installed_scope(session, definition, revision, revision),
        Err(PolicyError::Refused)
    );
}

#[tokio::test]
async fn admitted_installed_scope_resolution_brackets_the_effective_definition_read() {
    let (session, definition, revision) = fixture(json!({"_audience": "fixture-audience"}));
    let identity = definition.identity.clone();
    let reads = std::cell::RefCell::new(Vec::new());
    let definition_reads = &reads;
    let snapshot = resolve_installed_scope(
        session,
        async || {
            reads.borrow_mut().push("revision");
            Ok(revision)
        },
        async move |admitted_session| {
            assert_eq!(admitted_session, session);
            definition_reads.borrow_mut().push("effective definition");
            Ok(definition)
        },
    )
    .await
    .expect("a stable admitted scope with an effective installed definition resolves");

    assert_eq!(snapshot.session, session);
    assert_eq!(snapshot.definition, identity);
    assert_eq!(snapshot.revision, revision);
    assert_eq!(
        reads.into_inner(),
        ["revision", "effective definition", "revision"]
    );
}
