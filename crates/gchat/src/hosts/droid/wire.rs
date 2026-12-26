use serde_json::{Value, json};

fn request(id: &str, method: &str, params: Value) -> Value {
    json!({"id": id, "method": method, "params": params})
}

fn response(id: &Value, result: Value) -> Value {
    json!({"id": id, "result": result})
}

fn initialization<'a>(_frame: &'a Value, _request_id: &str) -> Option<(&'a str, Option<&'a str>)> {
    None
}

#[cfg(test)]
#[path = "wire/tests.rs"]
mod tests;
