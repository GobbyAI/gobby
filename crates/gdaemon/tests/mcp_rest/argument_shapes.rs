use serde_json::{Value, json};

use super::{CALL_PATH, Fixture, Hub, NATIVE, Req, ok};
use crate::common::rest_fixture::SESSION_TOOL;

#[test]
fn native_rest_refuses_malformed_argument_shapes_without_dispatch_or_relay() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::session_argument(&hub).await;
        let cases = [
            (
                "invalid_json",
                json!("{broken"),
                "string that isn't valid JSON",
            ),
            ("non_object_json", json!("[1]"), "list"),
            ("non_object", json!([1]), "list"),
            ("non_object_json null", json!("null"), "NoneType"),
            ("non_object_json float", json!("1.0"), "float"),
        ];
        for (case, arguments, kind) in cases {
            let error = format!("Invalid arguments: expected dict, got {kind}");
            let reply = fixture
                .send(&Req::call(NATIVE, SESSION_TOOL, arguments))
                .await;
            assert_eq!(
                reply,
                ok(json!({
                    "success": false,
                    "error": error,
                    "error_code": "INVALID_ARGUMENTS",
                    "validation_errors": [error],
                    "server_name": NATIVE,
                    "tool_name": SESSION_TOOL,
                    "hint": "Review the schema for the accepted arguments.",
                    "schema": {"type": "object", "properties": {"session_id": {}, "a": {}}},
                })),
                "{case}"
            );
        }
        assert!(fixture.log.handed().is_empty(), "no native target invoked");
        assert!(fixture.log.sends().is_empty(), "no proxy target invoked");
        assert!(
            fixture.log.phases().is_empty(),
            "input refusal precedes tool rules"
        );
        assert!(fixture.log.relays().is_empty(), "no Python endpoint relay");
    });
}

#[test]
fn native_rest_dispatches_the_python_argument_object() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::new(&hub).await;
        let cases: [(Value, Value); 8] = [
            (json!(r#"{"a":1}"#), json!({"a": 1})),
            (json!(r#"{\"a\":1}"#), json!({"a": 1})),
            (json!(null), json!({})),
            (json!(false), json!({})),
            (json!(0), json!({})),
            (json!(0.0), json!({})),
            (json!(""), json!({})),
            (json!([]), json!({})),
        ];
        for (arguments, expected) in &cases {
            let reply = fixture
                .send(&Req::call(NATIVE, "native_tool", arguments.clone()))
                .await;
            assert_eq!(
                reply,
                ok(json!({"success": true, "result": {"echo": expected}})),
                "{arguments}"
            );
        }
        let actual = fixture
            .log
            .handed()
            .into_iter()
            .map(|(_, _, args)| args)
            .collect::<Vec<_>>();
        assert_eq!(
            actual,
            cases
                .into_iter()
                .map(|(_, expected)| expected)
                .collect::<Vec<_>>()
        );
        assert!(fixture.log.relays().is_empty());
        assert!(fixture.log.sends().is_empty());
    });
}

// Python accepts an explicitly named internal server when the supplied external ID
// does not resolve. The string object still goes to the internal tool unchanged.
#[test]
fn native_rest_keeps_the_internal_name_when_server_id_does_not_resolve() {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let fixture = Fixture::new(&hub).await;
        let request = Req::post(
            CALL_PATH,
            &json!({
                "server_name": NATIVE,
                "server_id": "4a1bb785-1395-44f8-901b-bdb0fac8bca3",
                "tool_name": "native_tool",
                "arguments": r#"{"a":1}"#,
            }),
        );
        let reply = fixture.send(&request).await;
        assert_eq!(
            reply,
            ok(json!({"success": true, "result": {"echo": {"a": 1}}}))
        );
        let handed = fixture.log.handed();
        assert_eq!(handed.len(), 1);
        assert_eq!(handed[0].2, json!({"a": 1}));
        assert!(fixture.log.relays().is_empty());
        assert!(fixture.log.sends().is_empty());
    });
}
