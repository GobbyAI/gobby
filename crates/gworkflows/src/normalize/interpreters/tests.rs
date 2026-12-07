use serde_json::{Value, json};

use super::{Interpreters, classify_interpreter_source, classify_stdin_python};
use crate::normalize::interpreter_segments::{InlineProgram, InterpreterSource, PythonExecution};
use crate::normalize::segments::{Confidence, SegmentKind, ShellSegmentMetadata};

const CONTRASTS: &str = include_str!("../../../tests/fixtures/rule_n2/interpreter_contrasts.json");

fn strings(value: &Value) -> Vec<String> {
    serde_json::from_value(value.clone()).expect("string list")
}

fn python_name(classification: PythonExecution) -> &'static str {
    match classification {
        PythonExecution::ReadOnly => "read_only",
        PythonExecution::Indeterminate => "indeterminate",
        PythonExecution::Mutation => "mutation",
    }
}

fn inline_name(classification: InlineProgram) -> &'static str {
    match classification {
        InlineProgram::ReadOnly => "read_only",
        InlineProgram::Indeterminate => "indeterminate",
        InlineProgram::Mutation => "mutation",
    }
}

fn actual(row: &Value) -> Value {
    let input = &row["input"];
    let text = |field: &str| input[field].as_str().expect("text field");
    let source: &mut dyn InterpreterSource = &mut Interpreters;
    match row["entry"].as_str().expect("entry") {
        "python_source" => {
            let (classification, mutation) = super::python_source_evidence(text("source"));
            json!({
                "classification": python_name(classification),
                "mutation": mutation.map(|mutation| json!({
                    "targets": mutation.targets,
                    "unverified": mutation.unverified,
                })),
            })
        }
        "interpreter_source" => json!(inline_name(classify_interpreter_source(
            text("interpreter"),
            text("source"),
        ))),
        "inline_interpreter" => json!(inline_name(
            source.inline_program(text("interpreter"), &strings(&input["arguments"]))
        )),
        "inline_interpreter_parts" => {
            json!(source.inline_interpreter_parts(&strings(&input["parts"])))
        }
        other => panic!("unknown contrast entry {other}"),
    }
}

/// Every recorded CPython 3.14.3 outcome, including mutation target order, which follows
/// CPython's breadth-first walk.
#[test]
fn classifiers_match_recorded_python_outcomes() {
    let fixture: Value = serde_json::from_str(CONTRASTS).expect("contrast recording");
    let rows = fixture["rows"].as_array().expect("contrast rows");
    assert!(rows.len() > 100, "contrast rows: {}", rows.len());
    let failures: Vec<String> = rows
        .iter()
        .filter_map(|row| {
            let actual = actual(row);
            (actual != row["expected"])
                .then(|| format!("{}: expected {}, got {actual}", row["id"], row["expected"]))
        })
        .collect();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

fn stdin_segment(interpreter: &str) -> ShellSegmentMetadata {
    let mut metadata = ShellSegmentMetadata::new(SegmentKind::Execute);
    metadata.stdin_program_interpreter = Some(interpreter.to_owned());
    metadata.cwd = Some("/srv/app".to_owned());
    metadata.shell_words = vec![interpreter.to_owned(), "-".to_owned()];
    metadata
}

#[test]
fn stdin_node_mutation_is_an_unscoped_write() {
    let body = vec!["require('fs').writeFileSync('out.txt', 'x')\n".to_owned()];
    let [result] = <[_; 1]>::try_from(classify_stdin_python(vec![stdin_segment("node")], &body))
        .expect("one segment");
    assert_eq!(result.kind, SegmentKind::Write);
    assert!(result.repo_mutation);
    assert!(result.write_paths.is_empty());
    assert!(!result.unverified_write_scope);
}

#[test]
fn stdin_ruby_read_keeps_its_words() {
    let body = vec!["puts File.read('in.txt')\n".to_owned()];
    let [result] = <[_; 1]>::try_from(classify_stdin_python(vec![stdin_segment("ruby")], &body))
        .expect("one segment");
    assert_eq!(result.kind, SegmentKind::Execute);
    assert_eq!(result.read_only, Some(true));
    assert_eq!(result.confidence, Confidence::High);
    assert_eq!(result.shell_words, ["ruby", "-"]);
}

#[test]
fn stdin_needs_one_flagged_segment_and_one_body() {
    let body = vec!["print(1)\n".to_owned()];
    let two = vec![stdin_segment("python3"), stdin_segment("python3")];
    assert_eq!(classify_stdin_python(two.clone(), &body), two);
    let one = vec![stdin_segment("python3")];
    let bodies = vec!["print(1)\n".to_owned(), "print(2)\n".to_owned()];
    assert_eq!(classify_stdin_python(one.clone(), &bodies), one);
    let mut empty = stdin_segment("python3");
    empty.stdin_program_interpreter = Some(String::new());
    assert_eq!(classify_stdin_python(vec![empty.clone()], &body), [empty]);
}
