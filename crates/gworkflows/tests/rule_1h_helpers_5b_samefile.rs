use serde_json::{Value, json};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Failure {
    Unavailable,
}

type Outcome = Result<Value, Failure>;

// Green binds the same workspace policy as 5b. The fixture supplies synthetic
// path facts; it never opens, creates, or changes a real filesystem path.
#[path = "rule_1h_support/paths_native.rs"]
mod native;

fn run(input: &Value) -> Outcome {
    match native::run("agent_workspace_write_violation", input, None) {
        Some(Ok(value)) => Ok(value),
        Some(Err(gobby_workflows::condition::HelperError::UnavailableReader)) => {
            Err(Failure::Unavailable)
        }
        other => panic!("unbound or unexpected failure {other:?}"),
    }
}

const ROOT: &str = "/synthetic/workspaces";
const OWN: &str = "/synthetic/workspaces/project/quartz/session-one";
const ALIAS: &str = "/synthetic/workspaces/project/quartz/Session-one";

fn input(origin: &str, identities: Value) -> Value {
    json!({
        "root": ROOT,
        "task_worktree": null,
        "origin": origin,
        "event_data": {"tool_name": "Write"},
        "tool_input": {"file_path": format!("{ALIAS}/note.md")},
        "variables": {"_agent_workspace_dir": OWN},
        "identities": identities,
    })
}

#[test]
fn node_refuses_unverifiable_case_alias_of_allowed_workspace() {
    // condition_helpers_paths.py:132-167,212-288; coordinator a1fcbfbc.
    // Node origin cannot establish local same-file identity for a case alias.
    let fixture = input("node", json!([]));
    assert_eq!(run(&fixture), Ok(json!(true)));
}

#[test]
fn hub_checks_both_device_and_inode_for_workspace_identity() {
    // condition_helpers_paths.py:132-167,212-288; the hub uses trusted facts.
    // This is a synthetic authorized workspace, with no actual path operations.
    for (device, inode, refused) in [(7, 19, false), (8, 19, true), (7, 20, true)] {
        let fixture = input(
            "hub",
            json!([
                {"path": OWN, "device": 7, "inode": 19},
                {"path": ALIAS, "device": device, "inode": inode},
            ]),
        );
        assert_eq!(run(&fixture), Ok(json!(refused)), "{fixture}");
    }
}
