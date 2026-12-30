//! Writer-lease control, viewer focus, and terminal create and kill.

use std::sync::Arc;

use chrono::Utc;
use gobby_core::family::FramePublisher;
use gobby_core::family::websocket::WsHandlerError;
use serde_json::{Value, json};
use uuid::Uuid;

use super::attach::{OWNERSHIP_REASON, require_machine_owned};
use super::lifecycle::{Request, wire_id};
use super::{CreateTerminal, TerminalLease, locked};
use crate::leases::{Attachment, Control, Error, Requester, dimensions};
use crate::repository::{State, Terminal};
use crate::ws_protocol::{inventory_item, is_falsy, isoformat};

/// The project of a terminal that belongs to no other.
const GLOBAL_PROJECT: &str = "00000000-0000-0000-0000-000000000002";

/// `MAX_RESULT_CODE_LENGTH` in Python's `terminal_ws_create.py`.
const RESULT_CODE_CHARS: usize = 128;

/// The requested attachment, when this connection created it.
pub(super) fn owned<'a>(
    request: &Request<'a>,
) -> Option<(&'a Arc<TerminalLease>, Attachment, Requester)> {
    let lease = request.lease?;
    let id = request.data["attachment_id"].as_str()?;
    let (token, requester) = lease.created_by(request.connection.id, id)?;
    Some((lease, token, requester))
}

fn control_result(request: &Request<'_>, control: Option<&Control>) -> Value {
    let mut result = json!({
        "type": "terminal_control_result",
        "attachment_id": request.data["attachment_id"].as_str().unwrap_or_default(),
        "granted": control.is_some_and(|control| control.granted),
        "reason": match control {
            Some(control) => control.reason.as_deref(),
            // The same answer as for an unknown attachment, so a foreign
            // connection learns nothing.
            None => Some("stale_attachment"),
        },
    });
    if let Some(control) = control {
        result["lease_generation"] = json!(control.generation);
    }
    result
}

pub(super) async fn take(request: Request<'_>) -> Result<(), WsHandlerError> {
    let Some((lease, token, requester)) = owned(&request) else {
        let _ = request.reply(&control_result(&request, None)).await;
        return Ok(());
    };
    let named = request.data["terminal_id"].as_str().unwrap_or_default();
    let named = Uuid::parse_str(named).ok();
    let control = if named == Some(token.terminal_id) {
        let takeover = !is_falsy(&request.data["takeover"]);
        match lease
            .registry()
            .take_control(token, requester, takeover)
            .await
        {
            Ok(control) => Some(control),
            Err(Error::StaleAttachment) => None,
            Err(_) => return Err(WsHandlerError),
        }
    } else {
        // Python answers with the generation of the terminal the message named.
        let view = lease.registry().snapshot(named.unwrap_or_default()).await;
        Some(Control {
            granted: false,
            reason: Some("stale_attachment".into()),
            generation: view.generation,
            displaced: None,
            sizing: None,
        })
    };
    if let Some(Control {
        granted: true,
        displaced: Some(displaced),
        generation,
        ..
    }) = control
    {
        let event = json!({
            "type": "terminal_lease_lost",
            "attachment_id": wire_id(displaced),
            "holder": wire_id(token.id),
            "lease_generation": generation,
        });
        let mut clients = request
            .handle
            .map(|handle| locked(&handle.clients).clone())
            .unwrap_or_default();
        clients
            .entry(request.connection.id)
            .or_insert_with(|| Arc::clone(&request.connection.sender));
        let clients: Vec<_> = clients.into_values().collect();
        lease.publish_to(event, &clients).await;
    }
    if let Some(control) = &control {
        if control.granted {
            super::sizing::declare_holder_theme(lease, request.connection.id, token).await;
        }
        super::sizing::reelected(lease, token.terminal_id, control.sizing.as_ref()).await;
    }
    let result = control_result(&request, control.as_ref());
    if !lease
        .publish_relayed(request.connection.id, result.clone())
        .await
    {
        let _ = request.reply(&result).await;
    }
    Ok(())
}

pub(super) async fn release(request: Request<'_>) -> Result<(), WsHandlerError> {
    let control = match owned(&request) {
        Some((lease, token, requester)) => {
            match lease.registry().release_control(token, requester).await {
                Ok(control) => {
                    super::sizing::reelected(lease, token.terminal_id, control.sizing.as_ref())
                        .await;
                    Some(control)
                }
                Err(Error::StaleAttachment) => None,
                Err(_) => return Err(WsHandlerError),
            }
        }
        None => None,
    };
    let _ = request
        .reply(&control_result(&request, control.as_ref()))
        .await;
    Ok(())
}

/// A focus report has no reply. One for a stale attachment is ignored, because the
/// lease already moved on.
pub(super) async fn focus(request: Request<'_>) -> Result<(), WsHandlerError> {
    if let Some((lease, token, requester)) = owned(&request) {
        let focused = !is_falsy(&request.data["focused"]);
        match lease.registry().set_focus(token, requester, focused).await {
            Ok(()) | Err(Error::StaleAttachment) => {}
            Err(_) => return Err(WsHandlerError),
        }
    }
    Ok(())
}

pub(super) async fn create(request: Request<'_>) -> Result<(), WsHandlerError> {
    let data = request.data;
    let request_id = &data["request_id"];
    let size = data["rows"]
        .as_i64()
        .zip(data["cols"].as_i64())
        .filter(|(rows, cols)| dimensions(*rows, *cols).is_ok());
    let Some((rows, cols)) = size else {
        let refusal = json!({
            "type": "terminal_error",
            "code": "invalid_dimensions",
            "request_id": request_id,
        });
        let _ = request.reply(&refusal).await;
        return Ok(());
    };
    let project = match &data["project_id"] {
        value if is_falsy(value) => Some(GLOBAL_PROJECT),
        value => value.as_str(),
    };
    let (lease, project) = match (request.lease, project) {
        (Some(lease), Some(project)) => (lease, project),
        (lease, _) => {
            let (code, reason) = if lease.is_none() {
                (
                    "terminal_manager_unavailable",
                    "terminal manager unavailable",
                )
            } else {
                ("project_unresolved", "project unresolved")
            };
            let refusal = json!({
                "type": "terminal_create_result",
                "success": false,
                "request_id": request_id,
                "code": code,
                "reason": reason,
            });
            let _ = request.reply(&refusal).await;
            return Ok(());
        }
    };
    let command = match data["command"].as_array() {
        Some(parts) if !parts.is_empty() => parts
            .iter()
            .map(|part| match part {
                Value::String(part) => part.clone(),
                other => other.to_string(),
            })
            .collect(),
        _ => vec!["zsh".to_owned()],
    };
    let outcome = lease
        .effects()
        .create(CreateTerminal {
            project_id: project.to_owned(),
            rows,
            cols,
            cwd: data.get("cwd").filter(|cwd| !cwd.is_null()).cloned(),
            command,
            terminal_theme: data["terminal_theme"].as_object().cloned(),
        })
        .await;
    let mut result = json!({
        "type": "terminal_create_result",
        "request_id": request_id,
        "success": outcome.success,
        "terminal_id": outcome.terminal_id,
        "backend": "native",
        "reason": outcome.error_detail.as_ref().or(outcome.error.as_ref()),
    });
    if !outcome.success {
        let code = outcome
            .error
            .as_deref()
            .filter(|code| !code.is_empty())
            .unwrap_or("spawn_failed");
        result["code"] = json!(code.chars().take(RESULT_CODE_CHARS).collect::<String>());
    }
    let _ = request.reply(&result).await;
    if outcome.success
        && let Some(id) = outcome.terminal_id
        && let Ok(Some(row)) = lease.effects().terminal(id).await
    {
        let item = Value::Object(inventory_item(&row, None));
        let publisher = request.context.publisher();
        lease.publish_event(publisher.as_ref(), "created", id, Some(item));
    }
    Ok(())
}

pub(super) async fn kill(request: Request<'_>) -> Result<(), WsHandlerError> {
    let data = request.data;
    let mut failure = Some(("terminal_not_live", "terminal is not live".to_owned()));
    if let (Some(lease), Some(id)) = (request.lease, data["terminal_id"].as_str()) {
        let id = Uuid::parse_str(id).map_err(|_| WsHandlerError)?;
        let effects = lease.effects();
        let row = effects.terminal(id).await.map_err(|_| WsHandlerError)?;
        if let Some(row) = row.filter(|row| matches!(row.state, State::Live | State::Orphaned)) {
            let caller = &request.connection.caller;
            failure = match require_machine_owned(effects.as_ref(), caller, row.machine_id).await {
                Err(code) => Some((code, OWNERSHIP_REASON.to_owned())),
                Ok(_) => match effects.kill(&row).await {
                    Ok(true) => {
                        lease.finalize_terminal(id, "terminal_killed").await;
                        let publisher = request.context.publisher();
                        lease.publish_event(publisher.as_ref(), "killed", id, None);
                        None
                    }
                    Ok(false) => failure,
                    Err(reason) => Some(("kill_failed", reason)),
                },
            };
        }
    }
    let mut result = json!({
        "type": "terminal_kill_result",
        "success": failure.is_none(),
        "terminal_id": data["terminal_id"],
        "request_id": data["request_id"],
    });
    if let Some((code, reason)) = failure {
        result["code"] = json!(code);
        result["reason"] = json!(reason);
    }
    let _ = request.reply(&result).await;
    Ok(())
}

impl TerminalLease {
    /// Broadcast a terminal event to subscribed clients. A refused broadcast does not
    /// change the answer to the request that caused it.
    pub fn publish_event(
        &self,
        publisher: &dyn FramePublisher,
        event: &str,
        terminal: Uuid,
        item: Option<Value>,
    ) {
        let mut message = json!({
            "type": "terminal_event",
            "event": event,
            "terminal_id": terminal,
            "timestamp": isoformat(&Utc::now()),
        });
        if let Some(item) = item {
            message["terminal"] = item;
        }
        let _ = self.publish(message, |message| {
            let frame = message.to_string();
            publisher.publish_frames(&message, vec![frame])
        });
    }

    /// Tells subscribed clients the state that a settlement gave `terminal`.
    pub fn publish_settled(&self, publisher: &dyn FramePublisher, terminal: &Terminal) {
        self.publish_event(publisher, terminal.state.as_str(), terminal.id, None);
    }
}
