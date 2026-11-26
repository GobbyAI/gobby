//! Canonical structured tool execution outcomes, ported from
//! `src/gobby/hooks/tool_outcomes.py`.
//!
//! Provider adapters expose several result shapes. This module reduces their
//! machine-readable fields to one tri-state contract over `serde_json` values.
//! Display text is deliberately excluded from inference.
//!
//! The port is pure: nothing here mutates its input. Where Python's
//! `normalize_tool_outcome` writes `tool_outcome` and `_tool_outcome_trust` into the
//! event it was given, [`normalize_tool_outcome`] returns those fields as
//! [`OutcomeWrites`] for the caller to apply.
//!
//! JSON text is read as Python's `json.loads` reads it. Before `serde_json` parses it,
//! bare `NaN`, `Infinity` and `-Infinity` outside string literals become `null`, a lone
//! surrogate escape inside one becomes U+FFFD, and a float literal (a number token with
//! `.`, `e` or `E`) of magnitude at least 2^63 becomes a string holding Python's repr of
//! it. `serde_json` would read that literal as the same `f64` as integer text beyond
//! `i64`; as a string it is no exit code, as Python's float is, and a canonical
//! provenance keeps Python's `str()` spelling of it.
//!
//! A truthy scalar canonical provenance is spelled as Python's `str()` spells it: a
//! string as is, an integer in decimal, `true` as `True`, and a float in Python's repr.
//!
//! Native answers where Python's differ:
//! - bracket-leading text that `serde_json` refuses for its nesting depth or for a
//!   number beyond `f64`, both of which Python parses (or, very deep, raises
//!   `RecursionError` on), fails a raw result closed as `raw_result.unparsed_container`
//!   unless an explicit top-level success flag decides it; an event's own output field
//!   holding such text carries no signal;
//! - a non-finite number reads as null, so `"error": NaN` is no error and a `NaN`
//!   `isError` falls through to `is_error`;
//! - a lone surrogate Python keeps in a `str` surfaces as U+FFFD;
//! - a null `isError` falls through to `is_error`, and the signal names the field that
//!   supplied the bool;
//! - an integer exit code outside `i64` still decides the outcome, but the outcome
//!   carries no exit code; in an already parsed value, which keeps no raw text, an
//!   integral `f64` of magnitude at least 2^63 reads as such an integer, where Python
//!   holding a float reads no exit code;
//! - a canonical status whose `provenance` is a non-empty mapping or list takes the
//!   path, not Python's `str()` of the value; integer text beyond `u64` or below `i64`
//!   reaches a provenance as an `f64` and is spelled as Python spells that float, not as
//!   Python's digits.

use std::borrow::Cow;

use serde_json::{Map, Value};

const EXIT_CODE_FIELDS: [&str; 3] = ["exitCode", "exit_code", "returncode"];
const FAILURE_STATUSES: [&str; 3] = ["error", "failed", "failure"];
const SUCCESS_STATUSES: [&str; 3] = ["ok", "succeeded", "success"];
const TERMINAL_ONLY_STATUSES: [&str; 6] = [
    "complete",
    "completed",
    "inprogress",
    "in_progress",
    "pending",
    "running",
];
const OUTPUT_WRAPPER_FIELDS: [&str; 8] = [
    "structuredContent",
    "structured_content",
    "result",
    "content",
    "contentItems",
    "content_items",
    "output",
    "value",
];
const CONTENT_TEXT_FIELDS: [&str; 2] = ["text", "content"];
const TEXT_BLOCK_TYPES: [&str; 3] = ["text", "inputtext", "input_text"];
const WRAPPER_TOOL_NAMES: [&str; 4] = ["exec", "functions.exec", "wait", "functions.wait"];
const OUTPUT_FIELDS: [&str; 4] = [
    "tool_output",
    "tool_result",
    "tool_response",
    "contentItems",
];
const TOOL_NAME_FIELDS: [&str; 3] = ["_original_tool_name", "original_tool_name", "tool_name"];
const MAX_OUTCOME_DEPTH: usize = 10;
const PROVIDER_CONTRACT: &str = "provider_contract";
const DEFAULT_EXPLICIT_PROVENANCE: &str = "adapter.explicit_tool_outcome";
const HOOK_EVENT_PROVENANCE: &str = "hook_event.metadata.is_failure";
/// 2^63: the smallest magnitude an `f64` integer outside `i64` can have.
const I64_MAGNITUDE: f64 = 9_223_372_036_854_775_808.0;

/// Canonical tool execution state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolOutcomeStatus {
    /// `"succeeded"`.
    Succeeded,
    /// `"failed"`.
    Failed,
    /// `"unknown"`.
    Unknown,
}

impl ToolOutcomeStatus {
    /// The wire value.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Unknown => "unknown",
        }
    }

    /// The status a wire value names exactly, case included.
    fn from_wire(value: &str) -> Option<Self> {
        match value {
            "succeeded" => Some(Self::Succeeded),
            "failed" => Some(Self::Failed),
            "unknown" => Some(Self::Unknown),
            _ => None,
        }
    }
}

/// Machine-derived tool outcome plus its strongest source signal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolOutcome {
    /// The tri-state status.
    pub status: ToolOutcomeStatus,
    /// The exit code of the deciding signal, when it carried one within `i64`.
    pub exit_code: Option<i64>,
    /// Where the deciding signal came from.
    pub provenance: Option<String>,
}

impl ToolOutcome {
    fn new(status: ToolOutcomeStatus, provenance: Option<String>) -> Self {
        Self {
            status,
            exit_code: None,
            provenance,
        }
    }

    /// `Some(true)` for succeeded, `Some(false)` for failed, `None` for unknown.
    pub fn succeeded(&self) -> Option<bool> {
        match self.status {
            ToolOutcomeStatus::Succeeded => Some(true),
            ToolOutcomeStatus::Failed => Some(false),
            ToolOutcomeStatus::Unknown => None,
        }
    }

    /// The stored form, Python's `ToolOutcome.to_dict`: `status`, then `exit_code` and
    /// `provenance` only when present.
    pub fn to_value(&self) -> Value {
        let mut stored = Map::new();
        stored.insert("status".into(), self.status.as_str().into());
        if let Some(code) = self.exit_code {
            stored.insert("exit_code".into(), code.into());
        }
        if let Some(provenance) = &self.provenance {
            stored.insert("provenance".into(), provenance.as_str().into());
        }
        Value::Object(stored)
    }

    /// The replay form, Python's `dataclasses.asdict`: all three keys, absent ones null.
    pub fn to_replay_value(&self) -> Value {
        serde_json::json!({
            "status": self.status.as_str(),
            "exit_code": self.exit_code,
            "provenance": self.provenance,
        })
    }
}

/// The fields `normalize_tool_outcome` writes into its event, for the caller to apply.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct OutcomeWrites {
    /// The stored-form outcome written under `tool_outcome`, when one is written.
    pub tool_outcome: Option<Value>,
    /// Whether `_tool_outcome_trust` is set to `"provider_contract"`.
    pub provider_contract_trust: bool,
}

impl OutcomeWrites {
    /// Write these fields into `data`, as Python's mutating call does.
    pub fn apply(&self, data: &mut Map<String, Value>) {
        if self.provider_contract_trust {
            data.insert("_tool_outcome_trust".into(), PROVIDER_CONTRACT.into());
        }
        if let Some(outcome) = &self.tool_outcome {
            data.insert("tool_outcome".into(), outcome.clone());
        }
    }
}

/// The outcome of [`normalize_tool_outcome`] and the fields it writes.
#[derive(Debug, Clone, PartialEq)]
pub struct NormalizedOutcome {
    /// The resolved outcome.
    pub outcome: ToolOutcome,
    /// The fields Python would have written into the event.
    pub writes: OutcomeWrites,
}

/// Signal strength, strongest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Trust {
    ProviderContract,
    DirectResult,
    NestedResult,
}

/// A JSON integer that is not a bool: within `i64`, or beyond it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExitCode {
    Code(i64),
    OutOfRange,
}

impl ExitCode {
    fn code(self) -> Option<i64> {
        match self {
            Self::Code(code) => Some(code),
            Self::OutOfRange => None,
        }
    }

    fn is_zero(self) -> bool {
        self == Self::Code(0)
    }
}

#[derive(Debug, Clone)]
struct Signal {
    succeeded: bool,
    provenance: String,
    trust: Trust,
    exit_code: Option<ExitCode>,
}

impl Signal {
    fn new(succeeded: bool, provenance: String, trust: Trust) -> Self {
        Self {
            succeeded,
            provenance,
            trust,
            exit_code: None,
        }
    }
}

#[derive(Debug, Default)]
struct Signals {
    found: Vec<Signal>,
    /// The first terminal-only status seen, used when no signal decides.
    unknown_provenance: Option<String>,
    /// Container text that Python parses and `serde_json` refused was walked past.
    refused_container: bool,
}

fn is_python_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// Python's `str.strip()`: Unicode whitespace plus U+001C to U+001F.
fn python_strip(value: &str) -> &str {
    value.trim_matches(is_python_space)
}

/// A JSON integer as Python reads one. `serde_json` reads integer text beyond u64 or
/// below i64 as an `f64`, so an integral `f64` of at least 2^63 in magnitude is such
/// an integer; any other `f64` is a Python float.
fn integer(value: &Value) -> Option<ExitCode> {
    let Value::Number(number) = value else {
        return None;
    };
    if let Some(code) = number.as_i64() {
        return Some(ExitCode::Code(code));
    }
    if number.is_u64() {
        return Some(ExitCode::OutOfRange);
    }
    number
        .as_f64()
        .filter(|float| float.fract() == 0.0 && float.abs() >= I64_MAGNITUDE)
        .map(|_| ExitCode::OutOfRange)
}

/// `isError`, or `is_error` when `isError` is absent or null, with the field's name.
fn is_error_alias(value: &Map<String, Value>) -> Option<(&'static str, &Value)> {
    match value.get("isError") {
        Some(camel) if !camel.is_null() => Some(("isError", camel)),
        _ => value.get("is_error").map(|snake| ("is_error", snake)),
    }
}

fn normalized_tool_name(data: &Map<String, Value>) -> String {
    TOOL_NAME_FIELDS
        .iter()
        .find_map(|field| {
            data.get(*field)
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
        })
        .map(|name| python_strip(name).to_lowercase())
        .unwrap_or_default()
}

/// What a string holds when read as JSON container text.
enum ContainerText {
    /// A JSON object or array.
    Parsed(Value),
    /// Not container text, to Python as well.
    Plain,
    /// Bracket-leading text that Python parses and `serde_json` refuses.
    Refused,
}

/// `serde_json` refusals of text Python's `json.loads` accepts: nesting past its depth
/// limit, and a number beyond `f64` (Python reads a float as infinity, an integer as a
/// big int).
const REFUSALS_PYTHON_ACCEPTS: [&str; 2] = ["recursion limit exceeded", "number out of range"];

/// A JSON object or array held in a string, read as Python reads it.
fn parse_json_container(value: &Value) -> ContainerText {
    let Some(stripped) = value.as_str().map(python_strip) else {
        return ContainerText::Plain;
    };
    if !stripped.starts_with(['[', '{']) {
        return ContainerText::Plain;
    }
    match serde_json::from_str::<Value>(&python_json_spellings(stripped)) {
        Ok(parsed) if parsed.is_object() || parsed.is_array() => ContainerText::Parsed(parsed),
        Ok(_) => ContainerText::Plain,
        Err(error) => {
            let reason = error.to_string();
            if REFUSALS_PYTHON_ACCEPTS
                .iter()
                .any(|refusal| reason.starts_with(refusal))
            {
                ContainerText::Refused
            } else {
                ContainerText::Plain
            }
        }
    }
}

/// The UTF-16 unit of a `\uXXXX` escape starting at `at`.
fn unicode_escape(bytes: &[u8], at: usize) -> Option<u16> {
    let [b'\\', b'u', hex @ ..] = bytes.get(at..at + 6)? else {
        return None;
    };
    hex.iter().try_fold(0u16, |unit, digit| {
        let nibble = (*digit as char).to_digit(16)?;
        Some(unit << 4 | nibble as u16)
    })
}

/// Python's `repr` of a float: the shortest round-trip digits, positional with at least
/// one fractional digit for a decimal exponent from -4 to 15, otherwise scientific with
/// a signed exponent of at least two digits.
fn python_float_repr(float: f64) -> String {
    if !float.is_finite() {
        return match (float.is_nan(), float.is_sign_negative()) {
            (true, _) => "nan".into(),
            (false, true) => "-inf".into(),
            (false, false) => "inf".into(),
        };
    }
    let scientific = format!("{float:e}");
    let (mantissa, exponent) = scientific
        .split_once('e')
        .expect("a finite float formats with an exponent");
    let exponent: i32 = exponent.parse().expect("the exponent is decimal");
    if (-4..16).contains(&exponent) {
        let positional = float.to_string();
        return if positional.contains('.') {
            positional
        } else {
            format!("{positional}.0")
        };
    }
    let sign = if exponent < 0 { '-' } else { '+' };
    format!("{mantissa}e{sign}{:02}", exponent.unsigned_abs())
}

/// A valid JSON float literal (a number token with `.`, `e` or `E`) whose finite value
/// has a magnitude of at least 2^63, the range where `serde_json` gives integer text
/// beyond `i64` the same `f64`.
fn integral_range_float_literal(token: &str) -> Option<f64> {
    if !token.contains(['.', 'e', 'E']) {
        return None;
    }
    serde_json::from_str::<f64>(token)
        .ok()
        .filter(|float| float.abs() >= I64_MAGNITUDE)
}

/// Rewrites the spellings Python's `json.loads` accepts and `serde_json` refuses or reads
/// differently: bare `NaN`, `Infinity` and `-Infinity` outside string literals become
/// `null`, a float literal of magnitude at least 2^63 outside them becomes a string of
/// its Python repr, and a lone surrogate escape inside one becomes `�`. Everything else
/// is copied unchanged.
fn python_json_spellings(text: &str) -> Cow<'_, str> {
    const TOKENS: [&[u8]; 3] = [b"-Infinity", b"Infinity", b"NaN"];
    let bytes = text.as_bytes();
    let mut rewritten = String::new();
    let mut copied = 0;
    let mut replace = |start: usize, end: usize, with: &str| {
        rewritten.push_str(&text[copied..start]);
        rewritten.push_str(with);
        copied = end;
    };
    let mut in_string = false;
    let mut at = 0;
    while at < bytes.len() {
        if !in_string {
            if let Some(token) = TOKENS.iter().find(|token| bytes[at..].starts_with(token)) {
                replace(at, at + token.len(), "null");
                at += token.len();
            } else if bytes[at] == b'-' || bytes[at].is_ascii_digit() {
                let end = bytes[at..]
                    .iter()
                    .position(|byte| {
                        !matches!(byte, b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E')
                    })
                    .map_or(bytes.len(), |length| at + length);
                if let Some(float) = integral_range_float_literal(&text[at..end]) {
                    replace(at, end, &format!("\"{}\"", python_float_repr(float)));
                }
                at = end;
            } else {
                in_string = bytes[at] == b'"';
                at += 1;
            }
            continue;
        }
        match bytes[at] {
            b'"' => {
                in_string = false;
                at += 1;
            }
            b'\\' => match unicode_escape(bytes, at) {
                Some(0xD800..=0xDBFF)
                    if unicode_escape(bytes, at + 6)
                        .is_some_and(|low| (0xDC00..=0xDFFF).contains(&low)) =>
                {
                    at += 12;
                }
                Some(0xD800..=0xDFFF) => {
                    replace(at, at + 6, "\\ufffd");
                    at += 6;
                }
                Some(_) => at += 6,
                None => at += 2,
            },
            _ => at += 1,
        }
    }
    // A replacement always ends past byte 0, so `copied` is 0 only when none was made.
    if copied == 0 {
        return Cow::Borrowed(text);
    }
    rewritten.push_str(&text[copied..]);
    Cow::Owned(rewritten)
}

fn canonical_signal(value: &Map<String, Value>, path: &str, trust: Trust) -> Option<Signal> {
    let status = python_strip(value.get("status")?.as_str()?).to_lowercase();
    let succeeded = match status.as_str() {
        "succeeded" => true,
        "failed" => false,
        _ => return None,
    };
    let provenance = value
        .get("provenance")
        .and_then(python_scalar_str)
        .unwrap_or_else(|| format!("{path}.status"));
    Some(Signal::new(succeeded, provenance, trust))
}

/// Python's `str()` of a truthy scalar; `None` for a falsy value, a mapping or a list.
fn python_scalar_str(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()).filter(|text| !text.is_empty()),
        Value::Bool(true) => Some("True".into()),
        Value::Number(number) if number.is_f64() => number
            .as_f64()
            .filter(|float| *float != 0.0)
            .map(python_float_repr),
        Value::Number(number) => Some(number.to_string()).filter(|digits| digits != "0"),
        _ => None,
    }
}

fn collect_mapping_signals(
    value: &Map<String, Value>,
    path: &str,
    signals: &mut Signals,
    trust: Trust,
) {
    if let Some(mut canonical) = canonical_signal(value, path, trust) {
        canonical.exit_code = value.get("exit_code").and_then(integer);
        signals.found.push(canonical);
    }

    for field in EXIT_CODE_FIELDS {
        if let Some(code) = value.get(field).and_then(integer) {
            let mut signal = Signal::new(code.is_zero(), format!("{path}.{field}"), trust);
            signal.exit_code = Some(code);
            signals.found.push(signal);
            break;
        }
    }

    if let Some((field, Value::Bool(is_error))) = is_error_alias(value) {
        signals
            .found
            .push(Signal::new(!is_error, format!("{path}.{field}"), trust));
    }

    if let Some(Value::Bool(success)) = value.get("success") {
        signals
            .found
            .push(Signal::new(*success, format!("{path}.success"), trust));
    }

    if let Some(Value::String(status)) = value.get("status") {
        let normalized = python_strip(status).to_lowercase();
        let status = normalized.as_str();
        if FAILURE_STATUSES.contains(&status) {
            signals
                .found
                .push(Signal::new(false, format!("{path}.status"), trust));
        } else if SUCCESS_STATUSES.contains(&status) {
            signals
                .found
                .push(Signal::new(true, format!("{path}.status"), trust));
        } else if TERMINAL_ONLY_STATUSES.contains(&status) && signals.unknown_provenance.is_none() {
            signals.unknown_provenance = Some(format!("{path}.status:{status}"));
        }
    }
}

fn collect_output_signals(
    value: &Value,
    path: &str,
    signals: &mut Signals,
    trust: Trust,
    depth: usize,
) {
    if depth >= MAX_OUTCOME_DEPTH {
        return;
    }

    match parse_json_container(value) {
        ContainerText::Parsed(parsed) => {
            collect_output_signals(&parsed, &format!("{path}.json"), signals, trust, depth + 1);
            return;
        }
        ContainerText::Refused => {
            signals.refused_container = true;
            return;
        }
        ContainerText::Plain => {}
    }

    match value {
        Value::Object(map) => {
            collect_mapping_signals(map, path, signals, trust);
            for field in OUTPUT_WRAPPER_FIELDS {
                if let Some(nested) = map.get(field).filter(|nested| !nested.is_null()) {
                    collect_output_signals(
                        nested,
                        &format!("{path}.{field}"),
                        signals,
                        Trust::NestedResult,
                        depth + 1,
                    );
                }
            }
            let is_text_block = map
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(|block_type| {
                    TEXT_BLOCK_TYPES.contains(&block_type.to_lowercase().as_str())
                });
            if is_text_block
                && let Some((field, text)) = CONTENT_TEXT_FIELDS
                    .iter()
                    .find_map(|field| map.get(*field).map(|text| (*field, text)))
            {
                collect_output_signals(
                    text,
                    &format!("{path}.{field}"),
                    signals,
                    Trust::NestedResult,
                    depth + 1,
                );
            }
        }
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                collect_output_signals(
                    item,
                    &format!("{path}[{index}]"),
                    signals,
                    Trust::NestedResult,
                    depth + 1,
                );
            }
        }
        _ => {}
    }
}

/// The signal of the strongest trust with this direction, preferring one with an exit
/// code.
fn deciding(signals: &[Signal], trust: Trust, succeeded: bool) -> Option<&Signal> {
    let mut matching = signals
        .iter()
        .filter(|signal| signal.trust == trust && signal.succeeded == succeeded);
    let first = matching.clone().next();
    matching.find(|signal| signal.exit_code.is_some()).or(first)
}

fn resolve_outcome(signals: &Signals) -> ToolOutcome {
    let Some(strongest) = signals.found.iter().map(|signal| signal.trust).min() else {
        return ToolOutcome::new(
            ToolOutcomeStatus::Unknown,
            signals.unknown_provenance.clone(),
        );
    };
    let failed = deciding(&signals.found, strongest, false);
    let succeeded = deciding(&signals.found, strongest, true);
    let (status, signal) = match (failed, succeeded) {
        (Some(failed), Some(succeeded)) => {
            return ToolOutcome::new(
                ToolOutcomeStatus::Unknown,
                Some(format!(
                    "conflicting_outcomes:{}|{}",
                    failed.provenance, succeeded.provenance
                )),
            );
        }
        (Some(failed), None) => (ToolOutcomeStatus::Failed, failed),
        (None, Some(succeeded)) => (ToolOutcomeStatus::Succeeded, succeeded),
        (None, None) => unreachable!("the strongest trust comes from a signal"),
    };
    ToolOutcome {
        status,
        exit_code: signal.exit_code.and_then(ExitCode::code),
        provenance: Some(signal.provenance.clone()),
    }
}

/// Derive a canonical outcome from an event's structured result fields.
///
/// An empty `provenance` counts as none, as Python's `provenance or ...` does.
pub fn normalize_tool_outcome(
    data: &Map<String, Value>,
    explicit_success: Option<bool>,
    provenance: Option<&str>,
) -> NormalizedOutcome {
    normalize_reporting_refusals(data, explicit_success, provenance).0
}

/// [`normalize_tool_outcome`], plus whether the walk passed refused container text.
fn normalize_reporting_refusals(
    data: &Map<String, Value>,
    explicit_success: Option<bool>,
    provenance: Option<&str>,
) -> (NormalizedOutcome, bool) {
    let mut signals = Signals::default();
    let mut writes = OutcomeWrites::default();

    if let Some(Value::Object(existing)) = data.get("tool_outcome") {
        if data.get("_tool_outcome_locked") == Some(&Value::Bool(true)) {
            let outcome = outcome_from_map(data);
            return (NormalizedOutcome { outcome, writes }, false);
        }
        let trust =
            if data.get("_tool_outcome_trust").and_then(Value::as_str) == Some(PROVIDER_CONTRACT) {
                Trust::ProviderContract
            } else {
                Trust::DirectResult
            };
        collect_mapping_signals(existing, "tool_outcome", &mut signals, trust);
    }

    let tool_name = normalized_tool_name(data);
    let wrapper_tool = WRAPPER_TOOL_NAMES.contains(&tool_name.as_str());
    let event_start = signals.found.len();
    collect_mapping_signals(data, "event", &mut signals, Trust::DirectResult);
    if wrapper_tool {
        // A wrapper's own success says nothing about the wrapped call; keep failures.
        let event_signals = signals.found.split_off(event_start);
        signals
            .found
            .extend(event_signals.into_iter().filter(|signal| !signal.succeeded));
    }

    let output = OUTPUT_FIELDS.iter().find_map(|field| {
        data.get(*field)
            .filter(|value| !value.is_null())
            .map(|value| (*field, value))
    });
    if let Some((field, value)) = output {
        let trust = if wrapper_tool {
            Trust::NestedResult
        } else {
            Trust::DirectResult
        };
        collect_output_signals(value, field, &mut signals, trust, 0);
    }

    let base_provenance = provenance
        .filter(|provenance| !provenance.is_empty())
        .unwrap_or(DEFAULT_EXPLICIT_PROVENANCE);
    let mut explicit_success = explicit_success;
    let mut explicit_provenance = base_provenance.to_string();
    // A successful provider hook proves transport completion. Gobby MCP tools can still
    // return a failed semantic payload. Third-party domain data does not follow Gobby's
    // result contract (a query can return failed jobs).
    if explicit_success == Some(true)
        && let Some((_, value)) = output
        && (tool_name == "call_tool" || tool_name.starts_with("mcp__gobby__"))
        && classify_raw_tool_result(value).succeeded() == Some(false)
    {
        explicit_success = Some(false);
        explicit_provenance = format!("{base_provenance}.mcp_payload_failure");
    }

    if let Some(explicit) = explicit_success {
        let matching_exit = signals
            .found
            .iter()
            .find(|signal| signal.succeeded == explicit && signal.exit_code.is_some())
            .and_then(|signal| signal.exit_code);
        let mut signal = Signal::new(explicit, explicit_provenance, Trust::ProviderContract);
        signal.exit_code = matching_exit;
        signals.found.push(signal);
        writes.provider_contract_trust = true;
    }

    let outcome = resolve_outcome(&signals);
    writes.tool_outcome = Some(outcome.to_value());
    (
        NormalizedOutcome { outcome, writes },
        signals.refused_container,
    )
}

/// An error field is present; absent, null, `""` and `{}` are a plain field.
fn reports_error(payload: &Map<String, Value>) -> bool {
    match payload.get("error") {
        None | Some(Value::Null) => false,
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
        Some(_) => true,
    }
}

/// Success false, `isError` true or a present error, unless success is explicitly true.
fn reports_failure(payload: &Value) -> bool {
    let Value::Object(payload) = payload else {
        return false;
    };
    let success = payload.get("success");
    success != Some(&Value::Bool(true))
        && (success == Some(&Value::Bool(false))
            || is_error_alias(payload).is_some_and(|(_, value)| value == &Value::Bool(true))
            || reports_error(payload))
}

/// How the structuredContent, or the single JSON text block, of an MCP wrapper reads.
#[derive(PartialEq)]
enum WrappedBody {
    Fails,
    Refused,
    Other,
}

fn wrapped_body(output: &Map<String, Value>) -> WrappedBody {
    let body = output
        .get("structuredContent")
        .or_else(|| output.get("structured_content"));
    if let Some(body @ Value::Object(_)) = body {
        return if reports_failure(body) {
            WrappedBody::Fails
        } else {
            WrappedBody::Other
        };
    }
    let is_wrapper = output.contains_key("isError") || output.contains_key("is_error");
    let text = match output.get("content") {
        Some(Value::Array(blocks)) if is_wrapper && blocks.len() == 1 => {
            blocks[0].as_object().and_then(|block| block.get("text"))
        }
        _ => None,
    };
    match text.map(parse_json_container) {
        Some(ContainerText::Parsed(body)) if reports_failure(&body) => WrappedBody::Fails,
        Some(ContainerText::Refused) => WrappedBody::Refused,
        _ => WrappedBody::Other,
    }
}

/// Classify a proxy result through the canonical structured authority. JSON null is a
/// missing result.
pub fn classify_raw_tool_result(result: &Value) -> ToolOutcome {
    if result.is_null() {
        return ToolOutcome::new(ToolOutcomeStatus::Failed, Some("raw_result.missing".into()));
    }

    // An explicit success flag is authoritative either way. Without one, any explicit
    // failure, at the top level or in a wrapper's body, wins over success signals beside
    // it (for example exit_code 0 or isError false).
    let object = result.as_object();
    let explicit_success =
        object.is_some_and(|output| output.get("success") == Some(&Value::Bool(true)));
    let mut refused = false;
    if let Some(output) = object
        && !explicit_success
    {
        let body = wrapped_body(output);
        let failure = if output.get("success") == Some(&Value::Bool(false)) {
            Some("raw_result.success")
        } else if reports_error(output) {
            Some("raw_result.error")
        } else if body == WrappedBody::Fails {
            Some("raw_result.wrapped_failure")
        } else {
            None
        };
        if let Some(provenance) = failure {
            return ToolOutcome::new(ToolOutcomeStatus::Failed, Some(provenance.into()));
        }
        refused = body == WrappedBody::Refused;
    }

    let mut data = Map::new();
    data.insert("tool_output".into(), result.clone());
    let (normalized, walk_refused) = normalize_reporting_refusals(&data, None, None);
    let outcome = normalized.outcome;
    if outcome.status == ToolOutcomeStatus::Failed {
        return outcome;
    }
    // Conflicting signals carry an explicit failure, which wins over any success except
    // an explicit success flag.
    if !explicit_success
        && outcome
            .provenance
            .as_deref()
            .is_some_and(|provenance| provenance.starts_with("conflicting_outcomes:"))
    {
        return ToolOutcome::new(ToolOutcomeStatus::Failed, outcome.provenance);
    }
    // Text the walk could not read may hold the failure Python would find there; only an
    // explicit success flag outranks it.
    if !explicit_success && (refused || walk_refused) {
        return ToolOutcome::new(
            ToolOutcomeStatus::Failed,
            Some("raw_result.unparsed_container".into()),
        );
    }
    if outcome.status == ToolOutcomeStatus::Succeeded {
        return outcome;
    }

    // Internal tools routinely return payload mappings without a success flag, while
    // external SDKs may return plain strings. Reaching a non-null result with no
    // structural failure signal is the established success contract.
    ToolOutcome::new(
        ToolOutcomeStatus::Succeeded,
        Some("raw_result.default_success".into()),
    )
}

fn outcome_from_map(data: &Map<String, Value>) -> ToolOutcome {
    let unknown = ToolOutcome::new(ToolOutcomeStatus::Unknown, None);
    let Some(Value::Object(stored)) = data.get("tool_outcome") else {
        return unknown;
    };
    let Some(status) = stored
        .get("status")
        .and_then(Value::as_str)
        .and_then(ToolOutcomeStatus::from_wire)
    else {
        return unknown;
    };
    ToolOutcome {
        status,
        exit_code: stored
            .get("exit_code")
            .and_then(integer)
            .and_then(ExitCode::code),
        provenance: stored
            .get("provenance")
            .and_then(Value::as_str)
            .map(str::to_string),
    }
}

/// Read a normalized outcome from an event, failing closed to unknown.
pub fn tool_outcome_from_data(data: &Value) -> ToolOutcome {
    match data {
        Value::Object(map) => outcome_from_map(map),
        _ => ToolOutcome::new(ToolOutcomeStatus::Unknown, None),
    }
}

/// The canonical outcome of an after-tool event, read without writing the event.
///
/// A provider failure is authoritative. Provider success proves transport completion;
/// Gobby MCP payload failure can still make the semantic call fail. Other result-body
/// signals, including a stale `is_error`, stay subordinate.
pub fn hook_event_tool_outcome(data: &Value, metadata: &Value) -> ToolOutcome {
    let explicit_success = metadata
        .get("is_failure")
        .and_then(Value::as_bool)
        .map(|is_failure| !is_failure);
    let empty = Map::new();
    let data = data.as_object().unwrap_or(&empty);
    let provenance = explicit_success.map(|_| HOOK_EVENT_PROVENANCE);
    normalize_tool_outcome(data, explicit_success, provenance).outcome
}
