//! Shell output and definitive validation outcomes of one tool result.
//!
//! Ports `gobby.tasks.transcript_outcomes` (transcript_outcomes.py:28-55, 204-369).
//!
//! D33 differences: the walk reaches depth [`MAX_WALK_DEPTH`] (Python stops at 8) and a value
//! past it makes the answer unknown or the output incomplete; output is never cut (Python
//! keeps 16,000 code points).
//!
//! Map order is significant: the walk visits object values in the map's own order, which
//! decides whose exit code, `success` or `status` wins, the order and deduplication of the
//! extracted output, and where `toolUseResult` lands. Python
//! walks dicts in insertion order; serde_json matches that only with its `preserve_order`
//! feature, which gobby-sessions enables for the whole build.

use std::collections::HashSet;
use std::ops::ControlFlow;
use std::sync::LazyLock;

use gobby_sessions::execution_chain::runner_outcomes::runner_reported_failures;
use gobby_sessions::transcripts::tool_activity::extract_result_metadata;
use regex::{Regex, RegexSet};
use serde_json::{Map, Value};

use crate::condition::helpers::paths::casefold;
use crate::normalize::pyre::py_strip;

const EXIT_CODE_KEYS: [&str; 2] = ["exit_code", "exitCode"];
const SUCCESS_STATUSES: [&str; 5] = ["completed", "ok", "passed", "success", "succeeded"];
const FAILURE_STATUSES: [&str; 3] = ["error", "failed", "failure"];
const HOOK_BLOCKING_ATTACHMENT: &str = "hook_blocking_error";
const TOOL_DENIAL_KIND_KEYS: [&str; 2] = ["toolDenialKind", "tool_denial_kind"];
/// Transcript sources whose contract flags every unexecuted tool call with `is_error`.
const DENIAL_FLAGGING_SOURCES: [&str; 1] = ["claude"];
/// The deepest value the walk visits, the same as serde_json's parse recursion limit
/// (transcript_outcomes.py:355 stops at 8).
pub const MAX_WALK_DEPTH: usize = 128;
/// The unknown reason when a value past [`MAX_WALK_DEPTH`] could decide the outcome.
const BEYOND_WALK: &str = "result nested beyond the walk limit";

/// A value past [`MAX_WALK_DEPTH`] came before the walk found its answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WalkExceeded;

/// Whether a tool call ran, as its result shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolExecution {
    Executed,
    /// A user rejection, permission denial or hook block.
    Unexecuted,
    /// A value past [`MAX_WALK_DEPTH`] could decide it.
    Unknown,
}

/// `_UNEXECUTED_TOOL_PATTERNS` (transcript_outcomes.py:46-53). Python's `\b` and `\S` are
/// spelled with Python's word and whitespace classes.
static UNEXECUTED_TOOL_PATTERNS: LazyLock<RegexSet> = LazyLock::new(|| {
    RegexSet::new([
        r"(?i)the user doesn't want to proceed with this tool use",
        r"(?i)the tool use was rejected",
        r"(?i)rule enforced by gobby(?:\z|[^\p{L}\p{N}_])",
        r"(?i)hook denied:",
        r"(?i)hook blocked this tool call",
        r"(?i)permission to use [^\s\x1c-\x1f]+ (?:has been )?denied",
    ])
    .expect("unexecuted tool patterns compile")
});

/// `_ERROR_EXIT_HEADER` used with `fullmatch` (transcript_outcomes.py:31).
static ERROR_EXIT_HEADER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\AExit code (-?\d+)\z").expect("exit header pattern compiles"));

static DECIMAL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A\p{Nd}\z").expect("decimal digit pattern compiles"));

/// `EvidenceOutcome` (transcript_outcomes.py:28).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EvidenceOutcome {
    Success,
    Failure,
    Unknown,
}

impl EvidenceOutcome {
    /// Python's literal: `"success"`, `"failure"` or `"unknown"`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Failure => "failure",
            Self::Unknown => "unknown",
        }
    }
}

/// `is_unexecuted_tool_result` (transcript_outcomes.py:204-239): whether a tool result shows
/// the call ran, never executed (a user rejection, permission denial or hook block), or is
/// undecidable because a value past [`MAX_WALK_DEPTH`] could decide it (D33).
///
/// `source` is the transcript provider; for one whose contract flags every unexecuted call
/// with `is_error`, an unflagged result ran even when it quotes denial text.
pub fn tool_execution(result: &Value, source: Option<&str>) -> ToolExecution {
    match find_exit_code(result) {
        Ok(Some(_)) => return ToolExecution::Executed,
        Ok(None) => {}
        Err(WalkExceeded) => return ToolExecution::Unknown,
    }
    let flagged = search(result, |value| {
        let Some(object) = value.as_object() else {
            return ControlFlow::Continue(());
        };
        let denial_kind = TOOL_DENIAL_KIND_KEYS.iter().any(|key| {
            object
                .get(*key)
                .and_then(Value::as_str)
                .is_some_and(|kind| !py_strip(kind).is_empty())
        });
        let attachment_blocked = object
            .get("attachment")
            .and_then(Value::as_object)
            .is_some_and(|attachment| is_hook_blocking(attachment.get("type")));
        if denial_kind || attachment_blocked || is_hook_blocking(object.get("type")) {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    });
    match flagged {
        Ok(Some(())) => return ToolExecution::Unexecuted,
        Ok(None) => {}
        Err(WalkExceeded) => return ToolExecution::Unknown,
    }
    // An unflagged result from a flagging source ran; its transport copy may quote denial
    // text without being one. Other parsers coerce a missing flag to false.
    let unflagged = result
        .get("tool_result")
        .and_then(Value::as_object)
        .is_some_and(|tool_result| tool_result.get("is_error") == Some(&Value::Bool(false)));
    if source.is_some_and(|source| DENIAL_FLAGGING_SOURCES.contains(&source)) && unflagged {
        return ToolExecution::Executed;
    }
    let (output, incomplete) = extract_output(result);
    if output.is_some_and(|output| UNEXECUTED_TOOL_PATTERNS.is_match(&output)) {
        ToolExecution::Unexecuted
    } else if incomplete {
        ToolExecution::Unknown
    } else {
        ToolExecution::Executed
    }
}

fn is_hook_blocking(kind: Option<&Value>) -> bool {
    kind.and_then(Value::as_str) == Some(HOOK_BLOCKING_ATTACHMENT)
}

/// `extract_output` (transcript_outcomes.py:242-279): the command output needed to classify
/// validation failures, and whether the walk skipped a value past [`MAX_WALK_DEPTH`].
///
/// Every distinct stripped string in walk order, joined by newlines, kept whole (D33: Python
/// keeps the head and tail of 16,000 code points). A result's `outcome_provenance` is
/// dropped, and of a provider `raw_json` record only its `toolUseResult` transport is kept,
/// less its copy of the tool result.
pub fn extract_output(result: &Value) -> (Option<String>, bool) {
    let prepared = prepare_output_source(result);
    let source = prepared.as_ref().unwrap_or(result);
    let mut parts: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut skipped = false;
    let _ = walk_values(source, 0, &mut skipped, &mut |value| {
        if let Some(text) = value.as_str().map(py_strip)
            && !text.is_empty()
            && seen.insert(text.to_owned())
        {
            parts.push(text.to_owned());
        }
        ControlFlow::<()>::Continue(())
    });
    ((!parts.is_empty()).then(|| parts.join("\n")), skipped)
}

/// The shallow copy `extract_output` walks, or `None` when the result is walked as given.
fn prepare_output_source(result: &Value) -> Option<Value> {
    let object = result.as_object()?;
    if !object.contains_key("outcome_provenance") && !object.contains_key("raw_json") {
        return None;
    }
    let mut copy: Map<String, Value> = object
        .iter()
        .filter(|(key, _)| *key != "outcome_provenance" && *key != "raw_json")
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    if let Some(raw_json) = object.get("raw_json") {
        let mut transport = raw_json
            .as_object()
            .and_then(|raw| raw.get("toolUseResult"))
            .cloned()
            .unwrap_or(Value::Null);
        let content = object
            .get("tool_result")
            .and_then(Value::as_object)
            .and_then(|tool_result| tool_result.get("content"))
            .and_then(Value::as_str)
            .filter(|content| !content.is_empty());
        if let (Some(content), Value::String(text)) = (content, &transport) {
            // A failed Claude Bash call's transport is "Error: " plus the result.
            let replaced = text.replacen(content, "", 1);
            let trimmed = replaced.strip_prefix("Error: ").unwrap_or(&replaced);
            transport = Value::String(trimmed.to_owned());
        }
        // Keeps an existing key's position, else appends, as Python's dict assignment does.
        copy.insert("toolUseResult".to_owned(), transport);
    }
    Some(Value::Object(copy))
}

/// `extract_outcome` (transcript_outcomes.py:282-326): classify one shell result as a
/// validation pass, failure, or unknown, with its exit code and, when unknown, why.
///
/// A runner failure summary in `output` wins when the aggregate status is untrustworthy or no
/// exit code exists. Otherwise the exit code decides, then the first object in walk order
/// carrying `success`, a known `status`, `is_error` or a non-empty `error`. A value past
/// [`MAX_WALK_DEPTH`] before the deciding one makes the outcome unknown (D33).
///
/// `output` must be the run's whole output: a runner failure line cut from it goes unseen.
pub fn extract_outcome(
    result: &Value,
    output: Option<&str>,
    aggregate_status_is_trustworthy: bool,
) -> (EvidenceOutcome, Option<i64>, Option<String>) {
    let found = find_exit_code(result);
    let exit_code = found.ok().flatten();
    if runner_reported_failures(output) && (!aggregate_status_is_trustworthy || exit_code.is_none())
    {
        return (EvidenceOutcome::Failure, exit_code, None);
    }
    let beyond_walk = || (EvidenceOutcome::Unknown, None, Some(BEYOND_WALK.to_owned()));
    if found.is_err() {
        return beyond_walk();
    }
    if let Some(code) = exit_code {
        let outcome = if code == 0 {
            EvidenceOutcome::Success
        } else {
            EvidenceOutcome::Failure
        };
        return (outcome, Some(code), None);
    }
    let decided = search(result, |value| match value.as_object() {
        Some(object) => {
            definitive_outcome(object).map_or(ControlFlow::Continue(()), ControlFlow::Break)
        }
        None => ControlFlow::Continue(()),
    });
    match decided {
        Ok(Some(outcome)) => return (outcome, None, None),
        Ok(None) => {}
        Err(WalkExceeded) => return beyond_walk(),
    }
    let reason = search(result, |value| {
        match value
            .as_object()
            .and_then(|object| object.get("unknown_reason"))
            .and_then(Value::as_str)
            .filter(|reason| !reason.is_empty())
        {
            Some(reason) => ControlFlow::Break(reason.to_owned()),
            None => ControlFlow::Continue(()),
        }
    });
    let reason = match reason {
        Ok(Some(reason)) => reason,
        Ok(None) => "missing definitive provider outcome".to_owned(),
        Err(WalkExceeded) => BEYOND_WALK.to_owned(),
    };
    (EvidenceOutcome::Unknown, None, Some(reason))
}

/// The per-object ladder of `extract_outcome` (transcript_outcomes.py:300-317).
fn definitive_outcome(object: &Map<String, Value>) -> Option<EvidenceOutcome> {
    let by_flag = |flag: bool| {
        if flag {
            EvidenceOutcome::Success
        } else {
            EvidenceOutcome::Failure
        }
    };
    if let Some(Value::Bool(success)) = object.get("success") {
        return Some(by_flag(*success));
    }
    if let Some(Value::String(status)) = object.get("status") {
        let normalized = casefold(py_strip(status));
        if SUCCESS_STATUSES.contains(&normalized.as_str()) {
            return Some(EvidenceOutcome::Success);
        }
        if FAILURE_STATUSES.contains(&normalized.as_str()) {
            return Some(EvidenceOutcome::Failure);
        }
    }
    if let Some(Value::Bool(is_error)) = object.get("is_error") {
        return Some(by_flag(!*is_error));
    }
    object
        .get("error")
        .is_some_and(|error| !falsy_error(error))
        .then_some(EvidenceOutcome::Failure)
}

/// `error in (None, "", False, [])` with Python equality: `0 == False` and `0.0 == False`.
fn falsy_error(error: &Value) -> bool {
    match error {
        Value::Null | Value::Bool(false) => true,
        Value::String(text) => text.is_empty(),
        Value::Array(items) => items.is_empty(),
        Value::Number(number) => number.as_f64() == Some(0.0),
        Value::Bool(true) | Value::Object(_) => false,
    }
}

/// `_find_exit_code` (transcript_outcomes.py:329-342): the first integer exit code in walk
/// order, from bash result metadata, `exit_code`/`exitCode`, or a Claude error header.
///
/// Python's `bool` is not an exit code; neither is a float. An integer beyond `i64` is
/// skipped (Python would return it). [`WalkExceeded`] when a value past [`MAX_WALK_DEPTH`]
/// comes first.
pub fn find_exit_code(result: &Value) -> Result<Option<i64>, WalkExceeded> {
    search(result, |value| {
        let Some(object) = value.as_object() else {
            return ControlFlow::Continue(());
        };
        let metadata = extract_result_metadata("bash", value, None);
        let candidates = std::iter::once(metadata.get("exit_code"))
            .chain(EXIT_CODE_KEYS.iter().map(|key| object.get(*key)))
            .filter_map(|candidate| candidate.and_then(Value::as_i64));
        match candidates.chain(error_header_exit_code(object)).next() {
            Some(code) => ControlFlow::Break(code),
            None => ControlFlow::Continue(()),
        }
    })
}

/// `_error_header_exit_code` (transcript_outcomes.py:345-351): Claude records a failed Bash
/// status only as the error content's first line, `Exit code N`.
fn error_header_exit_code(object: &Map<String, Value>) -> Option<i64> {
    if object.get("is_error") != Some(&Value::Bool(true)) {
        return None;
    }
    let content = object.get("content")?.as_str()?;
    let first_line = content.split_once('\n').map_or(content, |(line, _)| line);
    let captures = ERROR_EXIT_HEADER.captures(py_strip(first_line))?;
    parse_python_int(captures.get(1)?.as_str())
}

/// `int(text)` for `-?\d+` with Unicode decimal digits; `None` beyond `i64`.
fn parse_python_int(text: &str) -> Option<i64> {
    let (negative, digits) = match text.strip_prefix('-') {
        Some(digits) => (true, digits),
        None => (false, text),
    };
    let magnitude = digits.chars().try_fold(0i128, |value, ch| {
        value
            .checked_mul(10)?
            .checked_add(i128::from(decimal_value(ch)?))
    })?;
    i64::try_from(if negative { -magnitude } else { magnitude }).ok()
}

/// A Unicode decimal digit's value: each run of decimal digits is encoded contiguously from
/// 0 to 9, so the value is the offset into the run, modulo ten.
fn decimal_value(ch: char) -> Option<u32> {
    if let Some(value) = ch.to_digit(10) {
        return Some(value);
    }
    if !is_decimal(ch) {
        return None;
    }
    let mut offset = 0;
    let mut code = u32::from(ch);
    while let Some(previous) = code.checked_sub(1).and_then(char::from_u32) {
        if !is_decimal(previous) {
            break;
        }
        offset += 1;
        code -= 1;
    }
    Some(offset % 10)
}

fn is_decimal(ch: char) -> bool {
    let mut buffer = [0; 4];
    DECIMAL.is_match(ch.encode_utf8(&mut buffer))
}

/// `_walk_values` (transcript_outcomes.py:354-369): visit `value`, then object values in map
/// order, array items, and the JSON a string starting with `{` or `[` decodes to, down to
/// depth [`MAX_WALK_DEPTH`]. `visit` stops the walk by breaking.
///
/// A value past that depth, or an encoded string nested past serde_json's parse recursion
/// limit, is skipped and sets `skipped`.
fn walk_values<B>(
    value: &Value,
    depth: usize,
    skipped: &mut bool,
    visit: &mut impl FnMut(&Value) -> ControlFlow<B>,
) -> ControlFlow<B> {
    if depth > MAX_WALK_DEPTH {
        *skipped = true;
        return ControlFlow::Continue(());
    }
    visit(value)?;
    match value {
        Value::Object(object) => {
            for nested in object.values() {
                walk_values(nested, depth + 1, skipped, visit)?;
            }
        }
        Value::Array(items) => {
            for nested in items {
                walk_values(nested, depth + 1, skipped, visit)?;
            }
        }
        Value::String(text) if text.starts_with('{') || text.starts_with('[') => {
            match serde_json::from_str::<Value>(text) {
                Ok(decoded) => walk_values(&decoded, depth + 1, skipped, visit)?,
                // serde_json names this failure only in its message.
                Err(error) if error.to_string().starts_with("recursion limit exceeded") => {
                    *skipped = true;
                }
                Err(_) => {}
            }
        }
        _ => {}
    }
    ControlFlow::Continue(())
}

/// The first value `visit` breaks on, `None` from a complete walk, or [`WalkExceeded`] when
/// the walk skipped a value before finding one.
fn search<B>(
    value: &Value,
    mut visit: impl FnMut(&Value) -> ControlFlow<B>,
) -> Result<Option<B>, WalkExceeded> {
    let mut skipped = false;
    let found = walk_values(value, 0, &mut skipped, &mut visit);
    match found {
        _ if skipped => Err(WalkExceeded),
        ControlFlow::Break(found) => Ok(Some(found)),
        ControlFlow::Continue(()) => Ok(None),
    }
}
