//! JSON probes over the command matcher, for the conformance corpus only.
//!
//! Each probe takes a recorded row (`{"entry", "input": {"args", "kwargs"}, "construct"}`)
//! and answers in the shape CPython recorded, so the matcher's types stay private.

use std::cell::Cell;

use serde_json::{Map, Value, json};

use super::environment::command_sets_environment;
use super::environment::parameters::literal_arithmetic;
use super::environment::stage::assignment_name;
use super::heredoc::{classify_heredoc_execution, heredoc_free_text};
use super::subjects::{LanguageBodies, executable_command_subjects, resolve_substitutions};
use super::uv::uv_run_argvs;
use super::variables::{Names, expand, expand_stage};
use super::{
    CommandPatterns, PatternSearch, command_patterns_match_with, mask_quoted_command_boundaries,
    mask_quoted_spans, selector_subjects,
};
use crate::matching::patterns::{
    CompiledPattern, IncompatibleReason, PatternIncompatible, PatternRuntimeError, compile,
};
use crate::normalize::probe_json;

const MATCHING: &str = "gobby.workflows.engine.command_matching.";
const HEREDOC: &str = "gobby.workflows.engine.command_matching_heredoc.";
const UV: &str = "gobby.workflows.engine.command_matching_uv.";
const ENVIRONMENT: &str = "gobby.workflows.engine.command_environment.";
const VARIABLES: &str = "gobby.workflows.engine.command_matching_variables.";

/// One recorded call: its entry's function name, positional arguments with constructed
/// values substituted, and keyword arguments.
struct Call {
    function: String,
    args: Vec<Value>,
    kwargs: Map<String, Value>,
}

impl Call {
    fn read(row: &Value, modules: &[&str]) -> Result<Self, String> {
        let entry = row["entry"].as_str().ok_or("entry needs a string")?;
        let function = modules
            .iter()
            .find_map(|module| entry.strip_prefix(module))
            .ok_or_else(|| format!("unrouted entry {entry}"))?
            .to_owned();
        let mut args = row["input"]["args"].as_array().cloned().unwrap_or_default();
        for built in row["construct"].as_array().into_iter().flatten() {
            let index = built["index"].as_u64().ok_or("construct needs an index")?;
            let slot = usize::try_from(index)
                .ok()
                .and_then(|index| args.get_mut(index))
                .ok_or("construct index out of range")?;
            *slot = built["items"].clone();
        }
        let kwargs = row["input"]["kwargs"]
            .as_object()
            .cloned()
            .unwrap_or_default();
        Ok(Self {
            function,
            args,
            kwargs,
        })
    }

    fn arg(&self, index: usize) -> &Value {
        self.args.get(index).unwrap_or(&Value::Null)
    }

    fn text(&self, index: usize) -> Result<&str, String> {
        self.arg(index)
            .as_str()
            .ok_or_else(|| format!("{}: argument {index} needs a string", self.function))
    }

    fn flag(&self, index: usize) -> Result<bool, String> {
        self.arg(index)
            .as_bool()
            .ok_or_else(|| format!("{}: argument {index} needs a bool", self.function))
    }
}

fn strings(value: &Value) -> Result<Vec<String>, String> {
    serde_json::from_value(value.clone()).map_err(|error| error.to_string())
}

fn names(value: &Value) -> Result<Names, String> {
    let object = value.as_object().ok_or("names need an object")?;
    let pairs = object
        .iter()
        .map(|(name, value)| {
            value
                .as_str()
                .map(|value| (name.clone(), value.to_owned()))
                .ok_or_else(|| format!("name {name} needs a string value"))
        })
        .collect::<Result<_, _>>()?;
    Ok(Names::from_pairs(pairs))
}

fn names_json(names: &Names) -> Value {
    Value::Object(
        names
            .pairs()
            .iter()
            .map(|(name, value)| (name.clone(), Value::String(value.clone())))
            .collect(),
    )
}

/// `{"result": ..., "blocks", "allows", "exempted"}` for one command selector, searching
/// with `search`. A pattern error blocks, never allows and never exempts.
pub fn match_with_search(request: &Value, search: PatternSearch) -> Result<Value, String> {
    let command = request["command"]
        .as_str()
        .ok_or("command needs a string")?;
    let mut refused = None;
    let mut compiled = |value: &Value| -> Result<Option<CompiledPattern>, String> {
        let text = value.as_str().ok_or("pattern needs a string")?;
        Ok(compile(text)
            .map_err(|error| {
                refused.get_or_insert(error);
            })
            .ok())
    };
    let mut patterns = Vec::new();
    for value in request["patterns"]
        .as_array()
        .ok_or("patterns need an array")?
    {
        patterns.extend(compiled(value)?);
    }
    let not_pattern = match &request["not_pattern"] {
        Value::Null => None,
        value => compiled(value)?,
    };
    // A refused pattern, in either position, blocks and never exempts.
    if let Some(error) = refused {
        return Ok(json!({
            "result": {"error": incompatible_code(error)},
            "blocks": true,
            "allows": false,
            "exempted": false,
        }));
    }
    let negated = request["operation"] == "negated";
    let mut outcome: Result<bool, PatternRuntimeError> = Ok(false);
    let mut exempted = false;
    for pattern in &patterns {
        let selector = CommandPatterns {
            pattern: Some(pattern),
            not_pattern: not_pattern.as_ref(),
            mask_quoted: false,
            resolve_uv_run: true,
        };
        match command_patterns_match_with(command, &selector, search) {
            Ok(selection) => {
                exempted |= selection == super::CommandSelection::Exempted;
                if selection.selects() {
                    outcome = Ok(true);
                    break;
                }
            }
            Err(error) => {
                outcome = Err(error);
                break;
            }
        }
    }
    Ok(match outcome {
        Ok(selected) => {
            let matched = selected != negated;
            json!({
                "result": {"matched": matched},
                "blocks": matched,
                "allows": matched,
                "exempted": exempted,
            })
        }
        Err(error) => json!({
            "result": {"error": runtime_error_code(error)},
            "blocks": true,
            "allows": false,
            "exempted": false,
        }),
    })
}

fn incompatible_code(error: PatternIncompatible) -> &'static str {
    match error.reason {
        IncompatibleReason::CaseInsensitiveBackreference => "case_insensitive_backreference",
        // Probes compile unbounded, so no budget refuses them.
        IncompatibleReason::Engines { .. } | IncompatibleReason::OverBudget => "incompatible",
    }
}

fn runtime_error_code(error: PatternRuntimeError) -> &'static str {
    match error {
        PatternRuntimeError::InvalidStart => "invalid_start",
        PatternRuntimeError::BacktrackLimitExceeded => "backtrack_limit",
        PatternRuntimeError::StackOverflow => "stack_overflow",
        PatternRuntimeError::Other => "other",
    }
}

thread_local! {
    /// Characters this module's scanner read since the probe reset it (`_ScanMeter`).
    pub(super) static SCANNED: Cell<usize> = const { Cell::new(0) };
}

/// A `scan_budget` row's answer: the result, whether the metered scanner read at most
/// `factor` times the command's length, and whether it read the whole command at least once.
fn scan_outcome(budget: &Value, command: &str, result: Value) -> Result<Value, String> {
    let target = budget["target"]
        .as_str()
        .ok_or("scan budget needs a target")?;
    if target != format!("{MATCHING}scan_shell_command") {
        return Err(format!("unmetered scanner {target}"));
    }
    let factor = budget["factor"]
        .as_u64()
        .ok_or("scan budget needs a factor")?;
    let length = command.chars().count();
    let scanned = SCANNED.get();
    Ok(json!({
        "result": result,
        "scan_within_budget": u64::try_from(scanned).is_ok_and(|scanned| {
            u64::try_from(length).is_ok_and(|length| scanned <= factor.saturating_mul(length))
        }),
        "scan_observed": scanned >= length,
    }))
}

/// `command_matching`, `command_matching_heredoc` and `command_matching_uv` rows.
pub fn command_matching(row: &Value) -> Result<Value, String> {
    let call = Call::read(row, &[MATCHING, HEREDOC, UV])?;
    match call.function.as_str() {
        "command_patterns_match" => {
            let pattern = optional_pattern(&call.kwargs, "pattern")?;
            let not_pattern = optional_pattern(&call.kwargs, "not_pattern")?;
            let flag = |key: &str, absent: bool| {
                call.kwargs
                    .get(key)
                    .and_then(Value::as_bool)
                    .unwrap_or(absent)
            };
            let selector = CommandPatterns {
                pattern: pattern.as_ref(),
                not_pattern: not_pattern.as_ref(),
                mask_quoted: flag("mask_quoted", false),
                resolve_uv_run: flag("resolve_uv_run", true),
            };
            let command = call.text(0)?;
            SCANNED.set(0);
            let selection =
                command_patterns_match_with(command, &selector, CompiledPattern::search)
                    .map_err(|error| error.to_string())?;
            let result = Value::Bool(selection.selects());
            match row.get("scan_budget").filter(|budget| !budget.is_null()) {
                None => Ok(result),
                Some(budget) => scan_outcome(budget, command, result),
            }
        }
        "_selector_subjects" => Ok(
            match selector_subjects(call.text(0)?, call.flag(1)?, call.flag(2)?) {
                Some((subjects, exemption_text)) => json!([subjects, exemption_text]),
                None => Value::Null,
            },
        ),
        "executable_command_subjects" => Ok(json!(executable_command_subjects(
            call.text(0)?,
            LanguageBodies::Subjects
        ))),
        "mask_quoted_spans" => Ok(json!(mask_quoted_spans(call.text(0)?))),
        "_mask_quoted_command_boundaries" => {
            Ok(json!(mask_quoted_command_boundaries(call.text(0)?)))
        }
        "_resolve_substitutions" => {
            let depth = call.arg(1).as_u64().ok_or("depth needs an integer")?;
            let depth = usize::try_from(depth).map_err(|error| error.to_string())?;
            let mut correlations = strings(call.arg(2))?;
            let bodies = match call.text(3)? {
                "subjects" => LanguageBodies::Subjects,
                "data" => LanguageBodies::Data,
                other => return Err(format!("unknown language bodies {other}")),
            };
            resolve_substitutions(call.text(0)?, depth, &mut correlations, bodies)
                .map(|subjects| json!(subjects))
                .map_err(|_| "resolve_substitutions raised".to_owned())
        }
        "heredoc_free_text" => {
            let chars: Vec<char> = call.text(0)?.chars().collect();
            let bound = |index: usize| {
                call.arg(index)
                    .as_u64()
                    .and_then(|value| usize::try_from(value).ok())
                    .ok_or_else(|| format!("argument {index} needs an index"))
            };
            if call
                .arg(3)
                .as_array()
                .is_none_or(|heredocs| !heredocs.is_empty())
            {
                return Err("heredoc_free_text rows carry no heredoc bodies".to_owned());
            }
            Ok(json!(heredoc_free_text(&chars, bound(1)?, bound(2)?, &[])))
        }
        "classify_heredoc_execution" => {
            let tokens = probe_json::tokens(call.arg(0))?;
            let stages: Vec<Vec<String>> =
                serde_json::from_value(call.arg(2).clone()).map_err(|error| error.to_string())?;
            let language: Vec<bool> =
                serde_json::from_value(call.arg(3).clone()).map_err(|error| error.to_string())?;
            Ok(classify_heredoc_execution(&tokens, call.text(1)?, &stages, language).probe_json())
        }
        "_uv_run_argvs" => Ok(json!(uv_run_argvs(call.text(0)?, &strings(call.arg(1))?))),
        other => Err(format!("unrouted command matching function {other}")),
    }
}

/// `command_environment` and `command_matching_variables` rows.
pub fn command_environment(row: &Value) -> Result<Value, String> {
    // The environment controls include selector rows over the same commands.
    if row["entry"]
        .as_str()
        .is_some_and(|entry| entry.starts_with(MATCHING))
    {
        return command_matching(row);
    }
    let call = Call::read(row, &[ENVIRONMENT, VARIABLES])?;
    match call.function.as_str() {
        // Python answers False for a command that is not a string.
        "command_sets_environment" => Ok(Value::Bool(match (call.arg(0), call.arg(1)) {
            (Value::String(command), Value::String(variable)) => {
                command_sets_environment(command, variable)
            }
            _ => false,
        })),
        "_assignment_name" => Ok(json!(assignment_name(call.text(0)?))),
        "_literal_arithmetic" => Ok(Value::Bool(literal_arithmetic(call.text(0)?))),
        "initial_names" => Ok(names_json(&Names::initial())),
        "assignment_prefix" => Ok(json!(names(call.arg(0))?.assignment_prefix())),
        "expand_stage" => {
            let mut names = names(call.arg(1))?;
            Ok(json!(expand_stage(&strings(call.arg(0))?, &mut names)))
        }
        "_expand" => Ok(json!(expand(call.text(0)?, &names(call.arg(1))?))),
        other => Err(format!("unrouted environment function {other}")),
    }
}

/// Python's `if not pattern`: an absent or empty pattern is no pattern.
fn optional_pattern(
    kwargs: &Map<String, Value>,
    key: &str,
) -> Result<Option<CompiledPattern>, String> {
    match kwargs.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) if text.is_empty() => Ok(None),
        Some(Value::String(text)) => compile(text).map(Some).map_err(|error| error.to_string()),
        Some(other) => Err(format!("{key} needs a string, got {other}")),
    }
}
