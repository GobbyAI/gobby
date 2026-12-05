use serde_json::{Map, Value};

pub fn literal_shell_calls(_arguments: &Value) -> Option<Vec<Map<String, Value>>> {
    None
}
