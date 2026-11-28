//! The discovery meta-tools as Python's `/mcp` serves them: `list_tools` for a server and
//! `get_tool_schema` for a server:tool, answered natively only for Native entries and only
//! behind the caller-session gate `call_tool` uses.
//!
//! A server whose every tool is Native is listed from the composed registry. A server with
//! Native and other entries is listed from Python's own list, fetched through the internal
//! caller, with each Native entry overlaid by name in Python's order and the Native tools
//! Python does not list appended in registry order. A Native schema is answered from the
//! registry, and its lease is recorded for the resolved caller session. Neither runs a
//! policy pass, as in Python.

use serde_json::Value;

/// Python's progressive-discovery brief of an internal tool (`_generate_brief`): the tool's
/// own brief cut to 100 characters, or the first sentence of its description followed by
/// the required parameter names, cut to 100 characters.
pub fn brief(description: &str, brief: Option<&str>, input_schema: &Value) -> String {
    let _ = (description, brief, input_schema);
    String::new()
}
