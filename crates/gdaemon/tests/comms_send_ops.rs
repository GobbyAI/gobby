//! Adapter sends over Python's `communications.send` worker op (`worker/ops.py`,
//! `worker/services.py`): the call shape of each mode, each tagged outcome, and the answers
//! for a seam with no owner, a raising owner and an unreadable reply.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use gobby_comms::send::{CommsSend, SendError, SendOutcome, SendRequest};
use gobby_daemon::comms_send_ops::WorkerCommsSend;
use gobby_daemon::lifecycle::worker_exchange::ExchangeDriver;
use gobby_daemon::lifecycle::worker_handshake::{ChannelError, WorkerChannel, WorkerSession};
use gobby_daemon::lifecycle::worker_ops::{StopFlag, WorkerOpClient, WorkerOps};
use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, watch};

const CHANNEL: &str = "synthetic-channel-4829";
const SESSION: &str = "48290000-0000-4000-8000-000000000001";
const MESSAGE_ID: &str = "48290000-0000-4000-8000-000000000002";
const CHANNEL_ID: &str = "48290000-0000-4000-8000-000000000003";
const RAISED: &str = "synthetic owner fault 4829";

/// One scripted reply: the frame key (`result` or `error`) and its body.
type Answer = (&'static str, Value);

/// A worker that records each request body and answers the next scripted reply.
struct ScriptedWorker {
    seen: mpsc::UnboundedSender<Value>,
    answers: Arc<Mutex<VecDeque<Answer>>>,
}

impl WorkerChannel for ScriptedWorker {
    async fn exchange(&mut self, request: &[u8], _limit: usize) -> Result<Vec<u8>, ChannelError> {
        let frame: Value = serde_json::from_slice(request).map_err(|_| ChannelError)?;
        let _ = self.seen.send(frame["body"].clone());
        let (key, body) = self
            .answers
            .lock()
            .expect("the script")
            .pop_front()
            .ok_or(ChannelError)?;
        let mut reply = json!({
            "protocol_version": frame["protocol_version"],
            "generation": frame["generation"],
            "operation_id": frame["operation_id"],
        });
        reply[key] = body;
        serde_json::to_vec(&reply).map_err(|_| ChannelError)
    }
}

struct Rig {
    sender: WorkerCommsSend<ScriptedWorker>,
    seen: mpsc::UnboundedReceiver<Value>,
    _driver: ExchangeDriver,
}

fn rig(answers: impl IntoIterator<Item = Answer>) -> Rig {
    let (seen_tx, seen) = mpsc::unbounded_channel();
    let worker = ScriptedWorker {
        seen: seen_tx,
        answers: Arc::new(Mutex::new(answers.into_iter().collect())),
    };
    let (retire, _retires) = mpsc::unbounded_channel();
    let session = WorkerSession::new(1).expect("the generation is nonzero");
    let (driver, client) = ExchangeDriver::spawn(worker, session, retire.clone());
    let ops = WorkerOpClient::new(client, driver.generation(), StopFlag::new(), retire);
    Rig {
        sender: WorkerCommsSend::new(WorkerOps::new(watch::channel(Some(ops)).1)),
        seen,
        _driver: driver,
    }
}

fn object(value: Value) -> Map<String, Value> {
    let Value::Object(map) = value else {
        unreachable!("a literal object")
    };
    map
}

/// A stored message as Python's `dataclasses.asdict(CommsMessage)` encodes it on the wire.
fn stored(status: &str, error: Option<&str>) -> Map<String, Value> {
    object(json!({
        "id": MESSAGE_ID,
        "channel_id": CHANNEL_ID,
        "direction": "outbound",
        "content": "hello",
        "created_at": "2026-12-17T22:00:00+00:00",
        "identity_id": null,
        "content_type": "text",
        "platform_message_id": "platform-1",
        "platform_thread_id": null,
        "session_id": SESSION,
        "status": status,
        "error": error,
        "metadata_json": {"thread_id": "t-1"},
    }))
}

fn message_request(session_id: Option<&str>, metadata: Option<Map<String, Value>>) -> SendRequest {
    SendRequest::Message {
        channel_name: CHANNEL.to_owned(),
        content: "hello".to_owned(),
        session_id: session_id.map(str::to_owned),
        metadata,
        callback_project_id: None,
    }
}

fn proactive_request() -> SendRequest {
    SendRequest::Proactive {
        channel_name: CHANNEL.to_owned(),
        conversation_id: "conversation-1".to_owned(),
        content: "ping".to_owned(),
        content_type: "markdown".to_owned(),
    }
}

fn drain(seen: &mut mpsc::UnboundedReceiver<Value>) -> Vec<Value> {
    let mut bodies = Vec::new();
    while let Ok(body) = seen.try_recv() {
        bodies.push(body);
    }
    bodies
}

#[tokio::test]
async fn comms_send_ops_send_python_call_shapes() {
    let mut rig = rig([
        (
            "result",
            json!({"outcome": "sent", "message": stored("sent", None), "error": null,
                   "error_type": null}),
        ),
        (
            "result",
            json!({"outcome": "failed", "message": stored("failed", Some("platform refused")),
                   "error": "platform refused", "error_type": null}),
        ),
        (
            "result",
            json!({"outcome": "sent", "message": stored("sent", None), "error": null,
                   "error_type": null}),
        ),
    ]);
    let metadata = object(json!({"thread_id": "t-1", "content_type": "markdown"}));

    assert_eq!(
        rig.sender
            .send(&message_request(Some(SESSION), Some(metadata)))
            .await,
        Ok(SendOutcome::Sent(stored("sent", None)))
    );
    assert_eq!(
        rig.sender.send(&message_request(None, None)).await,
        Ok(SendOutcome::Failed {
            message: stored("failed", Some("platform refused")),
            error: Some("platform refused".to_owned()),
        })
    );
    assert_eq!(
        rig.sender.send(&proactive_request()).await,
        Ok(SendOutcome::Sent(stored("sent", None)))
    );

    assert_eq!(
        drain(&mut rig.seen),
        vec![
            json!({"op": "communications.send", "params": {
                "mode": "message", "channel_name": CHANNEL, "content": "hello",
                "session_id": SESSION,
                "metadata": {"thread_id": "t-1", "content_type": "markdown"},
                "conversation_id": null, "content_type": null,
            }}),
            json!({"op": "communications.send", "params": {
                "mode": "message", "channel_name": CHANNEL, "content": "hello",
                "session_id": null, "metadata": null,
                "conversation_id": null, "content_type": null,
            }}),
            json!({"op": "communications.send", "params": {
                "mode": "proactive", "channel_name": CHANNEL, "content": "ping",
                "session_id": null, "metadata": null,
                "conversation_id": "conversation-1", "content_type": "markdown",
            }}),
        ]
    );
}

#[tokio::test]
async fn comms_send_ops_refusals_keep_python_text() {
    let rig = rig([
        (
            "result",
            json!({"outcome": "not_found", "message": null,
                   "error": "Channel 'synthetic-channel-4829' not found or not active",
                   "error_type": "ChannelNotFoundError"}),
        ),
        (
            "result",
            json!({"outcome": "invalid", "message": null,
                   "error": "session_id must identify the caller", "error_type": "ValueError"}),
        ),
    ]);
    assert_eq!(
        rig.sender.send(&message_request(None, None)).await,
        Ok(SendOutcome::NotFound(
            "Channel 'synthetic-channel-4829' not found or not active".to_owned()
        ))
    );
    assert_eq!(
        rig.sender.send(&message_request(Some(SESSION), None)).await,
        Ok(SendOutcome::Invalid {
            error: "session_id must identify the caller".to_owned(),
            error_type: "ValueError".to_owned(),
        })
    );
}

#[tokio::test]
async fn comms_send_ops_without_an_owner_are_unavailable() {
    let detached = WorkerCommsSend::<ScriptedWorker>::new(WorkerOps::new(watch::channel(None).1));
    assert_eq!(
        detached.send(&message_request(None, None)).await,
        Err(SendError::Unavailable)
    );

    let refusing = rig([
        (
            "error",
            json!({"code": "unknown_command", "message": RAISED}),
        ),
        ("error", json!({"code": "not_ready", "message": RAISED})),
        (
            "result",
            json!({"outcome": "unavailable", "message": null, "error": null,
                   "error_type": null}),
        ),
    ]);
    for request in [
        message_request(None, None),
        proactive_request(),
        message_request(Some(SESSION), None),
    ] {
        assert_eq!(
            refusing.sender.send(&request).await,
            Err(SendError::Unavailable)
        );
    }
}

#[tokio::test]
async fn comms_send_ops_raised_owner_keeps_its_text() {
    let raising = rig([("error", json!({"code": "op_failed", "message": RAISED}))]);
    assert_eq!(
        raising.sender.send(&proactive_request()).await,
        Err(SendError::Raised(RAISED.to_owned()))
    );
}

#[tokio::test]
async fn comms_send_ops_unreadable_replies_are_unknown() {
    let unreadable = rig([
        (
            "result",
            json!({"outcome": "queued", "message": stored("sent", None)}),
        ),
        (
            "result",
            json!({"outcome": "sent", "message": null, "error": null}),
        ),
        (
            "result",
            json!({"outcome": "failed", "message": "not an object", "error": null}),
        ),
        (
            "result",
            json!({"outcome": "not_found", "message": null, "error": 7}),
        ),
        (
            "result",
            json!({"outcome": "invalid", "message": null, "error": "bad", "error_type": null}),
        ),
        ("result", json!(["sent"])),
    ]);
    for _ in 0..6 {
        assert_eq!(
            unreadable.sender.send(&message_request(None, None)).await,
            Err(SendError::Unknown)
        );
    }
}
