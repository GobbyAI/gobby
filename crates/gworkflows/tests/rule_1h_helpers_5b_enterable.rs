use serde_json::{Value, json};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Failure {
    Unavailable,
}

type Outcome = Result<Value, Failure>;

// Green binds paths_native::run("tool_read_targets", input, None). Node path
// facts are lexical and all directory probes return None. No command is run.
#[path = "rule_1h_support/paths_native.rs"]
mod native;

fn run(input: &Value) -> Outcome {
    match native::run("tool_read_targets", input, None) {
        Some(Ok(value)) => Ok(value),
        Some(Err(gobby_workflows::condition::HelperError::UnavailableReader)) => {
            Err(Failure::Unavailable)
        }
        other => panic!("unbound or unexpected failure {other:?}"),
    }
}

fn check(command: &str, expected_paths: &[&str]) {
    let input = json!({
        "event_data": {"tool_name": "Bash", "cwd": "/synthetic/base"},
        "tool_input": {"command": command},
    });
    let actual = run(&input);
    assert!(actual.is_ok(), "tool_read_targets: {actual:?}");
    let actual = actual.unwrap();
    let actual = actual.as_array().expect("known cwd yields target list");
    // Assert both reachable anchors independent of the set iteration order and
    // other lexical operands that may themselves count as read targets.
    for path in expected_paths {
        assert!(
            actual.contains(&json!([path, null])),
            "missing {path}: {actual:?}"
        );
    }
}

#[test]
fn unverified_literal_cd_retains_the_previous_place() {
    // workspace_read_targets.py:489. None does not establish a certain landing.
    check(
        "cd /synthetic/next && cat ./note.md",
        &["/synthetic/base/note.md", "/synthetic/next/note.md"],
    );
}

#[test]
fn unverified_bare_directory_word_adds_a_possible_place() {
    // workspace_read_targets.py:570-572. None does not exclude an AUTO_CD landing.
    check(
        "/synthetic/next ./note.md",
        &["/synthetic/base/note.md", "/synthetic/next/note.md"],
    );
}
