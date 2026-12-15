use gobby_core::json::{Json, PYTHON, Style, dumps};
use serde_json::{Value, json};

use super::{Error, Result};

pub(super) fn backup_record(row: &Value) -> Value {
    json!({
        "id": row["id"], "content": row["content"], "type": row["memory_type"],
        "tags": row["tags"], "created_at": row["created_at"], "updated_at": row["updated_at"],
        "source": row["source_type"], "source_id": row["source_session_id"],
        "rationale": row["rationale"], "source_task_id": row["source_task_id"],
        "created_by_agent": row["created_by_agent"], "project_id": row["project_id"],
        "is_global": row["is_global"]
    })
}

pub(super) fn encode(records: &[Value]) -> Result<String> {
    let style = Style {
        ensure_ascii: false,
        sort_keys: true,
        ..PYTHON
    };
    let mut text = String::new();
    for row in records {
        text.push_str(&dumps(&Json::from(row), style).map_err(|_| Error::Encoding)?);
        text.push('\n');
    }
    Ok(text)
}
