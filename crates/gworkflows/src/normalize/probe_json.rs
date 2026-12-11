//! The JSON forms of shell tokens, segments and segment metadata that the Python oracle
//! records, shared by the unit-test replay and the conformance probes.

use serde_json::{Value, json};

use super::ShellToken;
use super::segments::{Confidence, SegmentKind, ShellSegment, ShellSegmentMetadata};

/// `serde_json::from_value` into the type the call site names.
macro_rules! decode {
    ($value:expr) => {
        serde_json::from_value($value.clone()).map_err(|error| error.to_string())
    };
}

pub(crate) fn token(value: &Value) -> Result<ShellToken, String> {
    Ok(ShellToken {
        value: decode!(value.get("value").ok_or("missing token value")?)?,
        quoted: value
            .get("quoted")
            .map_or(Ok(false), |quoted| decode!(quoted))?,
    })
}

pub(crate) fn tokens(value: &Value) -> Result<Vec<ShellToken>, String> {
    match value {
        Value::Array(items) => items.iter().map(token).collect(),
        _ => Err("expected a token list".into()),
    }
}

pub(crate) fn tokens_json(tokens: &[ShellToken]) -> Value {
    tokens
        .iter()
        .map(|token| json!({"value": token.value, "quoted": token.quoted}))
        .collect()
}

pub(crate) fn segment(value: &Value) -> Result<ShellSegment, String> {
    let tokens = tokens(value.get("tokens").ok_or("segment has no tokens")?)?;
    Ok(ShellSegment {
        positions: (0..tokens.len()).collect(),
        tokens,
        separator_before: value
            .get("separator_before")
            .map_or(Ok(None), |separator| decode!(separator))?,
        stderr_pipe: value
            .get("stderr_pipe")
            .map_or(Ok(false), |pipe| decode!(pipe))?,
    })
}

pub(crate) fn segment_json(segment: &ShellSegment) -> Value {
    json!({
        "tokens": tokens_json(&segment.tokens),
        "separator_before": segment.separator_before,
        "stderr_pipe": segment.stderr_pipe,
    })
}

/// `_ShellSegmentMetadata(**data)`: absent fields keep the dataclass defaults.
pub(crate) fn metadata(value: &Value) -> Result<ShellSegmentMetadata, String> {
    let fields = value.as_object().ok_or("metadata needs an object")?;
    let kind = fields
        .get("kind")
        .and_then(Value::as_str)
        .and_then(SegmentKind::parse)
        .ok_or("metadata needs a kind")?;
    let mut metadata = ShellSegmentMetadata::new(kind);
    for (name, item) in fields {
        match name.as_str() {
            "kind" => {}
            "paths" => metadata.paths = decode!(item)?,
            "write_paths" => metadata.write_paths = decode!(item)?,
            "extra" => metadata.extra = decode!(item)?,
            "repo_mutation" => metadata.repo_mutation = decode!(item)?,
            "confidence" => {
                metadata.confidence = match item.as_str() {
                    Some("high") => Confidence::High,
                    Some("low") => Confidence::Low,
                    _ => return Err("unknown confidence".into()),
                }
            }
            "neutral_setup" => metadata.neutral_setup = decode!(item)?,
            "pure_gcode_navigation" => metadata.pure_gcode_navigation = decode!(item)?,
            "read_only_pipeline_filter" => metadata.read_only_pipeline_filter = decode!(item)?,
            "read_only" => metadata.read_only = decode!(item)?,
            "stdin_program_interpreter" => metadata.stdin_program_interpreter = decode!(item)?,
            "unverified_write_scope" => metadata.unverified_write_scope = decode!(item)?,
            "cwd" => metadata.cwd = decode!(item)?,
            "loop_binding_variable" => metadata.loop_binding_variable = decode!(item)?,
            "assignment_bindings" => metadata.assignment_bindings = decode!(item)?,
            "shell_words" => metadata.shell_words = decode!(item)?,
            "shell_raw_words" => metadata.shell_raw_words = decode!(item)?,
            "literal_path_root" => metadata.literal_path_root = decode!(item)?,
            "navigation_paths" => metadata.navigation_paths = decode!(item)?,
            other => return Err(format!("unknown metadata field {other}")),
        }
    }
    Ok(metadata)
}

pub(crate) fn metadata_json(metadata: &ShellSegmentMetadata) -> Value {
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
