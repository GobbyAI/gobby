use std::convert::Infallible;

use axum::{
    body::{Body, Bytes},
    http::StatusCode,
};
use futures_util::stream;
use gobby_daemon::nodes::hub_ingress::{read_checkout, read_report};
use serde_json::{Value, json};

const INVALID: (StatusCode, &str) = (StatusCode::UNPROCESSABLE_ENTITY, "invalid_body");
const UNSUPPORTED: (StatusCode, &str) = (StatusCode::UNPROCESSABLE_ENTITY, "unsupported_version");
const CAP: usize = 8 * 1024 * 1024;

fn fixture(name: &str) -> Value {
    let corpus: Value = serde_json::from_str(include_str!("fixtures/node_commands/corpus.json"))
        .expect("node command corpus");
    let messages = corpus["messages"].as_array().expect("corpus messages");
    let entry = messages
        .iter()
        .find(|entry| entry["name"] == name)
        .expect("fixture entry");
    serde_json::from_str(entry["json"].as_str().expect("wire fixture")).expect("fixture JSON")
}

fn chunked(bytes: Vec<u8>) -> Body {
    let split = bytes.len() / 2;
    let bytes = Bytes::from(bytes);
    Body::from_stream(stream::iter([
        Ok::<_, Infallible>(bytes.slice(..split)),
        Ok(bytes.slice(split..)),
    ]))
}

#[tokio::test]
async fn report_caps_stream_before_decoding() {
    let raw = fixture("report.empty").to_string().into_bytes();
    let cap = raw.len();
    assert_eq!(
        read_report(chunked(vec![b'?'; cap + 1]), cap)
            .await
            .unwrap_err(),
        (StatusCode::PAYLOAD_TOO_LARGE, "report_too_large")
    );
    assert!(
        read_report(chunked(raw), cap).await.is_ok(),
        "exact report cap must work"
    );
}

#[tokio::test]
async fn checkout_caps_stream_before_decoding() {
    let raw = fixture("checkout.register").to_string().into_bytes();
    let cap = raw.len();
    assert_eq!(
        read_checkout(chunked(vec![b'?'; cap + 1]), cap)
            .await
            .unwrap_err(),
        (StatusCode::PAYLOAD_TOO_LARGE, "checkout_too_large")
    );
    assert!(
        read_checkout(chunked(raw), cap).await.is_ok(),
        "exact checkout cap must work"
    );
}

#[tokio::test]
async fn checkout_accepts_a_body_above_axum_default_and_at_the_node_cap() {
    let mut body = fixture("checkout.register").to_string().into_bytes();
    body.resize(CAP, b' ');
    assert!(
        read_checkout(chunked(body), CAP).await.is_ok(),
        "node cap is 8 MiB"
    );
}

#[tokio::test]
async fn wrong_integer_version_precedes_model_validation() {
    for version in ["0", "-1", "6", "8", "18446744073709551616"] {
        let raw = format!(r#"{{"v":{version},"unknown":null}}"#);
        assert_eq!(
            read_report(Body::from(raw.clone()), CAP).await.unwrap_err(),
            UNSUPPORTED
        );
        assert_eq!(
            read_checkout(Body::from(raw), CAP).await.unwrap_err(),
            UNSUPPORTED
        );
    }
    assert_eq!(
        read_report(Body::from(r#"{"v":7,"v":8}"#), CAP)
            .await
            .unwrap_err(),
        UNSUPPORTED
    );
}

#[tokio::test]
async fn malformed_and_noninteger_versions_are_invalid_bodies() {
    for raw in [
        "{",
        "[]",
        "{}",
        r#"{"v":false}"#,
        r#"{"v":"7"}"#,
        r#"{"v":7.0}"#,
        r#"{"v":7,"unknown":null}"#,
    ] {
        assert_eq!(
            read_report(Body::from(raw), CAP).await.unwrap_err(),
            INVALID
        );
        assert_eq!(
            read_checkout(Body::from(raw), CAP).await.unwrap_err(),
            INVALID
        );
    }
    let broken_stream = Body::from_stream(stream::iter([Err::<Bytes, _>(std::io::Error::other(
        "synthetic interrupted body",
    ))]));
    assert_eq!(read_report(broken_stream, CAP).await.unwrap_err(), INVALID);
}

#[tokio::test]
async fn report_redacts_pane_text_and_preserves_both_fingerprints() {
    let mut report = fixture("report.full");
    let pane = &mut report["agents"][0]["pane"];
    let marker = "synthetic-pane-marker";
    let text = format!("password={marker}");
    for path in ["/tail", "/attention/reason", "/attention/payload/excerpt"] {
        *pane.pointer_mut(path).expect("pane field") = json!(text);
    }
    let decoded = read_report(Body::from(report.to_string()), CAP).await;
    assert!(decoded.is_ok(), "valid report must decode before redaction");
    let decoded = serde_json::to_value(decoded.unwrap()).expect("decoded report");
    let pane = &decoded["agents"][0]["pane"];
    assert!(!pane.to_string().contains(marker));
    for path in ["/attention/fingerprint", "/attention/payload/fingerprint"] {
        assert_eq!(
            pane.pointer(path),
            report["agents"][0]["pane"].pointer(path)
        );
    }
}

#[tokio::test]
async fn report_redacts_nested_sandbox_event_keys_and_values() {
    let mut report = fixture("report.full");
    let marker = "synthetic-sandbox-marker";
    let text = format!("password={marker}");
    report["exits"][0]["sandbox"]["recent_violations"] =
        json!([{ (text.clone()): { "children": [{ (text.clone()): text }, 7, null] } }]);
    let decoded = read_report(Body::from(report.to_string()), CAP).await;
    assert!(
        decoded.is_ok(),
        "valid report events must decode before redaction"
    );
    let decoded = serde_json::to_value(decoded.unwrap()).expect("decoded report");
    let event = &decoded["exits"][0]["sandbox"]["recent_violations"][0];
    assert!(!event.to_string().contains(marker));
    let root = event.as_object().expect("event object");
    let children = &root.values().next().expect("redacted member")["children"];
    assert_eq!(children[1], 7);
    assert!(children[2].is_null());
}

#[tokio::test]
async fn report_refuses_invalid_sandbox_identity_and_agent_events() {
    let full = fixture("report.full");
    assert!(
        read_report(Body::from(full.to_string()), CAP).await.is_ok(),
        "valid sandbox identity must decode"
    );
    for (field, invalid) in [
        ("runtime_version", json!("password=synthetic-version")),
        ("policy_hash", json!("password=synthetic-hash")),
        (
            "denial_operations",
            json!({"password=synthetic-operation": 1}),
        ),
    ] {
        let mut report = full.clone();
        report["exits"][0]["sandbox"][field] = invalid;
        assert_eq!(
            read_report(Body::from(report.to_string()), CAP)
                .await
                .unwrap_err(),
            INVALID
        );
    }
    let mut report = full;
    report["exits"][0]["sandbox"]["recent_violations"] = Value::Null;
    assert_eq!(
        read_report(Body::from(report.to_string()), CAP)
            .await
            .unwrap_err(),
        INVALID
    );
    report["exits"][0]["sandbox"]["recent_violations"] = json!([]);
    report["agents"][0]["sandbox"] = report["exits"][0]["sandbox"].clone();
    report["agents"][0]["sandbox"]["recent_violations"] = json!([{}]);
    assert_eq!(
        read_report(Body::from(report.to_string()), CAP)
            .await
            .unwrap_err(),
        INVALID
    );
}
