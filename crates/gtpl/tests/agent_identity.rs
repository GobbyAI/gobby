use gobby_templates::{
    AgentDefinitionIdentity, AgentDefinitionPin, AgentRegistryRevision, AgentRuleSelectorData,
};
use serde_json::json;

#[test]
fn inert_identity_revision_and_selector_data_round_trip() {
    let pin = AgentDefinitionPin {
        identity: AgentDefinitionIdentity {
            id: "synthetic-id".into(),
            name: "synthetic-name".into(),
            project_id: None,
            step_workflow_id: None,
        },
        revision: AgentRegistryRevision {
            agents: 12,
            agent_step_workflows: 3,
        },
        definition_hash: "012345abcdef".into(),
    };
    let value = serde_json::to_value(&pin).unwrap();
    assert_eq!(
        value,
        json!({
            "identity": {"id": "synthetic-id", "name": "synthetic-name", "project_id": null, "step_workflow_id": null},
            "revision": {"agents": 12, "agent_step_workflows": 3},
            "definition_hash": "012345abcdef",
        })
    );
    assert_eq!(
        serde_json::from_value::<AgentDefinitionPin>(value).unwrap(),
        pin
    );

    let linked = AgentDefinitionIdentity {
        project_id: Some("synthetic-project".into()),
        step_workflow_id: Some("synthetic-child".into()),
        ..pin.identity.clone()
    };
    let value = serde_json::to_value(&linked).unwrap();
    assert_eq!(
        value,
        json!({"id":"synthetic-id", "name":"synthetic-name", "project_id":"synthetic-project", "step_workflow_id":"synthetic-child"})
    );
    assert_eq!(
        serde_json::from_value::<AgentDefinitionIdentity>(value).unwrap(),
        linked
    );

    let selectors = AgentRuleSelectorData {
        include: vec!["synthetic-first".into(), "synthetic-second".into()],
        exclude: vec![],
    };
    let value = serde_json::to_value(&selectors).unwrap();
    assert_eq!(
        value,
        json!({"include":["synthetic-first","synthetic-second"],"exclude":[]})
    );
    assert_eq!(
        serde_json::from_value::<AgentRuleSelectorData>(value).unwrap(),
        selectors
    );
}
