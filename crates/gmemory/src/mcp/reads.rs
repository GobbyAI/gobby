//! Plain memory reads, before gateway binding.

use serde_json::Value;

use super::read_requests::ReadTool;
use crate::store::MemoryStore;

pub(crate) async fn invoke(
    _store: &MemoryStore,
    _tool: ReadTool,
    _project_id: &str,
    _arguments: Value,
) -> Value {
    Value::Null
}
