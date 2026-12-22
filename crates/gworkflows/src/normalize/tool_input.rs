//! Mark tool input that is not an object instead of coercing it to `{}`
//! (`_normalization_tool_input.py`).

use serde_json::{Map, Value};

/// `_normalization_tool_input.TOOL_INPUT_ERROR_FIELD` (:7).
pub(crate) const TOOL_INPUT_ERROR_FIELD: &str = "tool_input_error";
/// `_normalization_tool_input.TOOL_INPUT_SOURCES` (:8).
pub(crate) const TOOL_INPUT_SOURCES: [&str; 4] = ["tool_input", "toolArgs", "parameters", "args"];

/// `_normalization_tool_input.ToolInputErrorCode` (:9).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ToolInputErrorCode {
    InvalidJson,
    NonObjectJson,
    NonObject,
}

impl ToolInputErrorCode {
    /// `_normalization_tool_input._ERROR_CODES` (:10), in Python's order.
    const ALL: [Self; 3] = [Self::InvalidJson, Self::NonObjectJson, Self::NonObject];

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::InvalidJson => "invalid_json",
            Self::NonObjectJson => "non_object_json",
            Self::NonObject => "non_object",
        }
    }
}

/// `_normalization_tool_input.ToolInputError` (:13): why a tool input is unavailable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ToolInputError {
    pub(crate) field: &'static str,
    pub(crate) code: ToolInputErrorCode,
}

impl ToolInputError {
    /// The marker as the `{"field", "code"}` dict Python stores.
    pub(crate) fn to_value(self) -> Value {
        marker(self.field, self.code)
    }
}

fn marker(field: &str, code: ToolInputErrorCode) -> Value {
    let mut map = Map::new();
    map.insert("field".to_owned(), Value::String(field.to_owned()));
    map.insert("code".to_owned(), Value::String(code.as_str().to_owned()));
    Value::Object(map)
}

/// `_normalization_tool_input.tool_input_error` (:20).
pub(crate) fn tool_input_error(data: &Map<String, Value>) -> Option<ToolInputError> {
    let marker = data.get(TOOL_INPUT_ERROR_FIELD)?.as_object()?;
    if marker.len() != 2 {
        return None;
    }
    let field = marker.get("field")?.as_str()?;
    let code = marker.get("code")?.as_str()?;
    let field = TOOL_INPUT_SOURCES
        .into_iter()
        .find(|source| *source == field)?;
    let code = ToolInputErrorCode::ALL
        .into_iter()
        .find(|known| known.as_str() == code)?;
    Some(ToolInputError { field, code })
}

/// `_normalization_tool_input.tool_input_source` (:33).
pub(crate) fn tool_input_source(data: &Map<String, Value>) -> &'static str {
    TOOL_INPUT_SOURCES
        .into_iter()
        .find(|field| data.contains_key(*field))
        .unwrap_or("tool_input")
}

/// `_normalization_tool_input.mark_tool_input_unavailable` (:38).
pub(crate) fn mark_tool_input_unavailable(
    data: &mut Map<String, Value>,
    source: &str,
    code: ToolInputErrorCode,
) {
    // `dict.pop` keeps the remaining keys in order; `Map::remove` may not.
    data.retain(|key, _| key != "tool_input");
    data.insert(TOOL_INPUT_ERROR_FIELD.to_owned(), marker(source, code));
}

/// `_normalization_tool_input.is_non_object_tool_input` (:46). An absent input is `Null`.
pub(crate) fn is_non_object_tool_input(value: &Value) -> bool {
    !matches!(value, Value::Null | Value::Object(_) | Value::String(_))
}

pub(crate) fn rule_tool_input_error(data: &Map<String, Value>) -> Option<ToolInputError> {
    tool_input_error(data).or_else(|| {
        data.get("tool_input")
            .filter(|value| is_non_object_tool_input(value))
            .map(|_| ToolInputError {
                field: "tool_input",
                code: ToolInputErrorCode::NonObject,
            })
    })
}

/// `_normalization_tool_input.decode_string_tool_input` (:51).
///
/// Python's `json.loads` also accepts `NaN`/`Infinity`, lone surrogate escapes and
/// nesting deeper than serde_json's 128 levels; those inputs are marked `invalid_json`
/// here.
pub(crate) fn decode_string_tool_input(data: &mut Map<String, Value>, source: &str) -> bool {
    let Some(Value::String(raw)) = data.get("tool_input") else {
        return false;
    };
    match serde_json::from_str::<Value>(raw) {
        Ok(decoded) => {
            data.insert("tool_input".to_owned(), decoded);
        }
        Err(_) => mark_tool_input_unavailable(data, source, ToolInputErrorCode::InvalidJson),
    }
    true
}
