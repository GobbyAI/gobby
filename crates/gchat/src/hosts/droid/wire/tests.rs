use serde_json::json;

use super::{Initialization, initialization, request, response};
use crate::turn_output::TurnStreamError;

#[test]
fn initialize_request_uses_the_factory_chat_envelope() {
    let params = json!({
        "machineId": "gobby-web-chat",
        "cwd": "/work",
        "sessionId": "previous-sdk-session",
        "modelId": "fixture-model",
        "reasoningEffort": "medium"
    });
    let frame = request("gobby-init-1", "droid.initialize_session", params.clone());
    assert_eq!(frame["params"], params);
    assert_eq!(frame["method"], "droid.initialize_session");
    assert_eq!(frame["id"], "gobby-init-1");
    assert_eq!(
        frame,
        json!({
            "jsonrpc": "2.0",
            "factoryApiVersion": "1.0.0",
            "factoryProtocolVersion": "1.25.0",
            "type": "request",
            "id": "gobby-init-1",
            "method": "droid.initialize_session",
            "params": params
        })
    );
}

#[test]
fn permission_reply_keeps_the_provider_request_id_and_factory_envelope() {
    let result = json!({"selectedOption": "cancel"});
    let frame = response(&json!("permission-42"), result.clone());
    assert_eq!(frame["id"], "permission-42");
    assert_eq!(frame["result"], result);
    assert_eq!(
        frame,
        json!({
            "jsonrpc": "2.0",
            "factoryApiVersion": "1.0.0",
            "factoryProtocolVersion": "1.25.0",
            "type": "response",
            "id": "permission-42",
            "result": result
        })
    );
}

#[test]
fn initialize_only_accepts_a_correlated_session_result() {
    let frame = json!({
        "jsonrpc": "2.0",
        "factoryApiVersion": "1.0.0",
        "factoryProtocolVersion": "1.25.0",
        "type": "response",
        "id": "gobby-init-1",
        "result": {"sessionId": "sdk-42", "settings": {"modelId": "effective-model"}}
    });
    assert_eq!(initialization(&frame, "gobby-init-2"), Ok(None));
    assert_eq!(
        initialization(&frame, "gobby-init-1"),
        Ok(Some(Initialization {
            session_id: "sdk-42",
            model: Some("effective-model"),
        }))
    );
}

#[test]
fn correlated_initialize_error_is_typed_and_never_starts_a_session() {
    let frame = json!({
        "jsonrpc": "2.0", "type": "response", "id":"gobby-init-1",
        "factoryApiVersion": "1.0.0", "factoryProtocolVersion": "1.25.0",
        "error": {"code":401, "message":"private fixture diagnostic"}
    });
    assert_eq!(initialization(&frame, "gobby-init-2"), Ok(None));
    assert_eq!(
        initialization(&frame, "gobby-init-1"),
        Err(TurnStreamError::Auth)
    );
}

#[test]
fn correlated_initialize_result_without_session_id_is_an_error() {
    let frame = json!({
        "jsonrpc": "2.0", "type": "response", "id":"gobby-init-1",
        "factoryApiVersion": "1.0.0", "factoryProtocolVersion": "1.25.0",
        "result": {"settings": {"modelId": "effective-model"}}
    });
    assert_eq!(initialization(&frame, "gobby-init-2"), Ok(None));
    assert_eq!(
        initialization(&frame, "gobby-init-1"),
        Err(TurnStreamError::Internal)
    );
}
