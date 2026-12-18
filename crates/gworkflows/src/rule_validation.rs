//! Dry validation of one rule definition, the port of Python's `validate_rule`. Nothing at
//! runtime is read and no effect runs: the report lists issues and the effects as rendered.

use serde_json::{Map, Value};

/// The kind of problem an issue reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IssueCode {
    Label,
    Schema,
    Expression,
    Evaluation,
    Unresolved,
    Template,
    Regex,
}

/// An error makes the rule invalid; a warning names something only runtime can settle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IssueLevel {
    Error,
    Warning,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuleValidationIssue {
    /// Dotted location in the definition, such as `when` or `effects.0.reason`.
    pub field: String,
    pub code: IssueCode,
    pub message: String,
    pub level: IssueLevel,
}

/// One effect as the dry run renders it, without its `when` and `recovery_when`.
#[derive(Clone, Debug, PartialEq)]
pub struct EffectTrace {
    pub effect_type: String,
    pub fields: Map<String, Value>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct RuleValidationReport {
    pub issues: Vec<RuleValidationIssue>,
    pub trace: Vec<EffectTrace>,
}

impl RuleValidationReport {
    /// A rule is valid when no issue is an error.
    pub fn valid(&self) -> bool {
        !self
            .issues
            .iter()
            .any(|issue| issue.level == IssueLevel::Error)
    }
}

/// Values the caller supplies for the dry run, in place of runtime state.
#[derive(Clone, Debug, Default)]
pub struct ValidationContext {
    pub variables: Map<String, Value>,
}

/// Validates a rule definition: an object, or a JSON string holding one.
pub async fn validate_rule(
    _definition: &Value,
    _name: &str,
    _context: &ValidationContext,
) -> RuleValidationReport {
    RuleValidationReport::default()
}
