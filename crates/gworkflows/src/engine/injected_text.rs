//! The text a rule's tool call injects: the discovery format (src/gobby/hooks/dispatchers/mcp.py:
//! 150-256), the memory index (src/gobby/memory/surface_format.py), the review lesson guidance
//! (src/gobby/review_learning/guidance.py) and the empty-payload test
//! (src/gobby/workflows/engine/delivery_formatting.py:20-29). Pure: no read, no write, no log.
//!
//! RED stub: every formatter answers empty text and nothing is an error.

use std::fmt;

use serde_json::{Map, Value as Json};

/// A result of a shape Python's formatter raises on. It names the tool and never quotes the
/// payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Malformed {
    pub tool: String,
}

impl fmt::Display for Malformed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "the {} result has a shape the formatter cannot render",
            self.tool
        )
    }
}

impl std::error::Error for Malformed {}

/// `format_discovery_result({"tool": tool, "result": result})`.
pub fn discovery_text(_tool: &str, _result: &Json) -> Result<String, Malformed> {
    Ok(String::new())
}

/// `format_memory_index(trigger, memories)`; `tool` names the error.
pub fn memory_index(
    _tool: &str,
    _trigger: &str,
    _memories: &[Map<String, Json>],
) -> Result<String, Malformed> {
    Ok(String::new())
}

/// `format_review_lesson_guidance(lessons, scope_label=label)`; `tool` names the error.
pub fn review_guidance(
    _tool: &str,
    _lessons: &[Map<String, Json>],
    _label: &str,
) -> Result<String, Malformed> {
    Ok(String::new())
}

/// `_is_empty_inject_payload(result)`.
pub fn empty_payload(_result: &Json) -> bool {
    false
}
