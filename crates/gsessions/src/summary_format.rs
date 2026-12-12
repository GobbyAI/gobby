//! Text formatting and prompt rendering for session summaries.

use serde_json::{Map, Value};

use crate::analyzer::HandoffContext;

#[derive(Debug, PartialEq, Eq)]
pub enum SummaryPromptError {
    Empty,
    MissingPlaceholder(String),
    Format(String),
    UnsupportedTemplate { path: String },
}

pub fn format_turns_for_llm(_turns: &[Value]) -> String {
    String::new()
}

pub fn format_unresolved_errors(_records: &[Value]) -> String {
    String::new()
}

pub fn format_structured_context(_context: &HandoffContext) -> String {
    String::new()
}

pub fn render_summary_prompt(
    _path: &str,
    _template: &str,
    _context: &Map<String, Value>,
) -> Result<String, SummaryPromptError> {
    Ok(String::new())
}
