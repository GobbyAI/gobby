use serde_json::{Value, json};

use crate::turn_output::TurnStreamError;

pub(super) fn request(id: &str, method: &str, params: Value) -> Value {
    json!({"id": id, "method": method, "params": params})
}

pub(super) fn response(id: &Value, result: Value) -> Value {
    json!({"id": id, "result": result})
}

#[derive(Debug, PartialEq, Eq)]
struct Initialization<'a> {
    session_id: &'a str,
    model: Option<&'a str>,
}

fn initialization<'a>(
    _frame: &'a Value,
    _request_id: &str,
) -> Result<Option<Initialization<'a>>, TurnStreamError> {
    Ok(None)
}

#[cfg(test)]
#[path = "wire/tests.rs"]
mod tests;
