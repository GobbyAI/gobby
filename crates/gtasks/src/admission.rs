//! The trusted definition model a task-evidence append consults.
//!
//! Definitions and rules reach the model only as stored data. What a definition grants and
//! which closure rules it selects are the model's to decide.

use serde_json::Value;

/// One selected closure rule's split between the implementation kind and the maker kinds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Declaration {
    pub rule: String,
    pub implementation_kind: String,
    pub maker_kinds: Vec<String>,
}

/// The model could not evaluate the author's definition or a closure rule it selects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyError(pub String);

/// The definition model an append is judged by.
pub trait AdmissionPolicy: Send + Sync {
    /// The capabilities of `definition`, a stored body carrying its row name, or `None` when
    /// it is not a valid definition.
    fn definition_capabilities(&self, definition: &Value) -> Option<Vec<String>>;

    /// Whether `definition` waives authorship, and the declarations of the closure rules it
    /// selects from `rules`, the project's effective rule rows in order.
    fn authorship(
        &self,
        definition: &Value,
        rules: &[Value],
    ) -> Result<(bool, Vec<Declaration>), PolicyError>;

    /// The writer grant, declared kind and allowed results `definition` gives an attestation
    /// of `kind` with `result`, judged in that order. `Ok` is the definition's normalized
    /// `task_attestation_scope`; `Err` is the refusal text.
    fn evidence_grant(&self, definition: &Value, kind: &str, result: &str)
    -> Result<Value, String>;

    /// Why no closure rule `definition` selects from `rules` could ever accept `evidence` on
    /// `task`, the task's `to_dict` view. A rule whose shape cannot be evaluated is skipped,
    /// because the closure gate stays authoritative.
    fn shape_refusal(
        &self,
        definition: &Value,
        rules: &[Value],
        task: &Value,
        evidence: &Evidence<'_>,
    ) -> Option<String>;

    /// The installed agent definition name that should receive the claim for fresh evidence.
    fn claim_handoff(
        &self,
        _definition: &Value,
        _rules: &[Value],
        _task: &Value,
        _evidence: &Evidence<'_>,
    ) -> Result<Option<String>, PolicyError> {
        Ok(None)
    }
}

/// The fields of a submitted attestation a closure rule's shape reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Evidence<'a> {
    pub kind: &'a str,
    pub result: &'a str,
    /// The reference's `(scheme, value)`, when the submission carries one.
    pub reference: Option<(&'a str, &'a str)>,
}
