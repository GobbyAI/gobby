//! `approval_command_word_expansion` over the commands of the Python guard's own tests, each
//! with the answer Python gave. A `native` answer marks a command Rust refuses and Python does
//! not. Commands are parsed as text and never run.

use gobby_workflows::condition::helpers::is_helper;
use gobby_workflows::condition::value::Value;
use gobby_workflows::condition::{Args, Condition, HelperFuture, Scope};
use serde::Deserialize;

const HELPER: &str = "approval_command_word_expansion";
const CASES: &str = include_str!("fixtures/rule_1h_approval_guard.json");
const STANDING: &str = include_str!("fixtures/rule_1h_approval_guard_exported.json");
const KNOWN_BAD: &str = include_str!("../../../tests/contracts/rules_known_bad.json");
const ENV_ASSIGNMENTS: &str = include_str!("fixtures/approval_env_assignments.json");
const GIT_UNKNOWN_SUBCOMMANDS: &str =
    include_str!("fixtures/approval_git_unknown_subcommands.json");

#[derive(Deserialize)]
struct Case {
    source: String,
    command: String,
    python: bool,
    native: Option<bool>,
}

#[derive(Deserialize)]
struct KnownBad {
    entry: String,
    input: serde_json::Value,
    correct: serde_json::Value,
    control: Control,
}

#[derive(Deserialize)]
struct Control {
    input: serde_json::Value,
    python_observed: serde_json::Value,
}

struct CommandScope(String);

impl Scope for CommandScope {
    fn variable(&self, name: &str) -> Option<Value> {
        (name == "command")
            .then(|| Value::from_json(&self.0.as_str().into()).expect("command text"))
    }

    fn has_function(&self, name: &str) -> bool {
        is_helper(name)
    }

    fn call<'a>(&'a mut self, name: &'a str, _args: Args) -> HelperFuture<'a> {
        panic!("argument-only helper reached the host: {name}");
    }
}

/// The answer, or the error text when the helper does not answer.
async fn answer(condition: &Condition, command: &str) -> Result<bool, String> {
    match condition
        .evaluate(&mut CommandScope(command.to_owned()))
        .await
    {
        Ok(Value::Bool(value)) => Ok(value),
        other => Err(format!("{other:?}")),
    }
}

fn condition() -> Condition {
    Condition::prepare(&format!("{HELPER}(command)"), &is_helper)
        .expect("registered helper prepares")
}

/// The cases of `fixture` the helper answers wrongly, each described.
async fn wrong_answers(fixture: &str) -> Vec<String> {
    let cases: Vec<Case> = serde_json::from_str(fixture).expect("guard cases parse");
    assert!(!cases.is_empty());
    let condition = condition();
    let mut failures = Vec::new();
    for (index, case) in cases.iter().enumerate() {
        let expected = case.native.unwrap_or(case.python);
        let actual = answer(&condition, &case.command).await;
        if actual != Ok(expected) {
            let source = &case.source;
            failures.push(format!(
                "{index} {source}: expected {expected}, got {actual:?}"
            ));
        }
    }
    failures
}

#[tokio::test]
async fn approval_guard_answers_as_python_does() {
    let failures = wrong_answers(CASES).await;
    assert!(failures.is_empty(), "{failures:#?}");
}

/// A setting that an earlier command leaves standing gets the answer Python gives the same
/// setting written before the Git command.
#[tokio::test]
async fn approval_guard_reads_standing_git_settings() {
    let failures = wrong_answers(STANDING).await;
    assert!(failures.is_empty(), "{failures:#?}");
}

/// Python reads these word forms and answers false for each. Rust does not read them, so it
/// refuses the command.
#[tokio::test]
async fn approval_guard_refuses_word_forms_it_does_not_read() {
    let condition = condition();
    for command in [
        "unknown-launcher [$NAME]{o,b}bby",
        "unknown-launcher [a$NAME]{x,y}",
        "unknown-launcher [$(echo g)]obby",
        "unknown-launcher {a..c..\u{0661}}obby",
    ] {
        assert_eq!(answer(&condition, command).await, Ok(true), "{command}");
    }
}

/// A script that a data flow carries to a shell gets the answer it gets when written alone,
/// and a flow whose text no shell runs adds no refusal. Python answers false for each flow.
#[tokio::test]
async fn approval_guard_reads_data_flow_scripts() {
    let condition = condition();
    for (command, refused) in [
        ("gobby $S approve-dirty-paths s7", true),
        (
            "echo 'gobby $S approve-dirty-paths s7' | xargs -0 sh -c",
            true,
        ),
        (
            "coproc sh; echo 'gobby $S approve-dirty-paths s7' >&${COPROC[1]}",
            true,
        ),
        (
            "echo 'gobby $S approve-dirty-paths s7' | xargs -0 echo",
            false,
        ),
        ("echo 'gem push x' | xargs -0 sh -c", false),
        // A refusal the outer command earns stands when the flow's own text is harmless.
        (
            "echo 'gem push x' | xargs -0 sh -c; gobby $S approve-dirty-paths s7",
            true,
        ),
    ] {
        assert_eq!(answer(&condition, command).await, Ok(refused), "{command}");
    }
}

#[derive(Deserialize)]
struct Row {
    source: String,
    command: String,
    refused: bool,
}

/// The rows of a shared fixture whose answer differs from its `refused` field. The Python
/// guard answers each row the same way (`tests/workflows/test_approval_brace_guard.py`).
async fn wrong_rows(fixture: &str) -> Vec<String> {
    let rows: Vec<Row> = serde_json::from_str(fixture).expect("rows parse");
    assert!(!rows.is_empty());
    let condition = condition();
    let mut failures = Vec::new();
    for row in &rows {
        let actual = answer(&condition, &row.command).await;
        if actual != Ok(row.refused) {
            let (source, expected) = (&row.source, row.refused);
            failures.push(format!("{source}: expected {expected}, got {actual:?}"));
        }
    }
    failures
}

/// An env operand with a literal `NAME=` prefix is an assignment that env never runs, so
/// only the commands env goes on to run can refuse.
#[tokio::test]
async fn approval_guard_reads_env_assignments_as_values() {
    let failures = wrong_rows(ENV_ASSIGNMENTS).await;
    assert!(failures.is_empty(), "{failures:#?}");
}

/// A Git subcommand that is not built in runs whatever a config file defines for it, and no
/// guard reads config files. Such a subcommand refuses when a later word of its stage
/// expands; built-ins, and unknown subcommands with literal words, pass.
#[tokio::test]
async fn approval_guard_refuses_expanded_unknown_git_subcommands() {
    let failures = wrong_rows(GIT_UNKNOWN_SUBCOMMANDS).await;
    assert!(failures.is_empty(), "{failures:#?}");
}

#[tokio::test]
async fn approval_guard_gives_the_correct_known_bad_answer() {
    let registry: serde_json::Value = serde_json::from_str(KNOWN_BAD).expect("registry parses");
    let rows: Vec<KnownBad> = registry["rows"]
        .as_array()
        .expect("registry rows")
        .iter()
        .filter(|row| {
            row["entry"]
                .as_str()
                .is_some_and(|entry| entry.ends_with(HELPER))
        })
        .map(|row| serde_json::from_value(row.clone()).expect("registry row parses"))
        .collect();
    assert!(!rows.is_empty());
    let condition = condition();
    let mut failures = Vec::new();
    for row in &rows {
        for (label, input, expected) in [
            ("input", &row.input, &row.correct),
            ("control", &row.control.input, &row.control.python_observed),
        ] {
            let command = input.as_str().expect("command text");
            let actual = answer(&condition, command).await;
            if actual.as_ref().ok() != expected.as_bool().as_ref() {
                let entry = &row.entry;
                failures.push(format!(
                    "{entry} {label}: expected {expected}, got {actual:?}"
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}
