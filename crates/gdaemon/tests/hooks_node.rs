//! Node hook ingress: the node door's unreadable-body refusal.
//!
//! A hook body that is not JSON, or JSON nested past serde_json's limit of 128, is refused
//! with 422 before any relay, cwd observation or ledger effect
//! (`crates/gdaemon/src/nodes/hooks/ingress.rs::execute`). Before that refusal the door
//! parsed with `serde_json::from_slice(..).unwrap_or(Value::Null)` and relayed the body.

use axum::body::{Body, to_bytes};
use axum::http::{Method, Request};
use gobby_daemon::front_door::FrontDoor;
use serde_json::{Value, json};

use super::node_support::{NODE_KEY, NodeHome, fake_hub::FakeHub};

const HOOK_PATH: &str = "/api/hooks/execute";
const UNREADABLE_ENVELOPE: &str = "n-1767225600000-unreadable-body";

/// A body cut off mid-object. It names a cwd and the v1 capability first, so a lenient
/// parser would observe the cwd and claim the envelope.
const MALFORMED: &str =
    r#"{"response_capability":"hook-response.v1","input_data":{"cwd":"/synthetic/checkout"},"#;

/// An object holding 128 nested arrays: 129 levels, one past serde_json's limit
/// (`crates/ghook/tests/contract/unreadable_body.rs::nested_past_limit`).
fn nested_past_limit() -> String {
    format!(
        r#"{{"response_capability":"hook-response.v1","nested":{}{}}}"#,
        "[".repeat(128),
        "]".repeat(128)
    )
}

fn unreadable_post(body: String) -> Request<Body> {
    Request::builder()
        .method(Method::POST)
        .uri(HOOK_PATH)
        .header("authorization", format!("Bearer {NODE_KEY}"))
        .header("x-gobby-envelope-id", UNREADABLE_ENVELOPE)
        .header("content-type", "application/json")
        .body(Body::from(body))
        .expect("a hook request")
}

async fn observe(response: axum::http::Response<Body>) -> anyhow::Result<Value> {
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), 1 << 20).await?;
    let body = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    Ok(json!({"status": status, "body": body}))
}

/// The node door refuses an unreadable hook body with 422 before it relays, observes a cwd
/// or touches the ledger.
#[tokio::test]
async fn node_unreadable_body_refused_before_relay() -> anyhow::Result<()> {
    for (name, body) in [
        ("malformed", MALFORMED.to_owned()),
        ("nested past the limit", nested_past_limit()),
    ] {
        let hub = FakeHub::start().await?;
        let node = NodeHome::new(&hub)?;
        let answer = FrontDoor::node(node.node.clone(), false)
            .handle(unreadable_post(body), "127.0.0.1:12345".parse()?, false)
            .await;
        assert_eq!(
            observe(answer).await?,
            json!({"status": 422, "body": {"status": "refused", "code": "hook_body_unreadable"}}),
            "{name}: the node door's answer"
        );
        // A relayed unreadable body panics the fake hub's recorder before it records, so
        // this assertion alone cannot see a relay; the status above does. A cwd observation
        // would POST a checkout registration to the same hub.
        assert!(hub.requests().is_empty(), "{name}: the hub saw a request");
        let ledger = &node.node.hook_ledger;
        assert!(
            ledger.marker(UNREADABLE_ENVELOPE).await?.is_none(),
            "{name}: a ledger marker was written"
        );
        assert!(
            !ledger.is_processed(UNREADABLE_ENVELOPE).await?,
            "{name}: the envelope was processed"
        );
        hub.shutdown().await;
    }
    Ok(())
}
