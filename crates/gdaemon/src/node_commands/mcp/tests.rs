use super::*;
use serde::de::DeserializeOwned;

const REQUEST: &str = r#"{"call_id":"call-1","op":"call_tool","server":{"id":"server-1","transport":"stdio","command":"fixture","args":[],"env":{"TOKEN":"opaque-fixture"},"headers":{},"connect_timeout_ms":100},"tool":"echo","arguments":{"value":42},"timeout_ms":200}"#;

fn assert_round_trip<T: DeserializeOwned + Serialize>(raw: &str) {
    let value: T = serde_json::from_str(raw).unwrap();
    assert_eq!(serde_json::to_string(&value).unwrap(), raw);
}

#[test]
fn dormant_mcp_payloads_and_replies_round_trip() {
    assert_round_trip::<McpRequestPayload>(REQUEST);
    assert_round_trip::<McpCancelPayload>(r#"{"call_id":"call-1"}"#);
    assert_round_trip::<McpDisconnectPayload>(r#"{"id":"server-1"}"#);
    assert_round_trip::<McpDisconnectPayload>(r#"{"all":true}"#);
    assert_round_trip::<McpStatusPayload>("{}");
    assert_round_trip::<McpResult>(r#"{"mcp":{"ok":true,"result":{"value":42},"connected":true}}"#);
    assert_round_trip::<McpCancelResult>(r#"{"cancelled":false}"#);
    assert_round_trip::<McpDisconnectResult>(r#"{"mcp_disconnected":1}"#);
    assert_round_trip::<McpStatusResult>(
        r#"{"mcp_status":[{"server_id":"server-1","transport":"stdio","connected":false,"in_flight":0,"failed_connects":2}]}"#,
    );
}

#[test]
fn dormant_mcp_rejects_unknown_fields_and_ambiguous_disconnect() {
    let request_extra = REQUEST.replace(r#""timeout_ms":200"#, r#""timeout_ms":200,"extra":true"#);
    let server_extra = REQUEST.replace(
        r#""connect_timeout_ms":100"#,
        r#""connect_timeout_ms":100,"extra":true"#,
    );
    assert!(serde_json::from_str::<McpRequestPayload>(&request_extra).is_err());
    assert!(serde_json::from_str::<McpRequestPayload>(&server_extra).is_err());
    assert!(
        serde_json::from_str::<McpRequestPayload>(
            r#"{"call_id":"call-1","op":"list_tools","timeout_ms":200}"#
        )
        .is_err()
    );
    assert!(
        serde_json::from_str::<McpCancelPayload>(r#"{"call_id":"call-1","extra":true}"#).is_err()
    );
    for invalid in [r#"{"all":false}"#, r#"{"all":true,"id":"server-1"}"#, "{}"] {
        assert!(serde_json::from_str::<McpDisconnectPayload>(invalid).is_err());
    }
    assert!(serde_json::from_str::<McpStatusPayload>(r#"{"id":"server-1"}"#).is_err());
    assert!(serde_json::from_str::<McpStatusResult>(r#"{"mcp_status":[],"extra":true}"#).is_err());
}

#[test]
fn dormant_mcp_request_debug_redacts_resolved_secrets() {
    let request: McpRequestPayload = serde_json::from_str(REQUEST).unwrap();
    let debug = format!("{request:?}");
    assert!(debug.contains("call-1"));
    assert!(!debug.contains("opaque-fixture"));
}
