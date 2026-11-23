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
//! This revision is the signature-level shape only. Every function answers
//! [`UNPORTED_PROVENANCE`] until the port lands.

use serde_json::{Map, Value};

/// Provenance every function of this revision answers, which no real outcome carries.
pub const UNPORTED_PROVENANCE: &str = "tool_outcomes.unported";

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
    /// `Some(true)` for succeeded, `Some(false)` for failed, `None` for unknown.
    pub fn succeeded(&self) -> Option<bool> {
        None
    }

    /// The stored form, Python's `ToolOutcome.to_dict`: `status`, then `exit_code` and
    /// `provenance` only when present.
    pub fn to_value(&self) -> Value {
        Value::Null
    }

    /// The replay form, Python's `dataclasses.asdict`: all three keys, absent ones null.
    pub fn to_replay_value(&self) -> Value {
        Value::Null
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
    pub fn apply(&self, _data: &mut Map<String, Value>) {}
}

/// The outcome of [`normalize_tool_outcome`] and the fields it writes.
#[derive(Debug, Clone, PartialEq)]
pub struct NormalizedOutcome {
    /// The resolved outcome.
    pub outcome: ToolOutcome,
    /// The fields Python would have written into the event.
    pub writes: OutcomeWrites,
}

fn unported() -> ToolOutcome {
    ToolOutcome {
        status: ToolOutcomeStatus::Unknown,
        exit_code: None,
        provenance: Some(UNPORTED_PROVENANCE.to_string()),
    }
}

/// Derive a canonical outcome from an event's structured result fields.
pub fn normalize_tool_outcome(
    _data: &Map<String, Value>,
    _explicit_success: Option<bool>,
    _provenance: Option<&str>,
) -> NormalizedOutcome {
    NormalizedOutcome {
        outcome: unported(),
        writes: OutcomeWrites::default(),
    }
}

/// Classify a proxy result through the canonical structured authority. JSON null is a
/// missing result.
pub fn classify_raw_tool_result(_result: &Value) -> ToolOutcome {
    unported()
}

/// Read a normalized outcome from an event, failing closed to unknown.
pub fn tool_outcome_from_data(_data: &Value) -> ToolOutcome {
    unported()
}

/// The canonical outcome of an after-tool event, read without writing the event.
pub fn hook_event_tool_outcome(_data: &Value, _metadata: &Value) -> ToolOutcome {
    unported()
}
