//! The transcript mirror over Python's worker ops (`worker/ops.py`,
//! `worker/session_transcript_mirror.py`): each op's call shape, and the fixed answers for a
//! seam with no owner, a failed owner and an unreadable reply.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::TimeDelta;
use gobby_comms::retention::RETENTION_DAYS;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_daemon::lifecycle::worker_exchange::ExchangeDriver;
use gobby_daemon::lifecycle::worker_handshake::{ChannelError, WorkerChannel, WorkerSession};
use gobby_daemon::lifecycle::worker_ops::{StopFlag, WorkerOpClient, WorkerOps};
use gobby_daemon::transcript_mirror_ops::WorkerTranscriptMirror;
use gobby_sessions::transcript_mirror::{MirrorError, MirrorStart, TranscriptMirror};
use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, watch};

const SESSION: &str = "38310000-0000-4000-8000-000000000001";
const MESSAGE: &str = "38310000-0000-4000-8000-000000000002";
const SENTINEL: &str = "private-worker-text-3831";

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
    mirror: WorkerTranscriptMirror<ScriptedWorker>,
    seen: mpsc::UnboundedReceiver<Value>,
    _driver: ExchangeDriver,
}

/// A pool that never connects: the mirror only reads its lease.
fn pool() -> Arc<Pool> {
    let settings = PoolSettings {
        max_size: 2,
        application_name: "gobby-gdaemon-transcript-mirror-test".into(),
        acquire_timeout: Duration::from_secs(1),
    };
    let pool = Pool::build("postgresql://unused@127.0.0.1/unused", settings);
    Arc::new(pool.expect("build without connecting"))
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
        mirror: WorkerTranscriptMirror::new(pool(), WorkerOps::new(watch::channel(Some(ops)).1)),
        seen,
        _driver: driver,
    }
}

fn metadata() -> Map<String, Value> {
    let Value::Object(map) = json!({"source": "fixture", "turn": 2}) else {
        unreachable!("a literal object")
    };
    map
}

fn failed_without(text: &str, error: &MirrorError) -> bool {
    matches!(error, MirrorError::Failed(message) if !message.contains(text))
}

#[tokio::test]
async fn transcript_mirror_ops_send_python_call_shapes() {
    let mut rig = rig([
        ("result", Value::Null),
        ("result", Value::Null),
        ("result", Value::Null),
        ("result", json!(42)),
        ("result", Value::Null),
        ("result", json!(true)),
    ]);
    let metadata = metadata();
    let mirror = &rig.mirror;

    assert_eq!(
        mirror
            .mirror_session_message(SESSION, MESSAGE, "hello", Some(&metadata))
            .await,
        Ok(())
    );
    assert_eq!(
        mirror
            .mirror_session_message(SESSION, MESSAGE, "hello", None)
            .await,
        Ok(())
    );
    assert_eq!(mirror.retry_transcript_deliveries(SESSION).await, Ok(()));
    assert_eq!(
        mirror.transcript_mirror_start_offset(SESSION).await,
        Ok(Some(MirrorStart {
            offset: 42,
            expired: false,
            kept_for: TimeDelta::days(RETENTION_DAYS),
        }))
    );
    assert_eq!(
        mirror
            .hold_transcript_message(SESSION, MESSAGE, "held", &metadata)
            .await,
        Ok(())
    );
    assert_eq!(
        mirror.get_transcript_delivery(SESSION, MESSAGE).await,
        Ok(true)
    );

    let mut bodies = Vec::new();
    while let Ok(body) = rig.seen.try_recv() {
        bodies.push(body);
    }
    assert_eq!(
        bodies,
        vec![
            json!({"op": "communications.mirror_session_message", "params": {
                "session_id": SESSION, "message_id": MESSAGE, "content": "hello",
                "metadata": {"source": "fixture", "turn": 2},
            }}),
            json!({"op": "communications.mirror_session_message", "params": {
                "session_id": SESSION, "message_id": MESSAGE, "content": "hello",
                "metadata": null,
            }}),
            json!({"op": "communications.retry_transcript_deliveries", "params": {
                "session_id": SESSION,
            }}),
            json!({"op": "communications.transcript_mirror_start_offset", "params": {
                "session_id": SESSION,
            }}),
            json!({"op": "communications.hold_transcript_message", "params": {
                "session_id": SESSION, "message_id": MESSAGE, "content": "held",
                "metadata": {"source": "fixture", "turn": 2},
            }}),
            json!({"op": "communications.get_transcript_delivery", "params": {
                "session_id": SESSION, "message_id": MESSAGE,
            }}),
        ]
    );
}

#[tokio::test]
async fn transcript_mirror_ops_without_an_owner_are_unavailable() {
    let detached = WorkerTranscriptMirror::<ScriptedWorker>::new(
        pool(),
        WorkerOps::new(watch::channel(None).1),
    );
    assert_eq!(
        detached.retry_transcript_deliveries(SESSION).await,
        Err(MirrorError::SeamUnavailable)
    );
    assert_eq!(
        detached.transcript_mirror_start_offset(SESSION).await,
        Err(MirrorError::SeamUnavailable)
    );

    let refusing = rig([
        (
            "error",
            json!({"code": "unknown_command", "message": SENTINEL}),
        ),
        ("error", json!({"code": "not_ready", "message": SENTINEL})),
    ]);
    assert_eq!(
        refusing
            .mirror
            .get_transcript_delivery(SESSION, MESSAGE)
            .await,
        Err(MirrorError::SeamUnavailable)
    );
    assert_eq!(
        refusing
            .mirror
            .hold_transcript_message(SESSION, MESSAGE, "held", &metadata())
            .await,
        Err(MirrorError::SeamUnavailable)
    );
}

#[tokio::test]
async fn transcript_mirror_op_failures_stay_generic() {
    let failing = rig([
        ("error", json!({"code": "op_failed", "message": SENTINEL})),
        ("error", json!({"code": "op_failed", "message": SENTINEL})),
    ]);
    let mirrored = failing
        .mirror
        .mirror_session_message(SESSION, MESSAGE, "hello", None)
        .await
        .expect_err("a failed owner fails the mirror");
    assert!(
        failed_without(SENTINEL, &mirrored),
        "unexpected: {mirrored:?}"
    );
    let offset = failing
        .mirror
        .transcript_mirror_start_offset(SESSION)
        .await
        .expect_err("a failed owner fails the offset");
    assert_eq!(offset, mirrored, "the failure text is fixed");
}

#[tokio::test]
async fn transcript_mirror_unreadable_replies_fail() {
    let unreadable = rig([
        ("result", json!(-1)),
        ("result", json!("yes")),
        ("result", json!({"retried": SENTINEL})),
    ]);
    let mirror = &unreadable.mirror;
    let offset = mirror
        .transcript_mirror_start_offset(SESSION)
        .await
        .expect_err("a negative offset is unreadable");
    let delivery = mirror
        .get_transcript_delivery(SESSION, MESSAGE)
        .await
        .expect_err("a non-boolean delivery answer is unreadable");
    let retried = mirror
        .retry_transcript_deliveries(SESSION)
        .await
        .expect_err("a non-null answer to a unit op is unreadable");
    for error in [&offset, &delivery, &retried] {
        assert!(failed_without(SENTINEL, error), "unexpected: {error:?}");
    }
}
