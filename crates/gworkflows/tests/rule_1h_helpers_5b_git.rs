use serde_json::{Value, json};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Failure {
    Unavailable,
}

type Outcome = Result<Value, Failure>;

// Green binds the same production helper as the 5b path cases. Commands are
// synthetic parser inputs, never executed.
#[path = "rule_1h_support/paths_native.rs"]
mod native;

fn run(helper: &str, input: &Value) -> Outcome {
    match native::run(helper, input, None) {
        Some(Ok(value)) => Ok(value),
        Some(Err(gobby_workflows::condition::HelperError::UnavailableReader)) => {
            Err(Failure::Unavailable)
        }
        other => panic!("{helper}: unbound or unexpected failure {other:?}"),
    }
}

fn input(command: &str) -> Value {
    json!({
        "root": "/synthetic/workspaces",
        "task_worktree": "/synthetic/workspaces/project/quartz/task-one/checkout",
        "event_data": {"tool_name": "Bash"},
        "tool_input": {"command": command},
        "variables": {
            "_agent_workspace_dir": "/synthetic/workspaces/project/quartz/session-one",
            "_agent_workspace_epic_dir": "/synthetic/workspaces/project/quartz/epic-one",
        },
    })
}

#[test]
fn workspace_git_query_requires_the_parser_owner() {
    // condition_helpers_paths.py:212-288. Slice 5 reserves the typed failure
    // until slice 9 binds the complete parser (coordinator ruling b908a1b7).
    for command in [
        "git commit -m synthetic -- note.md",
        "\"git\" commit -m synthetic",
    ] {
        assert_eq!(
            run("agent_workspace_write_violation", &input(command)),
            Err(Failure::Unavailable)
        );
    }
}

#[test]
fn ordinary_listing_does_not_require_the_git_parser() {
    // condition_helpers_paths.py:212-288. An ordinary listing has no Git write.
    assert_eq!(
        run("agent_workspace_write_violation", &input("ls synthetic")),
        Ok(json!(false))
    );
}
