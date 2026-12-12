use std::collections::HashSet;

use serde_json::{Value, json};

use super::python_ast::{Node, walk};
use super::python_mutation::imported_bindings;
use super::python_safety::safe_node_scope_entries;
use super::{Interpreters, classify_interpreter_source, classify_stdin_python};
use crate::normalize::interpreter_segments::{InlineProgram, InterpreterSource, PythonExecution};
use crate::normalize::python_source::parse_module;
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
    let mut failures: Vec<String> = rows.iter().filter_map(row_failure).collect();
    for (id, _) in RESOURCE_DIVERGENCES {
        if !rows.iter().any(|row| row["id"] == *id) {
            failures.push(format!("{id}: recorded divergence has no row"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Python rows where the recorded classifier raised a CPython resource error on source
/// both parsers accept, with the native verdict given instead. Native counts no CPython
/// stack position. A row joins only under a coordinator ruling.
///
/// `binop_chain_recursion` (ruling b1f7fa00): under CPython 3.14.3 with recursion limit
/// 1,000, Python's recursive walk propagates RecursionError, first at about 495
/// operands, and gives no verdict. Native's iterative proof decides the 1,000-operand
/// chain on its merits, as the 300-operand control agrees.
const RESOURCE_DIVERGENCES: &[(&str, &str)] = &[("binop_chain_recursion", "read_only")];

#[test]
fn chains_over_the_structural_bound_stay_indeterminate() {
    let within = format!("print(1{})", "+1".repeat(5000));
    let over = format!("print(1{})", "+1".repeat(6100));
    assert!(crate::normalize::python_source::parse_module(&within).is_ok());
    assert!(matches!(
        crate::normalize::python_source::parse_module(&over),
        Err(crate::normalize::python_source::PythonSourceError::Depth { .. })
    ));
    let (within_verdict, _) = super::python_source_evidence(&within);
    let (over_verdict, mutation) = super::python_source_evidence(&over);
    assert_eq!(within_verdict, PythonExecution::ReadOnly);
    assert_eq!(over_verdict, PythonExecution::Indeterminate);
    assert!(mutation.is_none());
}

fn row_failure(row: &Value) -> Option<String> {
    let id = &row["id"];
    let actual = actual(row);
    if row["entry"] == "python_source" {
        let source = row["input"]["source"].as_str().expect("python source");
        let native = if crate::normalize::python_source::parse_module(source).is_ok() {
            "accepted"
        } else {
            "rejected"
        };
        let cpython = row["cpython_parse"].as_str().expect("cpython parse tag");
        if row["parse_mode"] != "exec" || (native == "accepted") != (cpython == "accepted") {
            return Some(format!(
                "{id}: {} parse is CPython {cpython}, native {native}; a mismatch needs its D18 row",
                row["parse_mode"]
            ));
        }
        if row["expected"].get("error").is_some() {
            let ruled = RESOURCE_DIVERGENCES
                .iter()
                .find(|(divergent, _)| id == divergent)
                .map(|(_, verdict)| *verdict);
            return (ruled != actual["classification"].as_str()).then(|| {
                format!("{id}: CPython raised {}, native {actual}", row["expected"])
            });
        }
    }
    (actual != row["expected"])
        .then(|| format!("{id}: expected {}, got {actual}", row["expected"]))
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

/// Each closure scope holds its own parameters, so scope storage stays linear in the
/// program: module names plus one entry per parameter.
#[test]
fn closure_scopes_stay_linear_in_the_program() {
    let names: String = (0..100).map(|index| format!("a{index} = 0\n")).collect();
    let lambdas = vec!["lambda p: p"; 100].join(", ");
    let functions: String = (0..100)
        .map(|index| format!("def f{index}(q):\n    return q\n"))
        .collect();
    let script = format!("{names}b = [{lambdas}]\n{functions}");
    let module = parse_module(&script).expect("parsed script");
    let walked = walk(Node::Module(module.body()));
    let bindings = imported_bindings(&walked).expect("no imports");
    // The module names `source_evidence` collects: assignments, functions and parameters.
    let defined: Vec<String> = (0..100)
        .flat_map(|index| [format!("a{index}"), format!("f{index}")])
        .chain(["b", "p", "q"].map(str::to_owned))
        .collect();
    let module_names: HashSet<&str> = defined.iter().map(String::as_str).collect();
    let (holds, entries) =
        safe_node_scope_entries(Node::Module(module.body()), &module_names, &bindings);
    assert!(holds, "the closures are read-only");
    assert!(
        entries <= module_names.len() + 200,
        "{entries} scope entries for {} module names and 200 parameters",
        module_names.len()
    );
}

#[test]
fn nested_closures_read_outer_parameters_and_module_names() {
    let read = |script: &str| python_name(super::python_pipeline::source_evidence(script).0);
    assert_eq!(read("a0 = 0\ng = lambda x: (lambda y: x + y + a0)\n"), "read_only");
    assert_eq!(read("a0 = 0\ng = lambda x: (lambda y: x + y + zz)\n"), "indeterminate");
}
