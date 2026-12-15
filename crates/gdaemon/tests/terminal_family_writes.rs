//! Native terminal writes enter through the same authenticated bridge as attachments.

use std::sync::Arc;

use gobby_core::family::FamilyContext;
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

use super::terminal_family_ws::terminal_bridge;

const TERMINAL_ID: &str = "00000000-0000-0000-0000-000000000003";

#[tokio::test]
async fn terminal_input_refuses_missing_attachment_before_the_worker() {
    assert_eq!(
        missing_attachment_reply("terminal_input", "data").await,
        attachment_required()
    );
}

#[tokio::test]
async fn terminal_paste_refuses_missing_attachment_before_the_worker() {
    assert_eq!(
        missing_attachment_reply("terminal_paste", "text").await,
        attachment_required()
    );
}

async fn missing_attachment_reply(write_type: &str, payload_key: &str) -> Value {
    let (mut bridge, authorization) =
        terminal_bridge(Arc::new(FamilyContext::unconfigured())).await;
    let welcome = r#"{"type":"welcome"}"#;
    let (mut public, mut worker) = bridge
        .open(&[("authorization", &authorization)], false, Some(welcome))
        .await;
    assert_eq!(public.text("bridged welcome").await, welcome);

    let mut request = json!({
        "type": write_type,
        "terminal_id": TERMINAL_ID,
        "client_write_seq": 1,
    });
    request[payload_key] = json!("fixture input");
    public.send(Message::text(request.to_string())).await;

    let marker = Message::text(r#"{"type":"fixture_unclaimed_marker"}"#);
    public.send(marker.clone()).await;
    assert_eq!(
        worker
            .next("only the unclaimed marker reaches Python")
            .await,
        marker,
        "{write_type} must be claimed by the native terminal family"
    );

    serde_json::from_str(&public.text("terminal write refusal").await)
        .expect("terminal write outcome JSON")
}

fn attachment_required() -> Value {
    json!({
        "type": "terminal_write_outcome",
        "terminal_id": TERMINAL_ID,
        "attachment_id": null,
        "client_write_seq": 1,
        "outcome": "refused",
        "reason": "attachment_required",
    })
}
