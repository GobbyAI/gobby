use serde_json::{Value, json};

use crate::turn_output::TurnStreamError;

const FACTORY_API_VERSION: &str = "1.0.0";
const FACTORY_PROTOCOL_VERSION: &str = "1.25.0";

pub(super) fn request(id: &str, method: &str, params: Value) -> Value {
    json!({
        "jsonrpc": "2.0", "type": "request",
        "factoryApiVersion": FACTORY_API_VERSION,
        "factoryProtocolVersion": FACTORY_PROTOCOL_VERSION,
        "id": id, "method": method, "params": params
    })
}

pub(super) fn response(id: &Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0", "type": "response",
        "factoryApiVersion": FACTORY_API_VERSION,
        "factoryProtocolVersion": FACTORY_PROTOCOL_VERSION,
        "id": id, "result": result
    })
}

pub(super) fn valid_envelope(frame: &Value) -> bool {
    frame["jsonrpc"] == "2.0"
        && frame["factoryApiVersion"] == FACTORY_API_VERSION
        && frame["factoryProtocolVersion"] == FACTORY_PROTOCOL_VERSION
}

pub(super) fn result<'a>(
    frame: &'a Value,
    request_id: &str,
) -> Result<Option<&'a Value>, TurnStreamError> {
    if frame["type"] != "response" || frame["id"] != request_id {
        return Ok(None);
    }
    if !valid_envelope(frame) {
        return Err(TurnStreamError::Internal);
    }
    if let Some(error) = frame.get("error").filter(|error| !error.is_null()) {
        return Err(provider_error(error));
    }
    frame
        .get("result")
        .filter(|result| result.is_object())
        .map(Some)
        .ok_or(TurnStreamError::Internal)
}

pub(super) fn provider_error(error: &Value) -> TurnStreamError {
    let status = [
        &error["status"],
        &error["statusCode"],
        &error["code"],
        &error["data"]["statusCode"],
    ]
    .into_iter()
    .filter_map(Value::as_u64)
    .find(|code| (100..600).contains(code))
    .and_then(|code| u16::try_from(code).ok());
    TurnStreamError::classify(status, false, false)
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Initialization<'a> {
    pub(super) session_id: &'a str,
    pub(super) model: Option<&'a str>,
}

pub(super) fn initialization<'a>(
    frame: &'a Value,
    request_id: &str,
) -> Result<Option<Initialization<'a>>, TurnStreamError> {
    let Some(result) = result(frame, request_id)? else {
        return Ok(None);
    };
    let session_id = nonempty(&result["sessionId"]).ok_or(TurnStreamError::Internal)?;
    Ok(Some(Initialization {
        session_id,
        model: nonempty(&result["settings"]["modelId"]),
    }))
}

pub(super) fn nonempty(value: &Value) -> Option<&str> {
    value.as_str().filter(|value| !value.trim().is_empty())
}

#[cfg(test)]
#[path = "wire/tests.rs"]
mod tests;
