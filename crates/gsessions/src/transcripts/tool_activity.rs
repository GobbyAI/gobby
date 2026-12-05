use serde_json::{Map, Value};

#[derive(Clone)]
pub struct ToolActivityEntry {
    pub tool_name: String,
    pub tool_input: Map<String, Value>,
    pub error: Option<String>,
    pub resolved: bool,
    pub record_index: Option<usize>,
}

pub fn codex_item_activity(_records: &[Value]) -> Option<Vec<ToolActivityEntry>> {
    None
}

pub fn canonical_tool_name(_name: Option<&str>, _input: &Value) -> (String, Map<String, Value>) {
    (String::new(), Map::new())
}

pub fn extract_result_metadata(
    _tool_type: &str,
    _result: &Value,
    _input: Option<&Value>,
) -> Map<String, Value> {
    Map::new()
}

pub fn commit_outcome(_name: &str, _input: &Value, _output: Option<&str>) -> Option<String> {
    None
}

pub fn format_tool_activity_line(_entry: &ToolActivityEntry) -> String {
    String::new()
}

pub fn render_tool_activity(_entries: &[ToolActivityEntry]) -> String {
    String::new()
}
