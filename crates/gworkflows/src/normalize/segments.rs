//! Shell segment records and pipeline read escapes (`_normalization_segments.py`).

use super::ShellToken;
use super::commands::shell_command_name;
use super::navigation::Navigation;
use super::operands::shell_positional_args_after;
use super::shell::shell_positional_args;
use crate::matching::navigation::MAX_NARROW_SOURCE_LINES;
use regex::Regex;
use serde_json::{Map, Value};
use std::collections::BTreeSet;
use std::sync::LazyLock;

static REDIRECT_BEFORE_AMPERSAND: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A\d*(?:>>|[<>])\z").expect("redirect operator pattern"));
static FD_AFTER_AMPERSAND: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A(?:\d+|-)\z").expect("fd target pattern"));

/// One command between unquoted chain operators.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ShellSegment {
    pub(crate) tokens: Vec<ShellToken>,
    /// Each token's index in the split token list: Python's token identity.
    pub(crate) positions: Vec<usize>,
    pub(crate) separator_before: Option<String>,
    pub(crate) stderr_pipe: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SegmentKind {
    Read,
    Search,
    Write,
    Execute,
}

impl SegmentKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Search => "search",
            Self::Write => "write",
            Self::Execute => "execute",
        }
    }

    pub(crate) fn parse(kind: &str) -> Option<Self> {
        Some(match kind {
            "read" => Self::Read,
            "search" => Self::Search,
            "write" => Self::Write,
            "execute" => Self::Execute,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Confidence {
    #[default]
    High,
    Low,
}

impl Confidence {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::High => "high",
            Self::Low => "low",
        }
    }
}

/// What one segment does, mirroring Python's `_ShellSegmentMetadata` field for field.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ShellSegmentMetadata {
    pub(crate) kind: SegmentKind,
    pub(crate) paths: Vec<String>,
    pub(crate) write_paths: Vec<String>,
    pub(crate) extra: Option<Map<String, Value>>,
    pub(crate) repo_mutation: bool,
    pub(crate) confidence: Confidence,
    pub(crate) neutral_setup: bool,
    pub(crate) pure_gcode_navigation: bool,
    pub(crate) read_only_pipeline_filter: bool,
    /// Explicit proof for execute or nested segments; `None` uses the ordinary read kind.
    pub(crate) read_only: Option<bool>,
    /// An interpreter program fed through stdin, whose body may prove it read-only.
    pub(crate) stdin_program_interpreter: Option<String>,
    /// Literal write targets that surrounding untrusted interpreter code could redirect.
    pub(crate) unverified_write_scope: bool,
    pub(crate) cwd: Option<String>,
    pub(crate) loop_binding_variable: Option<String>,
    /// Absolute literal `name=/path` bindings from a leading bare-assignment segment.
    pub(crate) assignment_bindings: Vec<(String, String)>,
    pub(crate) shell_words: Vec<String>,
    pub(crate) shell_raw_words: Vec<String>,
    /// A trusted tool cwd is already literal; only the rebased operand expands.
    pub(crate) literal_path_root: Option<String>,
    /// Read operands of a segment classified as a write; navigation judges these.
    pub(crate) navigation_paths: Vec<String>,
}

const UNPROVEN_FLAGS: [&str; 4] = [
    "canonical_git_mutation",
    "canonical_formatter_mutation",
    "canonical_script_execution",
    "canonical_unresolved_execution",
];

/// Python truthiness of a JSON value.
pub(crate) fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|number| number != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(fields) => !fields.is_empty(),
    }
}

impl ShellSegmentMetadata {
    pub(crate) fn new(kind: SegmentKind) -> Self {
        Self {
            kind,
            paths: Vec::new(),
            write_paths: Vec::new(),
            extra: None,
            repo_mutation: false,
            confidence: Confidence::High,
            neutral_setup: false,
            pure_gcode_navigation: false,
            read_only_pipeline_filter: false,
            read_only: None,
            stdin_program_interpreter: None,
            unverified_write_scope: false,
            cwd: None,
            loop_binding_variable: None,
            assignment_bindings: Vec::new(),
            shell_words: Vec::new(),
            shell_raw_words: Vec::new(),
            literal_path_root: None,
            navigation_paths: Vec::new(),
        }
    }

    pub(crate) fn extra_flag(&self, name: &str) -> bool {
        self.extra
            .as_ref()
            .and_then(|extra| extra.get(name))
            .is_some_and(truthy)
    }

    pub(crate) fn proven_read_only(&self) -> bool {
        if self.repo_mutation
            || self.confidence != Confidence::High
            || UNPROVEN_FLAGS.iter().any(|flag| self.extra_flag(flag))
        {
            return false;
        }
        if let Some(read_only) = self.read_only {
            return read_only;
        }
        matches!(self.kind, SegmentKind::Read | SegmentKind::Search)
            || self.neutral_setup
            || self.pure_gcode_navigation
            || self.read_only_pipeline_filter
    }
}

/// Split tokenized shell input at unquoted chain operators.
pub(crate) fn split_shell_segments(tokens: &[ShellToken]) -> Vec<ShellSegment> {
    let mut segments = Vec::new();
    let mut current: Vec<ShellToken> = Vec::new();
    let mut positions: Vec<usize> = Vec::new();
    let mut separator_before: Option<String> = None;
    let mut stderr_pipe = false;
    for (index, token) in tokens.iter().enumerate() {
        let previous = index.checked_sub(1).map(|prior| &tokens[prior]);
        if token.value == "&"
            && !token.quoted
            && previous.is_some_and(|previous| !previous.quoted && previous.value == "|")
            && current.is_empty()
        {
            // The scanner keeps `|`, `&` for its other consumers; normalization treats
            // the pair as one pipe that carries stderr too.
            stderr_pipe = true;
            continue;
        }
        if token.value == "&"
            && !token.quoted
            && let (Some(previous), Some(following)) = (previous, tokens.get(index + 1))
            && !previous.quoted
            && REDIRECT_BEFORE_AMPERSAND.is_match(&previous.value)
            && FD_AFTER_AMPERSAND.is_match(&following.value)
        {
            current.push(token.clone());
            positions.push(index);
            continue;
        }
        if !token.quoted && matches!(token.value.as_str(), "&&" | "||" | ";" | "|" | "&" | "\n") {
            // Pipeline, conditional and background operators survive trailing newlines.
            if current.is_empty()
                && token.value == "\n"
                && matches!(separator_before.as_deref(), Some("|" | "&&" | "||" | "&"))
            {
                continue;
            }
            if !current.is_empty() {
                segments.push(ShellSegment {
                    tokens: std::mem::take(&mut current),
                    positions: std::mem::take(&mut positions),
                    separator_before: separator_before.clone(),
                    stderr_pipe,
                });
            }
            stderr_pipe = false;
            separator_before = Some(token.value.clone());
            continue;
        }
        current.push(token.clone());
        positions.push(index);
    }
    if !current.is_empty() {
        segments.push(ShellSegment {
            tokens: current,
            positions,
            separator_before,
            stderr_pipe,
        });
    }
    segments
}

fn closer_openers(closer: &str) -> &'static [&'static str] {
    match closer {
        "done" => &["for", "select", "while", "until"],
        "fi" => &["if"],
        "}" => &["{"],
        _ => &[],
    }
}

/// The opener of a compound stage that ends immediately before a pipe.
pub(crate) fn compound_stage_start(segments: &[ShellSegment], end: usize) -> usize {
    let mut pending: Vec<&str> = Vec::new();
    // Callers pass an existing segment. An index past the end (where Python would raise)
    // scans from the last segment instead of panicking.
    for (index, segment) in segments
        .iter()
        .enumerate()
        .take(end.saturating_add(1))
        .rev()
    {
        let prefixes: Vec<&str> = segment
            .tokens
            .iter()
            .take_while(|token| {
                !token.quoted
                    && matches!(
                        token.value.as_str(),
                        "done"
                            | "fi"
                            | "}"
                            | "for"
                            | "select"
                            | "while"
                            | "until"
                            | "if"
                            | "{"
                            | "do"
                            | "then"
                            | "else"
                    )
            })
            .map(|token| token.value.as_str())
            .collect();
        for word in prefixes.into_iter().rev() {
            if matches!(word, "done" | "fi" | "}") {
                pending.push(word);
            } else if let Some(&last) = pending.last()
                && closer_openers(last).contains(&word)
            {
                pending.pop();
            }
        }
        if pending.is_empty() {
            return index;
        }
    }
    end
}

/// Segment indices whose output a pipe carries into segment `index`.
pub(crate) fn pipeline_read_indices(segments: &[ShellSegment], index: usize) -> Vec<usize> {
    let mut indices = Vec::new();
    let mut prior = index.checked_sub(1);
    while let Some(end) = prior {
        // An index past the segments has no pipe into it; Python would raise.
        if segments
            .get(end + 1)
            .and_then(|segment| segment.separator_before.as_deref())
            != Some("|")
        {
            break;
        }
        let start = compound_stage_start(segments, end);
        indices.extend(start..=end);
        prior = start.checked_sub(1);
    }
    indices
}

const OUTPUT_CHANNELS: &str = "_canonical_source_read_output_channels";
const NAVIGATION_ACTION: &str = "canonical_code_navigation_action";

fn navigation_reads(scope: &Map<String, Value>) -> bool {
    matches!(
        scope.get(NAVIGATION_ACTION).and_then(Value::as_str),
        Some("read" | "search")
    )
}

/// Channels a source read writes to, defaulting to stdout. `None` when the stored
/// value is not a list of strings, which Python's `set()` would not accept either.
fn output_channels(scope: &Map<String, Value>) -> Option<BTreeSet<String>> {
    match scope.get(OUTPUT_CHANNELS) {
        None => Some(BTreeSet::from(["stdout".to_owned()])),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| item.as_str().map(str::to_owned))
            .collect(),
        Some(_) => None,
    }
}

fn exposed(scope: &Map<String, Value>, channels: &BTreeSet<String>) -> Map<String, Value> {
    let mut scope = scope.clone();
    if navigation_reads(&scope)
        && let Some(mut outputs) = output_channels(&scope)
        && outputs.contains("stdout")
    {
        outputs.extend(channels.iter().cloned());
        scope.insert(
            OUTPUT_CHANNELS.into(),
            Value::Array(outputs.into_iter().map(Value::String).collect()),
        );
    }
    scope
}

fn exposed_value(value: &Value, channels: &BTreeSet<String>) -> Value {
    match value {
        Value::Object(scope) => Value::Object(exposed(scope, channels)),
        other => other.clone(),
    }
}

/// A pipeline stage can expose source independently of its stdout: widen the output
/// channels of every navigation read that pipes into segment `index`.
pub(crate) fn mark_pipeline_read_escape(
    metadata: &mut [ShellSegmentMetadata],
    segments: &[ShellSegment],
    segment_metadata_positions: &[usize],
    index: usize,
    channels: &BTreeSet<String>,
) {
    for prior in pipeline_read_indices(segments, index) {
        let Some(&position) = segment_metadata_positions.get(prior) else {
            continue;
        };
        let Some(item) = metadata.get_mut(position) else {
            continue;
        };
        let Some(extra) = item.extra.as_ref().filter(|extra| !extra.is_empty()) else {
            continue;
        };
        let mut extra = if navigation_reads(extra) {
            exposed(extra, channels)
        } else {
            extra.clone()
        };
        if let Some(deferred) = extra.get("_canonical_deferred_source_read") {
            let deferred = exposed_value(deferred, channels);
            extra.insert("_canonical_deferred_source_read".into(), deferred);
        }
        if let Some(Value::Array(records)) = extra.get("_canonical_pending_source_reads") {
            let records = records
                .iter()
                .map(|record| match record {
                    Value::Object(fields) => {
                        let mut fields = fields.clone();
                        if let Some(scope) = fields.get("scope") {
                            let scope = exposed_value(scope, channels);
                            fields.insert("scope".into(), scope);
                        }
                        Value::Object(fields)
                    }
                    other => other.clone(),
                })
                .collect();
            extra.insert(
                "_canonical_pending_source_reads".into(),
                Value::Array(records),
            );
        }
        if let Some(Value::Array(scopes)) = extra.get("canonical_code_navigation_segments") {
            let scopes = scopes
                .iter()
                .map(|scope| exposed_value(scope, channels))
                .collect();
            extra.insert(
                "canonical_code_navigation_segments".into(),
                Value::Array(scopes),
            );
        }
        item.extra = Some(extra);
    }
}

/// `_pipeline_filter_output_line_bound`: the verified output bound, in lines, of a
/// read-only pipeline filter stage.
pub(crate) fn pipeline_filter_output_line_bound(
    parts: &[String],
    navigation: &mut dyn Navigation,
) -> Option<u64> {
    let command = shell_command_name(parts.first()?);
    match command {
        "head" | "tail" => {
            let bound = navigation.head_tail_counts(parts).0;
            // Each stdin operand reads the stream again, so the bound applies per operand.
            let options: BTreeSet<String> =
                navigation.head_tail_value_options().into_iter().collect();
            let stdin = navigation.stdin_operands();
            let repeats = shell_positional_args_after(parts, 1, "", Some(&options), None)
                .iter()
                .filter(|operand| stdin.contains(operand))
                .count();
            // Python's product is unbounded; one past u64 is already far from narrow.
            bound?.checked_mul(u64::try_from(repeats.max(1)).ok()?)
        }
        "sed" => {
            let positional: Vec<String> = shell_positional_args(parts)
                .into_iter()
                .map(str::to_owned)
                .collect();
            navigation.sed_line_count(parts, &positional)
        }
        _ => None,
    }
}

/// Python's `scope.get(_canonical_source_read_output_channels, ["stdout"]) == ["stdout"]`.
fn stdout_only(scope: &Value) -> bool {
    scope
        .get(OUTPUT_CHANNELS)
        .is_none_or(|channels| *channels == Value::Array(vec![Value::from("stdout")]))
}

fn reads_value(scope: &Value) -> bool {
    scope.as_object().is_some_and(navigation_reads)
}

fn narrowed(scope: &Value, narrow: &Map<String, Value>) -> Value {
    let mut scope = scope.as_object().cloned().unwrap_or_default();
    scope.extend(narrow.clone());
    Value::Object(scope)
}

/// `_bound_pipeline_reads`: narrow the reads whose pipeline ends in a filter with a
/// verified output bound. The content a bounded final stage releases is all the model
/// sees, so an upstream broad window no longer describes the read.
pub(crate) fn bound_pipeline_reads(
    metadata: &mut [ShellSegmentMetadata],
    segments: &[ShellSegment],
    segment_metadata_positions: &[usize],
    filter_index: usize,
    bound: Option<u64>,
) {
    let Some(bound) = bound.filter(|bound| *bound <= MAX_NARROW_SOURCE_LINES) else {
        return;
    };
    let narrow: Map<String, Value> = [
        ("canonical_code_navigation_broad", Value::Bool(false)),
        ("canonical_narrow_source_context", Value::Bool(true)),
        ("canonical_source_line_count", Value::from(bound)),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_owned(), value))
    .collect();
    for prior in pipeline_read_indices(segments, filter_index) {
        let Some(item) = segment_metadata_positions
            .get(prior)
            .and_then(|&position| metadata.get_mut(position))
        else {
            continue;
        };
        let Some(original) = item.extra.as_ref().filter(|extra| !extra.is_empty()) else {
            continue;
        };
        let deferred = original
            .get("_canonical_deferred_source_read")
            .filter(|deferred| truthy(deferred));
        let whole = Value::Object(original.clone());
        let navigation = deferred.unwrap_or(&whole);
        let pending = original
            .get("_canonical_pending_source_reads")
            .filter(|pending| truthy(pending));
        let segment_reads = original
            .get("canonical_code_navigation_segments")
            .and_then(Value::as_array)
            .is_some_and(|scopes| scopes.iter().any(reads_value));
        let broad = navigation
            .get("canonical_code_navigation_broad")
            .is_some_and(truthy);
        if !((reads_value(navigation) && broad) || pending.is_some() || segment_reads) {
            continue;
        }
        let mut extra = original.clone();
        if let Some(deferred) = deferred.filter(|deferred| stdout_only(deferred)) {
            extra.insert(
                "_canonical_deferred_source_read".into(),
                narrowed(deferred, &narrow),
            );
        } else if reads_value(navigation) && stdout_only(navigation) {
            extra.extend(narrow.clone());
        }
        if let Some(Value::Array(records)) = pending {
            let records = records
                .iter()
                .map(|record| match record.get("scope") {
                    Some(scope) if stdout_only(scope) => {
                        let mut record = record.as_object().cloned().unwrap_or_default();
                        record.insert("scope".into(), narrowed(scope, &narrow));
                        Value::Object(record)
                    }
                    _ => record.clone(),
                })
                .collect();
            extra.insert(
                "_canonical_pending_source_reads".into(),
                Value::Array(records),
            );
        }
        if let Some(Value::Array(scopes)) = extra.get("canonical_code_navigation_segments") {
            let scopes = scopes
                .iter()
                .map(|scope| {
                    if reads_value(scope) && stdout_only(scope) {
                        narrowed(scope, &narrow)
                    } else {
                        scope.clone()
                    }
                })
                .collect();
            extra.insert(
                "canonical_code_navigation_segments".into(),
                Value::Array(scopes),
            );
        }
        item.extra = Some(extra);
    }
}
