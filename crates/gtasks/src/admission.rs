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
}
