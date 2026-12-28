//! Newline-delimited JSON control protocol for the gterm host.

use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::io;
use std::sync::{Arc, Mutex as StdMutex};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::net::{unix::OwnedReadHalf, UnixStream};
use tokio::sync::{mpsc, oneshot, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinSet;

use super::backpressure::{enqueue_control, send_event, ControlClose, ControlOutbound};
use super::events::EventReceiver;
use super::ledger::{fingerprint_json, LedgerDecision, OperationLedger};
use super::state::HostState;

pub(super) use crate::protocol::CONTROL_PROTOCOL_VERSION as PROTOCOL_VERSION;
/// Additive features a client may use only when the hello lists them.
/// `terminal_theme`: frame streams accept `ClientMessage::SetTerminalTheme`,
/// and `spawn` accepts a `terminal_theme` field.
/// `host_upgrade`: the host accepts `host_upgrade` and `ping` reports
/// `generation` and `upgrade`.
/// `proxy_attachment_counts`: accepts `AttachProxyTerminal` and reports owner counts.
/// `spawn_clear_env_v1`: `spawn` accepts `clear_env` for an exact child environment.
#[cfg(all(unix, feature = "vt-engine"))]
pub const HOST_CAPABILITIES: &[&str] = &[
    "terminal_theme",
    "host_upgrade",
    "proxy_attachment_counts",
    "spawn_clear_env_v1",
];
#[cfg(not(all(unix, feature = "vt-engine")))]
pub const HOST_CAPABILITIES: &[&str] = &["terminal_theme", "proxy_attachment_counts"];
const MAX_CONTROL_LINE: usize = 2 * 1024 * 1024;
const MAX_INFLIGHT_PER_CONNECTION: usize = 64;

#[derive(Debug, Deserialize)]
pub struct ControlRequest {
    pub method: String,
    #[serde(default)]
    pub id: Option<Value>,
    #[serde(default)]
    pub protocol_version: Option<u32>,
    #[serde(default)]
    pub control_token: Option<String>,
    #[serde(default)]
    pub grace_ms: Option<u64>,
    #[serde(default)]
    pub operation_seq: Option<u64>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

enum RequestRead {
    Request(Box<ControlRequest>),
    InvalidJson,
    Overflow,
    Closed,
}

async fn read_request(
    reader: &mut BufReader<OwnedReadHalf>,
    buffer: &mut Vec<u8>,
) -> io::Result<RequestRead> {
    if buffer.len() > MAX_CONTROL_LINE {
        buffer.clear();
        return Ok(RequestRead::Overflow);
    }
    let remaining = MAX_CONTROL_LINE + 1 - buffer.len();
    let read = (&mut *reader)
        .take(remaining as u64)
        .read_until(b'\n', buffer)
        .await?;
    if buffer.len() > MAX_CONTROL_LINE {
        buffer.clear();
        return Ok(RequestRead::Overflow);
    }
    if read == 0 && buffer.is_empty() {
        return Ok(RequestRead::Closed);
    }
    let mut line = std::mem::take(buffer);
    if line.last() == Some(&b'\n') {
        line.pop();
        if line.last() == Some(&b'\r') {
            line.pop();
        }
    }
    match serde_json::from_slice(&line) {
        Ok(request) => Ok(RequestRead::Request(Box::new(request))),
        Err(_) => Ok(RequestRead::InvalidJson),
    }
}

fn with_id(mut value: Value, id: &Option<Value>) -> Value {
    if let (Some(id), Some(obj)) = (id, value.as_object_mut()) {
        obj.insert("id".to_string(), id.clone());
    }
    value
}

/// Queues a reply. A reply that carries a recorded outcome counts as served
/// only once its write succeeds.
async fn send_reply(
    tx: &mpsc::Sender<ControlOutbound>,
    state: &Arc<HostState>,
    reply: Value,
) -> Result<(), ControlClose> {
    let outbound = match state.served_reply(&reply) {
        Some(on_written) => ControlOutbound::Served(reply, on_written),
        None => ControlOutbound::Reply(reply),
    };
    tx.send(outbound)
        .await
        .map_err(|_| ControlClose::Disconnected)
}

pub async fn handle_connection(stream: UnixStream, state: Arc<HostState>) {
    let conn_id = state.alloc_conn();
    let (reader, writer) = stream.into_split();
    let mut reader = BufReader::new(reader);
    let mut request_buffer = Vec::new();
    let mut authed = false;
    let in_flight = Arc::new(StdMutex::new(HashSet::<String>::new()));
    let permits = Arc::new(Semaphore::new(MAX_INFLIGHT_PER_CONNECTION));
    let outbound_cap = state.config.control_queue_entries.max(1) as usize;
    let deadline = state.config.control_deadline();
    let (outbound_tx, outbound_rx) = mpsc::channel::<ControlOutbound>(outbound_cap);
    let writer_task = tokio::spawn(async move {
        let reason = super::backpressure::write_outbound(writer, outbound_rx, deadline).await;
        if reason != super::backpressure::ControlClose::Disconnected {
            tracing::warn!(conn_id, ?reason, "gterm control writer closed");
        }
    });
    let event_tasks = Arc::new(StdMutex::new(Vec::new()));
    let mut dispatch_tasks = JoinSet::new();
    let (ordered_tx, mut ordered_rx) = mpsc::channel::<QueuedRequest>(MAX_INFLIGHT_PER_CONNECTION);
    let ordered_state = state.clone();
    let ordered_in_flight = in_flight.clone();
    let ordered_outbound = outbound_tx.clone();
    let ordered_task = tokio::spawn(async move {
        let mut ledger = OperationLedger::default();
        while let Some(QueuedRequest {
            request,
            _permit,
            id_key,
        }) = ordered_rx.recv().await
        {
            let result = dispatch_ordered(&ordered_state, conn_id, &request, &mut ledger).await;
            let _ = send_reply(
                &ordered_outbound,
                &ordered_state,
                with_id(result.response, &request.id),
            )
            .await;
            ordered_in_flight
                .lock()
                .expect("in-flight request lock poisoned")
                .remove(&id_key);
        }
    });

    loop {
        let request = match read_request(&mut reader, &mut request_buffer).await {
            Ok(RequestRead::Request(request)) => *request,
            Ok(RequestRead::InvalidJson) => {
                if enqueue_control(&outbound_tx, json!({"ok": false, "error": "invalid_json"}))
                    .is_err()
                {
                    break;
                }
                continue;
            }
            Ok(RequestRead::Overflow) => {
                tracing::warn!(
                    conn_id,
                    reason = "read_overflow",
                    "gterm control reader closed"
                );
                let _ = enqueue_control(
                    &outbound_tx,
                    json!({"ok": false, "error": "control_overflow"}),
                );
                break;
            }
            Ok(RequestRead::Closed) => break,
            Err(err) => {
                tracing::warn!(conn_id, error_kind = ?err.kind(), "gterm control reader closed");
                break;
            }
        };
        let Some(id) = request.id.clone() else {
            if enqueue_control(&outbound_tx, json!({"ok": false, "error": "missing_id"})).is_err() {
                break;
            }
            continue;
        };
        if !authed {
            if request.method != "hello" {
                let _ = enqueue_control(
                    &outbound_tx,
                    with_id(
                        json!({"ok": false, "error": "unauthenticated"}),
                        &request.id,
                    ),
                );
                break;
            }
            let presented = request.control_token.as_deref().unwrap_or("");
            if presented != state.token.as_str() {
                if enqueue_control(
                    &outbound_tx,
                    with_id(json!({"ok": false, "error": "invalid_token"}), &request.id),
                )
                .is_err()
                {
                    break;
                }
                continue;
            }
            let version_in = request.protocol_version.unwrap_or(0);
            if version_in != PROTOCOL_VERSION {
                if enqueue_control(
                    &outbound_tx,
                    with_id(
                        json!({"ok": false, "error": "unsupported_protocol"}),
                        &request.id,
                    ),
                )
                .is_err()
                {
                    break;
                }
                continue;
            }
            authed = true;
            state.claim_control_owner(conn_id).await;
            if enqueue_control(
                &outbound_tx,
                with_id(
                    json!({
                        "ok": true,
                        "host_epoch": state.host_epoch.as_str(),
                        "connection_id": state.writer_id(conn_id),
                        "version": state.version.as_str(),
                        "protocol_version": PROTOCOL_VERSION,
                        "frame_protocol_version": crate::protocol::PROTOCOL_VERSION,
                        "capabilities": HOST_CAPABILITIES,
                    }),
                    &request.id,
                ),
            )
            .is_err()
            {
                break;
            }
            continue;
        }

        let id_key = id.to_string();
        let duplicate = in_flight
            .lock()
            .expect("in-flight request lock poisoned")
            .contains(&id_key);
        if duplicate {
            if enqueue_control(
                &outbound_tx,
                with_id(json!({"ok": false, "error": "duplicate_id"}), &request.id),
            )
            .is_err()
            {
                break;
            }
            continue;
        }
        let Ok(permit) = permits.clone().try_acquire_owned() else {
            if enqueue_control(
                &outbound_tx,
                with_id(
                    json!({"ok": false, "error": "too_many_inflight"}),
                    &request.id,
                ),
            )
            .is_err()
            {
                break;
            }
            continue;
        };
        in_flight
            .lock()
            .expect("in-flight request lock poisoned")
            .insert(id_key.clone());
        if is_mutating(&request.method) {
            if ordered_tx
                .send(QueuedRequest {
                    request,
                    _permit: permit,
                    id_key: id_key.clone(),
                })
                .await
                .is_err()
            {
                in_flight
                    .lock()
                    .expect("in-flight request lock poisoned")
                    .remove(&id_key);
            }
            continue;
        }
        let task_state = state.clone();
        let task_in_flight = in_flight.clone();
        let task_outbound = outbound_tx.clone();
        let task_event_tasks = event_tasks.clone();
        dispatch_tasks.spawn(async move {
            let _permit = permit;
            let DispatchResult {
                response,
                events,
                replied,
            } = dispatch(&task_state, conn_id, &request).await;
            if let Some(events) = events {
                let event_outbound = task_outbound.clone();
                let event_task = tokio::spawn(recv_event(events, event_outbound));
                task_event_tasks
                    .lock()
                    .expect("event task lock poisoned")
                    .push(event_task);
            }
            let _ = send_reply(&task_outbound, &task_state, with_id(response, &request.id)).await;
            if let Some(replied) = replied {
                let _ = replied.send(());
            }
            task_in_flight
                .lock()
                .expect("in-flight request lock poisoned")
                .remove(&id_key);
        });
        while dispatch_tasks.try_join_next().is_some() {}
    }
    dispatch_tasks.abort_all();
    while dispatch_tasks.join_next().await.is_some() {}
    drop(ordered_tx);
    ordered_task.abort();
    let _ = ordered_task.await;
    for task in event_tasks
        .lock()
        .expect("event task lock poisoned")
        .drain(..)
    {
        task.abort();
    }
    state.on_control_disconnect(conn_id).await;
    drop(outbound_tx);
    let _ = writer_task.await;
}

/// Forward one subscriber's events onto the connection's outbound queue.
///
/// Waiting for capacity instead of giving up on a momentarily full queue is
/// what makes `event_overflow` reachable: that marker is the last thing the
/// subscriber's channel holds, so a try-send that dropped it would take away
/// the one message explaining why the events stopped. A peer that never drains
/// is still bounded, because `write_outbound` closes it at `control_deadline`
/// and dropping the receiver ends this loop.
async fn recv_event(mut rx: EventReceiver, outbound: mpsc::Sender<ControlOutbound>) {
    while let Some(event) = rx.recv().await {
        if send_event(&outbound, event).await.is_err() {
            break;
        }
    }
}

struct DispatchResult {
    response: Value,
    events: Option<EventReceiver>,
    /// Fired once `response` is queued on the connection.
    replied: Option<oneshot::Sender<()>>,
}

struct QueuedRequest {
    request: ControlRequest,
    _permit: OwnedSemaphorePermit,
    id_key: String,
}

fn is_mutating(method: &str) -> bool {
    matches!(
        method,
        "spawn" | "kill" | "resize" | "write" | "write_batch"
    )
}

async fn dispatch_ordered(
    state: &Arc<HostState>,
    conn_id: u64,
    request: &ControlRequest,
    ledger: &mut OperationLedger,
) -> DispatchResult {
    if request.method == "spawn" && state.draining.load(std::sync::atomic::Ordering::SeqCst) {
        return DispatchResult {
            response: json!({"ok": false, "error": "host_draining"}),
            events: None,
            replied: None,
        };
    }
    let Some(seq) = request.operation_seq else {
        return DispatchResult {
            response: json!({"ok": false, "error": "operation_seq_required"}),
            events: None,
            replied: None,
        };
    };
    let fingerprint = fingerprint_json(&request.method, &Value::Object(request.extra.clone()));
    match ledger.decide(seq, fingerprint) {
        LedgerDecision::Gap => DispatchResult {
            response: json!({"ok": false, "error": "operation_gap"}),
            events: None,
            replied: None,
        },
        LedgerDecision::Expired => DispatchResult {
            response: json!({"ok": false, "error": "operation_expired"}),
            events: None,
            replied: None,
        },
        LedgerDecision::FingerprintMismatch => DispatchResult {
            response: json!({"ok": false, "error": "operation_conflict"}),
            events: None,
            replied: None,
        },
        LedgerDecision::Replay(outcome) => DispatchResult {
            response: outcome,
            events: None,
            replied: None,
        },
        LedgerDecision::Execute => {
            let result = dispatch(state, conn_id, request).await;
            ledger.record(seq, fingerprint, result.response.clone());
            result
        }
    }
}

async fn dispatch(
    state: &Arc<HostState>,
    conn_id: u64,
    request: &ControlRequest,
) -> DispatchResult {
    let response = match request.method.as_str() {
        "ping" => state.ping_json().await,
        "list" => {
            state.expire_prepared().await;
            state.list_json().await
        }
        "host_shutdown" => state.begin_shutdown(request.grace_ms.unwrap_or(0)),
        #[cfg(all(unix, feature = "vt-engine"))]
        "host_upgrade" => {
            let (response, replied) = super::upgrade::host_upgrade(state, &request.extra).await;
            return DispatchResult {
                response,
                events: None,
                replied,
            };
        }
        "spawn" if state.draining.load(std::sync::atomic::Ordering::SeqCst) => {
            json!({"ok": false, "error": "host_draining"})
        }
        "reserve_observer" => state.reserve_observer(conn_id, &request.extra).await,
        "release_observer" => state.release_observer(&request.extra).await,
        "spawn" => state.spawn(conn_id, &request.extra).await,
        "spawn_commit" => state.spawn_commit(&request.extra).await,
        "kill" => state.kill(&request.extra, request.grace_ms).await,
        "resize" => state.resize(&request.extra).await,
        "write" => state.write(conn_id, &request.extra).await,
        "write_batch" => state.write_batch(conn_id, &request.extra).await,
        "snapshot" => state.snapshot(&request.extra).await,
        "subscribe_events" => {
            let (ack, rx) = state
                .subscribe_events(request.extra.get("since").and_then(Value::as_u64))
                .await;
            return DispatchResult {
                response: ack,
                events: Some(rx),
                replied: None,
            };
        }
        other => json!({"ok": false, "error": format!("unknown_method:{other}")}),
    };
    DispatchResult {
        response,
        events: None,
        replied: None,
    }
}
