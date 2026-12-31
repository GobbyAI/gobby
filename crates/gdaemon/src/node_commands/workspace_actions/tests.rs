use serde_json::{Value, json};

use super::WorkspaceAction;

const PROJECT: &str = "e4000000-0000-4000-8000-000000000001";
const WORKSPACE: &str = "e4000000-0000-4000-8000-000000000002";

fn create_payload() -> Value {
    json!({
        "project_id": PROJECT,
        "source_root": "/fixture/project",
        "workspace_id": WORKSPACE,
        "branch_name": "topic",
        "base_branch": "main",
    })
}

fn locator() -> Value {
    json!({
        "project_id": PROJECT,
        "source_root": "/fixture/project",
        "workspace": {
            "workspace_id": WORKSPACE,
            "mode": "worktree",
            "path": "/fixture/node/worktrees/project/workspace",
        },
    })
}

#[test]
fn workspace_actions_round_trip() -> anyhow::Result<()> {
    for (command, payload) in [
        ("workspace.create", create_payload()),
        ("workspace.clone", create_payload()),
        ("workspace.open", json!({"checkout": locator()})),
        (
            "workspace.commit",
            json!({"checkout": locator(), "message": "Record staged changes"}),
        ),
    ] {
        let fixture = json!({"command": command, "payload": payload});
        let operation: WorkspaceAction = serde_json::from_value(fixture.clone())?;
        assert_eq!(serde_json::to_value(operation)?, fixture);
    }
    Ok(())
}

#[test]
fn create_and_clone_never_take_a_destination_path() {
    let mut payload = create_payload();
    payload["path"] = json!("/fixture/caller-choice");
    for command in ["workspace.create", "workspace.clone"] {
        assert!(
            serde_json::from_value::<WorkspaceAction>(
                json!({"command": command, "payload": payload})
            )
            .is_err(),
            "{command} accepted a destination",
        );
    }
}

#[test]
fn open_and_commit_reject_unrecognized_execution_fields() {
    for (command, payload) in [
        (
            "workspace.open",
            json!({"checkout": locator(), "program": "fixture"}),
        ),
        (
            "workspace.commit",
            json!({"checkout": locator(), "message": "update", "stage_all": true}),
        ),
    ] {
        assert!(
            serde_json::from_value::<WorkspaceAction>(
                json!({"command": command, "payload": payload})
            )
            .is_err(),
            "{command} accepted an unrecognized execution field",
        );
    }
}
