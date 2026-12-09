//! JSON probes over the interpreter classifiers, for the conformance corpus only.
//!
//! Each probe takes and returns the corpus's JSON shapes and reaches the classifiers the
//! way RULE-N1 does, through `&mut dyn InterpreterSource`, so the crate's types stay
//! private.

use serde_json::{Map, Value, json};

use super::execution::shell_execution;
use super::interpreter_segments::{InlineProgram, InterpreterSource, PythonExecution};
use super::interpreters::{Interpreters, classify_stdin_python};
use super::segments::{Confidence, SegmentKind, ShellSegmentMetadata};

fn strings(value: &Value, field: &str) -> Result<Vec<String>, String> {
    serde_json::from_value(value.get(field).cloned().unwrap_or(Value::Null))
        .map_err(|error| format!("{field}: {error}"))
}

fn source() -> Interpreters {
    Interpreters
}

/// `{"argv": [...]}` to `{"classification", "mutation": {"targets", "unverified"} | null}`.
pub fn python_pipeline_evidence(input: &Value) -> Result<Value, String> {
    let argv = strings(input, "argv")?;
    let source: &mut dyn InterpreterSource = &mut source();
    let (classification, mutation) = source.python_pipeline_evidence(&argv);
    let classification = match classification {
        PythonExecution::ReadOnly => "read_only",
        PythonExecution::Indeterminate => "indeterminate",
        PythonExecution::Mutation => "mutation",
    };
    Ok(json!({
        "classification": classification,
        "mutation": mutation.map(|mutation| json!({
            "targets": mutation.targets,
            "unverified": mutation.unverified,
        })),
    }))
}

/// `{"interpreter", "arguments": [...]}` to `{"classification"}`.
pub fn inline_program(input: &Value) -> Result<Value, String> {
    let interpreter = input
        .get("interpreter")
        .and_then(Value::as_str)
        .ok_or("interpreter needs a string")?;
    let arguments = strings(input, "arguments")?;
    let source: &mut dyn InterpreterSource = &mut source();
    let classification = match source.inline_program(interpreter, &arguments) {
        InlineProgram::ReadOnly => "read_only",
        InlineProgram::Indeterminate => "indeterminate",
        InlineProgram::Mutation => "mutation",
    };
    Ok(json!({ "classification": classification }))
}

/// `{"argv": [...]}` to `shell_execution(argv)`'s program fields, or null.
pub fn inline_shell_dispatch(input: &Value) -> Result<Value, String> {
    let argv = strings(input, "argv")?;
    Ok(
        shell_execution(&argv, false, false).map_or(Value::Null, |execution| {
            json!({
                "command": execution.command,
                "script_file": execution.script_file,
                "script_word": execution.script_word,
            })
        }),
    )
}

/// A recorded `_classify_stdin_python(metadata, heredoc_bodies)` call: `{"input": {"args",
/// "kwargs"}, "construct"}`, where `construct` rebuilds the metadata list, to the returned
/// metadata list.
pub fn classify_stdin(call: &Value) -> Result<Value, String> {
    let args = call
        .pointer("/input/args")
        .and_then(Value::as_array)
        .ok_or("call needs positional arguments")?;
    let [metadata, bodies] = args.as_slice() else {
        return Err("call needs two positional arguments".into());
    };
    let constructed = call
        .get("construct")
        .and_then(Value::as_array)
        .and_then(|constructs| {
            constructs
                .iter()
                .find(|construct| construct.get("index") == Some(&json!(0)))
        })
        .and_then(|construct| construct.get("items"));
    let items = match constructed.unwrap_or(metadata) {
        Value::Array(items) => items
            .iter()
            .map(decode_metadata)
            .collect::<Result<_, _>>()?,
        _ => return Err("metadata needs a list".into()),
    };
    let bodies: Vec<String> =
        serde_json::from_value(bodies.clone()).map_err(|error| format!("bodies: {error}"))?;
    Ok(Value::Array(
        classify_stdin_python(items, &bodies)
            .iter()
            .map(encode_metadata)
            .collect(),
    ))
}

/// Decode one metadata field into the type its assignment infers.
macro_rules! field {
    ($name:expr, $item:expr) => {
        serde_json::from_value($item.clone()).map_err(|error| format!("{}: {error}", $name))
    };
}

/// `_ShellSegmentMetadata(**data)`: absent fields keep the dataclass defaults.
fn decode_metadata(value: &Value) -> Result<ShellSegmentMetadata, String> {
    let fields: &Map<String, Value> = value.as_object().ok_or("metadata needs an object")?;
    let kind = fields
        .get("kind")
        .and_then(Value::as_str)
        .and_then(SegmentKind::parse)
        .ok_or("metadata needs a kind")?;
    let mut metadata = ShellSegmentMetadata::new(kind);
    for (name, item) in fields {
        match name.as_str() {
            "kind" => {}
            "paths" => metadata.paths = field!(name, item)?,
            "write_paths" => metadata.write_paths = field!(name, item)?,
            "extra" => metadata.extra = field!(name, item)?,
            "repo_mutation" => metadata.repo_mutation = field!(name, item)?,
            "confidence" => {
                metadata.confidence = match item.as_str() {
                    Some("high") => Confidence::High,
                    Some("low") => Confidence::Low,
                    _ => return Err("unknown confidence".into()),
                }
            }
            "neutral_setup" => metadata.neutral_setup = field!(name, item)?,
            "pure_gcode_navigation" => metadata.pure_gcode_navigation = field!(name, item)?,
            "read_only_pipeline_filter" => {
                metadata.read_only_pipeline_filter = field!(name, item)?;
            }
            "read_only" => metadata.read_only = field!(name, item)?,
            "stdin_program_interpreter" => {
                metadata.stdin_program_interpreter = field!(name, item)?;
            }
            "unverified_write_scope" => metadata.unverified_write_scope = field!(name, item)?,
            "cwd" => metadata.cwd = field!(name, item)?,
            "loop_binding_variable" => metadata.loop_binding_variable = field!(name, item)?,
            "assignment_bindings" => metadata.assignment_bindings = field!(name, item)?,
            "shell_words" => metadata.shell_words = field!(name, item)?,
            "shell_raw_words" => metadata.shell_raw_words = field!(name, item)?,
            "literal_path_root" => metadata.literal_path_root = field!(name, item)?,
            "navigation_paths" => metadata.navigation_paths = field!(name, item)?,
            other => return Err(format!("unknown metadata field {other}")),
        }
    }
    Ok(metadata)
}

fn encode_metadata(metadata: &ShellSegmentMetadata) -> Value {
    json!({
        "kind": metadata.kind.as_str(),
        "paths": metadata.paths,
        "write_paths": metadata.write_paths,
        "extra": metadata.extra,
        "repo_mutation": metadata.repo_mutation,
        "confidence": metadata.confidence.as_str(),
        "neutral_setup": metadata.neutral_setup,
        "pure_gcode_navigation": metadata.pure_gcode_navigation,
        "read_only_pipeline_filter": metadata.read_only_pipeline_filter,
        "read_only": metadata.read_only,
        "stdin_program_interpreter": metadata.stdin_program_interpreter,
        "unverified_write_scope": metadata.unverified_write_scope,
        "cwd": metadata.cwd,
        "loop_binding_variable": metadata.loop_binding_variable,
        "assignment_bindings": metadata.assignment_bindings,
        "shell_words": metadata.shell_words,
        "shell_raw_words": metadata.shell_raw_words,
        "literal_path_root": metadata.literal_path_root,
        "navigation_paths": metadata.navigation_paths,
    })
}
