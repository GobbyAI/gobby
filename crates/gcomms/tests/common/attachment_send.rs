#![allow(dead_code)] // Each test binary uses a different subset.

//! A recording [`AttachmentSend`] for the attachment tool and route tests, and the recorded
//! rows the contract cases answer.

use std::sync::Mutex;

use gobby_comms::attachment_send::{
    AttachmentCall, AttachmentOutcome, AttachmentSend, AttachmentSendRequest, SendError,
};
use serde_json::{Map, Value, json};

/// The fixed cap the fake answers ([`AttachmentSend::max_bytes`]).
pub const FAKE_MAX_BYTES: u64 = 64 * 1024 * 1024;

/// What one send saw: the request and the bytes it carried.
#[derive(Debug, Clone)]
pub struct Seen {
    pub request: AttachmentSendRequest,
    pub bytes: Option<Vec<u8>>,
}

/// Answers every send with one outcome and records what each send saw.
pub struct FakeSend {
    outcome: Mutex<Result<AttachmentOutcome, SendError>>,
    seen: Mutex<Vec<Seen>>,
}

impl FakeSend {
    pub fn answering(outcome: Result<AttachmentOutcome, SendError>) -> Self {
        Self {
            outcome: Mutex::new(outcome),
            seen: Mutex::new(Vec::new()),
        }
    }

    /// A fake whose sends answer the recorded Slack success.
    pub fn sent() -> Self {
        Self::answering(Ok(slack_sent()))
    }

    pub fn set_outcome(&self, outcome: Result<AttachmentOutcome, SendError>) {
        *self.outcome.lock().expect("outcome lock") = outcome;
    }

    pub fn seen(&self) -> Vec<Seen> {
        self.seen.lock().expect("seen lock").clone()
    }

    /// The only send, when exactly one ran.
    pub fn only(&self) -> Option<Seen> {
        let seen = self.seen();
        (seen.len() == 1).then(|| seen[0].clone())
    }
}

impl AttachmentSend for FakeSend {
    fn send_attachment<'a>(&'a self, request: &'a AttachmentSendRequest) -> AttachmentCall<'a> {
        Box::pin(async move {
            let seen = Seen {
                request: request.clone(),
                bytes: Some(request.bytes.clone()),
            };
            self.seen.lock().expect("seen lock").push(seen);
            self.outcome.lock().expect("outcome lock").clone()
        })
    }

    fn max_bytes(&self) -> Option<u64> {
        Some(FAKE_MAX_BYTES)
    }
}

pub fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        other => panic!("not an object: {other}"),
    }
}

/// The recorded Slack attachment rows (`tests/contracts/v3/comms_attachment.json`), as
/// Python's `asdict` gives them.
pub fn slack_rows() -> (Map<String, Value>, Map<String, Value>) {
    let case: Value = serde_json::from_str(include_str!(
        "../../../../tests/contracts/v3/comms_attachment.json"
    ))
    .expect("the recorded case");
    (
        object(case["response"]["body"]["message"].clone()),
        object(case["response"]["body"]["attachment"].clone()),
    )
}

pub fn slack_sent() -> AttachmentOutcome {
    let (message, attachment) = slack_rows();
    AttachmentOutcome::Sent {
        message,
        attachment,
    }
}

/// Full rows whose projected fields are those of a recorded MCP success
/// (`response.result.message` and `.attachment`), with the other `asdict` fields beside them.
pub fn rows_for_mcp_result(result: &Value) -> (Map<String, Value>, Map<String, Value>) {
    let mut message = object(result["message"].clone());
    message.insert(
        "channel_id".into(),
        json!("5b0c7a1e-3f2d-4c8a-9e61-0c0a0c0a0001"),
    );
    message.insert("direction".into(), json!("outbound"));
    message.insert("content_type".into(), json!("attachment"));
    message.insert(
        "metadata_json".into(),
        json!({"platform_destination": "C0CORPUS0001"}),
    );
    message.insert("created_at".into(), json!("2026-01-02T03:04:05+00:00"));
    let mut attachment = object(result["attachment"].clone());
    attachment.insert(
        "machine_id".into(),
        json!("21000000-0000-4000-8000-000000000002"),
    );
    attachment.insert("local_path".into(), Value::Null);
    attachment.insert("created_at".into(), json!("2026-01-02T03:04:05+00:00"));
    (message, attachment)
}

/// The text a recorded `@large_body:<n>@` placeholder stands for
/// (`tests/contracts/pilot_large_body.py`): the synthetic sentence repeated, cut to `n` bytes.
pub fn large_body(bytes: usize) -> String {
    "synthetic large body text. "
        .repeat(bytes / 27 + 1)
        .chars()
        .take(bytes)
        .collect()
}
