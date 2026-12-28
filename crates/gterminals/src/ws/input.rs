//! Attach-scoped write admission and delivery for the native WebSocket family.

use std::sync::Arc;
use std::time::Duration;

use gobby_core::family::websocket::{WsConnectionId, WsHandlerError};
use serde_json::json;
use uuid::Uuid;

use super::lifecycle::{Request, wire_id};
use super::{OperatorWrite, TerminalLease, control, locked};
use crate::leases::{Attachment, Error, Requester, WriteAdmit};
use crate::turn_observer::{OperatorWriteOutcome, TerminalTurnObserver};
use crate::write::{Kind, LeaseClaim};
use crate::ws_protocol::{TERMINAL_WS_SAFE_INTEGER_MAX, check_paste};

// Same reply window as the Python WebSocket handler's joined-write wait.
const JOIN_TIMEOUT: Duration = Duration::from_secs(2);
const UNCERTAIN: &str = "indeterminate_backend";

pub(super) async fn input(request: Request<'_>) -> Result<(), WsHandlerError> {
    write(
        request,
        Kind::Input,
        request.data["data"].as_str().unwrap_or_default(),
    )
    .await;
    Ok(())
}

pub(super) async fn paste(request: Request<'_>) -> Result<(), WsHandlerError> {
    let payload = request.data["text"].as_str().unwrap_or_default();
    if let Err(error) = check_paste(payload) {
        reply(request, "refused", Some(error.code())).await;
    } else {
        write(request, Kind::Paste, payload).await;
    }
    Ok(())
}

async fn write(request: Request<'_>, kind: Kind, payload: &str) {
    if request.data["attachment_id"]
        .as_str()
        .is_none_or(str::is_empty)
    {
        reply(request, "refused", Some("attachment_required")).await;
        return;
    };
    let Some(terminal_id) = request.data["terminal_id"].as_str() else {
        return;
    };
    let owned = control::owned(&request)
        .filter(|(_, token, _)| Uuid::parse_str(terminal_id).ok() == Some(token.terminal_id));
    let Some((lease, token, requester)) = owned else {
        reply(request, "refused", Some("stale_attachment")).await;
        return;
    };
    let Some(seq) = request.data["client_write_seq"]
        .as_u64()
        .filter(|seq| *seq <= TERMINAL_WS_SAFE_INTEGER_MAX)
    else {
        reply(request, "refused", Some("safe_integer_overflow")).await;
        return;
    };

    let registry = lease.registry();
    let generation = registry.snapshot(token.terminal_id).await.generation;
    match registry
        .admit_write(
            token,
            requester,
            generation,
            seq,
            kind.as_str(),
            payload.as_bytes(),
        )
        .await
    {
        Err(error) => reply(request, "refused", Some(admission_refusal(&error))).await,
        Ok(WriteAdmit::Replay { outcome, reason }) => {
            reply(request, &outcome, reason.as_deref()).await;
        }
        Ok(WriteAdmit::JoinInflight) => {
            match tokio::time::timeout(JOIN_TIMEOUT, registry.join_write(token, requester, seq))
                .await
            {
                Ok(Some((outcome, reason))) => reply(request, &outcome, reason.as_deref()).await,
                _ => reply(request, "indeterminate", Some(UNCERTAIN)).await,
            }
        }
        Ok(WriteAdmit::New) => {
            let write = OperatorWrite {
                lease: LeaseClaim {
                    attachment_id: token.id,
                    generation,
                },
                action_key: format!("ws:{}:{seq}", wire_id(token.id)),
                kind,
                payload: payload.to_owned(),
            };
            let lease = Arc::clone(lease);
            let connection = request.connection.id;
            let observer = lease.turn_observer().or_else(|| {
                request
                    .context
                    .extension::<Arc<dyn TerminalTurnObserver>>()
                    .as_deref()
                    .cloned()
            });
            // The socket can cancel its reply. An admitted effect still settles
            // its sequence and notifies the observer, even if that socket closes.
            let delivery = tokio::spawn(async move {
                let result = deliver(&lease, connection, token, requester, &write).await;
                let (outcome, reason) = wire(&result);
                let _ = lease
                    .registry()
                    .complete_write(token, requester, seq, outcome, reason)
                    .await;
                if let Some(observer) = observer {
                    let payload = if write.kind == Kind::Input {
                        write.payload.as_str()
                    } else {
                        ""
                    };
                    observer.admitted_write(token.terminal_id, token.id, seq, payload, &result);
                }
                result
            });
            match delivery.await {
                Ok(result) => {
                    let (outcome, reason) = wire(&result);
                    reply(request, outcome, reason).await;
                }
                Err(_) => {
                    let _ = registry
                        .complete_write(token, requester, seq, "indeterminate", Some(UNCERTAIN))
                        .await;
                    reply(request, "indeterminate", Some(UNCERTAIN)).await;
                }
            }
        }
    }
}

async fn deliver(
    lease: &TerminalLease,
    connection: WsConnectionId,
    token: Attachment,
    requester: Requester,
    write: &OperatorWrite,
) -> OperatorWriteOutcome {
    let guard = lease.registry().lock(token.terminal_id).await;
    if lease
        .registry()
        .check_write_lease(token, requester, write.lease.generation)
        .await
        .is_err()
    {
        return OperatorWriteOutcome::Refused {
            reason: "lease_lost".into(),
        };
    }
    let terminal = locked(&lease.connections)
        .get(&connection)
        .and_then(|state| state.attachments.get(&token.id))
        .map(|held| Arc::clone(&held.terminal));
    let Some(terminal) = terminal else {
        return OperatorWriteOutcome::Refused {
            reason: "lease_lost".into(),
        };
    };
    let result = lease
        .effects()
        .operator_write(&guard, &terminal, write)
        .await
        .unwrap_or_else(|_| OperatorWriteOutcome::Refused {
            reason: "runtime_unavailable".into(),
        });
    if result == OperatorWriteOutcome::Delivered
        && terminal.automatic_write_quarantined_at.is_some()
        && let Some(held) = locked(&lease.connections)
            .get_mut(&connection)
            .and_then(|state| state.attachments.get_mut(&token.id))
    {
        // A later write reuses this verified row. Match Python's attachment
        // record, which clears its cached quarantine fields on delivery.
        let terminal = Arc::make_mut(&mut held.terminal);
        terminal.automatic_write_quarantined_at = None;
        terminal.automatic_write_quarantine_action_key = None;
    }
    result
}

fn admission_refusal(error: &Error) -> &'static str {
    match error {
        Error::StaleAttachment => "stale_attachment",
        Error::Held | Error::StaleGeneration => "held",
        Error::WriteConflict => "write_seq_conflict",
        Error::WriteExpired => "write_seq_expired",
        Error::WriteCapacity => "write_seq_capacity",
        Error::SafeIntegerOverflow => "safe_integer_overflow",
        _ => "runtime_unavailable",
    }
}

fn wire(result: &OperatorWriteOutcome) -> (&'static str, Option<&str>) {
    match result {
        OperatorWriteOutcome::Delivered => ("delivered", None),
        OperatorWriteOutcome::Refused { reason } => ("refused", Some(reason)),
        OperatorWriteOutcome::Indeterminate { reason } => ("indeterminate", Some(reason)),
    }
}

async fn reply(request: Request<'_>, outcome: &str, reason: Option<&str>) {
    let _ = request
        .reply(&json!({
            "type": "terminal_write_outcome",
            "terminal_id": request.data["terminal_id"],
            "attachment_id": request.data["attachment_id"],
            "client_write_seq": request.data["client_write_seq"],
            "outcome": outcome,
            "reason": reason,
        }))
        .await;
}
