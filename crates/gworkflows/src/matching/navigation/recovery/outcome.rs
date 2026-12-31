//! Attribute code-index output to the command and checkout that produced it.

use std::collections::BTreeSet;

use gobby_core::tool_outcomes::tool_outcome_from_data;
use gobby_runtime::classifier::shlex::parse_shell_command;
use serde_json::{Map, Value, json};

use crate::normalize::path_scope::{current_project_root, current_tool_cwd};
use crate::normalize::pyre::{py_isdigit, py_splitlines, py_strip};
use crate::normalize::segments::truthy;
use crate::normalize::words::rtk_git;
use crate::normalize::{ShellDialect, scan_shell_command};
use crate::seams::{CheckoutReads, NodeCheckoutBackend};

const OUTAGE_ERROR_CODES: &[&str] = &[
    "daemon_required",
    "expired",
    "schema_mismatch",
    "deployment_mismatch",
    "api_contract_mismatch",
    "payload_skew",
    "remote_endpoint",
    "config_revision_mismatch",
    "revoked",
    "timeout",
    "bootstrap_config",
    "malformed",
    "io",
    "project_required",
    "checkout_required",
    "checkout_mismatch",
];
const OUTPUT_TEXT_FIELDS: [&str; 6] = [
    "output",
    "stdout",
    "stderr",
    "output_for_prompt",
    "error",
    "message",
];
const EMPTY_OUTLINE_DIAGNOSTICS: [&str; 3] = [
    "file has no indexed symbols in current project:",
    "file type has no AST parser support; `gcode outline` is AST-only:",
    "file not indexed in current project:",
];
const NO_CONTAINING_SYMBOL_DIAGNOSTIC: &str = "gcode symbol-at: no symbol contains ";

/// Record the attempted and verified scopes, and scopes whose output permits read recovery.
pub(crate) fn annotate_navigation_outcome<B: NodeCheckoutBackend>(
    reads: &mut CheckoutReads<'_, B>,
    data: &mut Map<String, Value>,
) {
    for field in [
        "canonical_code_index_attempts",
        "canonical_code_index_verified",
        "canonical_code_index_recovery",
    ] {
        data.remove(field);
    }
    let segments: Vec<&Value> = data
        .get("canonical_code_navigation_segments")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|segment| {
            segment
                .get("canonical_code_index_navigation")
                .is_some_and(truthy)
                && segment.get("canonical_file_paths").is_some_and(truthy)
        })
        .collect();
    if segments.is_empty() {
        return;
    }
    let attempts: Vec<Value> = segments.iter().copied().map(scope).collect();
    let text = output_text(data);
    let codes = gcode_error_codes(&text);
    let failed = !codes.is_empty()
        || tool_outcome_from_data(&Value::Object(data.clone())).succeeded() == Some(false);
    let typed_outage = codes
        .iter()
        .any(|code| OUTAGE_ERROR_CODES.contains(&code.as_str()));
    let uncovered = matches!(segments.as_slice(), [segment] if no_covering_symbol(segment, &text));
    let attributable = (typed_outage || uncovered) && output_is_gcode_only(data);
    let recovery = if typed_outage && attributable {
        vec![json!({"action":"outage", "paths":outage_roots(reads, data, &segments)})]
    } else if failed || (uncovered && attributable) {
        attempts.clone()
    } else {
        Vec::new()
    };
    let verified = if failed || py_strip(&text).is_empty() {
        Vec::new()
    } else {
        attempts.clone()
    };
    data.insert(
        "canonical_code_index_attempts".into(),
        Value::Array(attempts),
    );
    data.insert(
        "canonical_code_index_verified".into(),
        Value::Array(verified),
    );
    data.insert(
        "canonical_code_index_recovery".into(),
        Value::Array(recovery),
    );
}

fn scope(segment: &Value) -> Value {
    let action = if segment.get("canonical_code_index_command") == Some(&json!("gcode tree")) {
        json!("enumerate")
    } else {
        segment
            .get("canonical_code_navigation_action")
            .cloned()
            .unwrap_or(Value::Null)
    };
    let paths = segment
        .get("canonical_file_paths")
        .cloned()
        .unwrap_or_else(|| json!([]));
    json!({"action": action, "paths": paths})
}

fn output_text(data: &Map<String, Value>) -> String {
    let mut texts = Vec::new();
    for key in ["tool_output", "error", "error_details"] {
        match data.get(key) {
            Some(Value::String(text)) => texts.push(text.clone()),
            Some(value) if is_gcode_error(value) => texts.push(value.to_string()),
            Some(Value::Object(value)) => texts.extend(
                OUTPUT_TEXT_FIELDS
                    .iter()
                    .filter_map(|key| value.get(*key)?.as_str())
                    .map(str::to_owned),
            ),
            _ => {}
        }
    }
    texts.join("\n")
}

fn is_gcode_error(payload: &Value) -> bool {
    payload.get("error").is_some_and(Value::is_string)
        && payload.get("message").is_some_and(Value::is_string)
}

/// Error codes from gcode's one-line JSON failure contract.
fn gcode_error_codes(text: &str) -> Vec<String> {
    py_splitlines(text)
        .into_iter()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(is_gcode_error)
        .filter_map(|payload| payload["error"].as_str().map(str::to_owned))
        .collect()
}

fn output_is_gcode_only(data: &Map<String, Value>) -> bool {
    let Some(command) = data
        .get("tool_input")
        .and_then(|input| input.get("command"))
        .and_then(Value::as_str)
    else {
        return false;
    };
    let parsed = parse_shell_command(command);
    if parsed.expanded
        || !parsed
            .segments
            .iter()
            .any(|part| part.first().is_some_and(|word| word == "gcode"))
    {
        return false;
    }
    // The shared parser omits redirects from the argument lists. Only passthrough
    // between stdout and stderr can be ignored when attributing diagnostic text.
    if parsed.redirected
        && !scan_shell_command(command, ShellDialect::Bash).is_ok_and(|scan| {
            scan.tokens
                .iter()
                .filter(|token| !token.quoted && token.value.contains(['<', '>']))
                .all(|token| matches!(token.value.as_str(), "2>&1" | "1>&2" | ">&2"))
        })
    {
        return false;
    }
    parsed
        .segments
        .iter()
        .all(|part| match rtk_git(part).unwrap_or(part).split_first() {
            None => true,
            Some((name, args)) => match name.as_str() {
                "gcode" => true,
                "git" => args.first().is_some_and(|arg| arg == "status"),
                "head" | "tail" => args.iter().all(|arg| {
                    let count = arg.trim_start_matches('+');
                    arg.starts_with('-') || (!count.is_empty() && count.chars().all(py_isdigit))
                }),
                "echo" => args.iter().all(|arg| !arg.contains(['{', '\\', '$', '`'])),
                _ => false,
            },
        })
}

fn outage_roots<B: NodeCheckoutBackend>(
    reads: &mut CheckoutReads<'_, B>,
    data: &Map<String, Value>,
    segments: &[&Value],
) -> BTreeSet<String> {
    let cwd = current_tool_cwd(reads, data).ok().flatten();
    let mut default_root = None;
    segments
        .iter()
        .filter_map(|segment| {
            let project = segment
                .get("canonical_code_index_project")
                .and_then(Value::as_str)
                .filter(|path| !path.is_empty());
            let root = if let Some(project) = project {
                reads
                    .resolve_tool_path(project, cwd.as_deref())
                    .ok()
                    .flatten()
            } else {
                default_root
                    .get_or_insert_with(|| {
                        current_project_root(reads, data)
                            .ok()
                            .and_then(|root| root.or_else(|| cwd.clone()))
                    })
                    .clone()
            }?;
            root.is_absolute()
                .then(|| root.to_string_lossy().into_owned())
        })
        .collect()
}

fn no_covering_symbol(segment: &Value, text: &str) -> bool {
    match segment
        .get("canonical_code_index_command")
        .and_then(Value::as_str)
    {
        Some("gcode symbol-at") => py_splitlines(text)
            .iter()
            .any(|line| line.starts_with(NO_CONTAINING_SYMBOL_DIAGNOSTIC)),
        Some("gcode outline") => {
            py_splitlines(text).iter().any(|line| {
                EMPTY_OUTLINE_DIAGNOSTICS
                    .iter()
                    .any(|prefix| line.starts_with(prefix))
            }) || serde_json::from_str::<Value>(text).is_ok_and(|payload| {
                payload
                    .get("total")
                    .is_some_and(|total| total.as_f64() == Some(0.0) || total == false)
            })
        }
        _ => false,
    }
}
