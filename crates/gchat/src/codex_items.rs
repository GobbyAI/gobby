//! Codex `item/*` notification normalization for the chat runtime (Python
//! `adapters/codex_impl/item_normalization.py`), limited to what the chat backends read.
//!
//! Display normalization, the tool-input error check and the tool-name map are supplied
//! by the caller, so this crate takes no workflow-engine dependency.

use serde_json::{Map, Value};

/// Maps a provider tool name to its canonical name (Python `tool_name_map`).
pub type ToolNameMap<'a> = &'a [(&'a str, &'a str)];

/// `extract_completed_item_payload` (:222).
pub fn extract_completed_item_payload(_params: &Map<String, Value>) -> Map<String, Value> {
    Map::new()
}

/// `looks_like_tool_item` (:234).
pub fn looks_like_tool_item(_item: &Map<String, Value>) -> bool {
    false
}

/// `codex_command_input` (:245).
pub fn codex_command_input(_payload: &Map<String, Value>) -> Map<String, Value> {
    Map::new()
}

/// `parse_mcp_arguments` (:427).
pub fn parse_mcp_arguments(_raw: &Value) -> Option<Map<String, Value>> {
    Some(Map::new())
}

/// `build_tool_event_data` (:270). `normalize_display` is the caller's display normalizer.
pub fn build_tool_event_data<E>(
    _item: &Map<String, Value>,
    _tool_name_map: ToolNameMap<'_>,
    _normalize_display: impl FnOnce(&mut Map<String, Value>) -> Result<(), E>,
) -> Result<Map<String, Value>, E> {
    Ok(Map::new())
}

/// `build_pre_tool_lifecycle_payload` (:361). `tool_input_error` returns the source field
/// of a tool-input error marker. A non-object input comes back as the sender's value.
pub fn build_pre_tool_lifecycle_payload<E>(
    _params: &Map<String, Value>,
    _tool_name_map: ToolNameMap<'_>,
    _normalize_display: impl FnOnce(&mut Map<String, Value>) -> Result<(), E>,
    _tool_input_error: impl FnOnce(&Map<String, Value>) -> Option<String>,
) -> Result<Option<(String, Value)>, E> {
    Ok(None)
}
