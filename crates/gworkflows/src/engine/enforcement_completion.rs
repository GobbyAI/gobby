//! Passive step completion and the typed completeness of a tool's delivered output.

use serde_json::{Map, Value};

/// One completed tool call offered to the active step's passive completion handlers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PassiveCompletion {
    /// The call belongs to the session and step instance currently bound.
    pub in_current_scope: bool,
    /// This call's completion was already observed.
    pub already_observed: bool,
}

impl PassiveCompletion {
    /// Whether to record one observation. Completion is passive: matched handlers are never
    /// dispatched, a call outside the bound scope changes nothing, and a call is consumed once.
    pub fn records_observation(self) -> bool {
        self.in_current_scope && !self.already_observed
    }
}

/// The adapter-owned event-data key naming whether a tool's output arrived whole.
pub const TOOL_OUTPUT_COMPLETENESS: &str = "tool_output_completeness";
/// The adapter-owned event-data key carrying an incomplete output's opaque provenance reference.
pub const TOOL_OUTPUT_REFERENCE: &str = "tool_output_reference";

/// Whether a tool's delivered output is whole. Native-defined; no wire parity is claimed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutputCompleteness {
    /// No completeness was supplied, or it was malformed; legacy behavior applies.
    Unknown,
    Complete,
    /// Part of the output is missing. The reference is opaque provenance, never read as content.
    Incomplete {
        reference: Option<String>,
    },
}

/// A completeness value that was present but malformed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompletenessDiagnostic {
    InvalidMetadata,
}

/// Classify the completeness the adapter recorded in an event's data.
///
/// Absent stays `Unknown` with no diagnostic. A value other than `"complete"` or
/// `"incomplete"` is `Unknown` with a diagnostic. An incomplete output keeps its incompleteness
/// even when its reference is malformed, so a caller can still fail closed on it.
pub fn classify_completeness(
    data: &Map<String, Value>,
) -> (OutputCompleteness, Option<CompletenessDiagnostic>) {
    match data.get(TOOL_OUTPUT_COMPLETENESS) {
        None => (OutputCompleteness::Unknown, None),
        Some(Value::String(state)) if state == "complete" => (OutputCompleteness::Complete, None),
        Some(Value::String(state)) if state == "incomplete" => {
            match data.get(TOOL_OUTPUT_REFERENCE) {
                None => (OutputCompleteness::Incomplete { reference: None }, None),
                Some(Value::String(reference)) => (
                    OutputCompleteness::Incomplete {
                        reference: Some(reference.clone()),
                    },
                    None,
                ),
                Some(_) => (
                    OutputCompleteness::Incomplete { reference: None },
                    Some(CompletenessDiagnostic::InvalidMetadata),
                ),
            }
        }
        Some(_) => (
            OutputCompleteness::Unknown,
            Some(CompletenessDiagnostic::InvalidMetadata),
        ),
    }
}
