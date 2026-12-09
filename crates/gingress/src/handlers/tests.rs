use serde_json::{Map, Value, json};

use super::responses::{SessionStartResponseInput, compose_session_response};

#[test]
fn session_start_response_preserves_banner_context_and_metadata() {
    let additional = vec![
        ("task".to_owned(), "Current task".to_owned()),
        ("empty".to_owned(), String::new()),
        ("note".to_owned(), "Resume note".to_owned()),
    ];
    let terminal = Map::from_iter([
        ("id".to_owned(), json!("terminal-example")),
        ("optional".to_owned(), Value::Null),
        ("index".to_owned(), json!(0)),
    ]);
    let response = compose_session_response(SessionStartResponseInput {
        session_id: Some("session-example"),
        session_ref: Some("example#42"),
        external_id: "external-example",
        parent_session_id: Some("parent-example"),
        machine_id: "machine-example",
        project_id: Some("project-example"),
        task_id: Some("task-example"),
        additional_context: &additional,
        is_pre_created: true,
        terminal_context: Some(&terminal),
    });
    assert_eq!(
        response.system_message.as_deref(),
        Some("\nGobby Session ID: example#42 (session-example)")
    );
    assert_eq!(
        response.context_parts,
        [
            (
                "parent_session".to_owned(),
                "Parent session: parent-example".to_owned(),
            ),
            additional[0].clone(),
            additional[2].clone(),
        ]
    );
    assert_eq!(
        response.context.as_deref(),
        Some("Parent session: parent-example\n\nCurrent task\n\nResume note")
    );
    assert_eq!(
        Value::Object(response.metadata),
        json!({
            "session_id": "session-example",
            "session_ref": "example#42",
            "parent_session_id": "parent-example",
            "machine_id": "machine-example",
            "project_id": "project-example",
            "external_id": "external-example",
            "task_id": "task-example",
            "is_pre_created": true,
            "terminal_id": "terminal-example",
            "terminal_index": 0
        })
    );
}

#[test]
fn session_start_response_falls_back_to_id_without_extra_context() {
    let response = compose_session_response(SessionStartResponseInput {
        session_id: Some("session-example"),
        session_ref: None,
        external_id: "external-example",
        parent_session_id: None,
        machine_id: "machine-example",
        project_id: None,
        task_id: None,
        additional_context: &[],
        is_pre_created: false,
        terminal_context: None,
    });
    assert_eq!(
        response.system_message.as_deref(),
        Some("\nGobby Session ID: session-example")
    );
    assert!(response.context.is_none());
    assert!(response.context_parts.is_empty());
    assert_eq!(
        Value::Object(response.metadata),
        json!({
            "session_id": "session-example",
            "session_ref": "session-example",
            "parent_session_id": null,
            "machine_id": "machine-example",
            "project_id": null,
            "external_id": "external-example",
            "task_id": null
        })
    );
}
