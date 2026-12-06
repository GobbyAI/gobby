//! Shell segment records and pipeline read escapes (`_normalization_segments.py`).

use super::ShellToken;
use serde_json::{Map, Value};
use std::collections::BTreeSet;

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
pub(crate) fn split_shell_segments(_tokens: &[ShellToken]) -> Vec<ShellSegment> {
    Vec::new()
}

/// A pipeline stage can expose source independently of its stdout: widen the output
/// channels of every navigation read that pipes into segment `index`.
pub(crate) fn mark_pipeline_read_escape(
    _metadata: &mut [ShellSegmentMetadata],
    _segments: &[ShellSegment],
    _segment_metadata_positions: &[usize],
    _index: usize,
    _channels: &BTreeSet<String>,
) {
}
