use std::sync::Arc;

use gobby_core::family::websocket::{WsConnectionId, WsHandlerError};
use serde_json::{Value, json};
use uuid::Uuid;

use super::control::owned;
use super::lifecycle::Request;
use super::{FrameControl, TerminalLease, locked};
use crate::frames::{ClientMessage, ThemeDeclaration};
use crate::leases::{Attachment, Error, Requester, Sizing, Viewer, dimensions};
use crate::repository::State;

fn size(data: &Value) -> (i64, i64) {
    (
        data["rows"].as_i64().unwrap_or_default(),
        data["cols"].as_i64().unwrap_or_default(),
    )
}

fn frame(
    lease: &TerminalLease,
    client: WsConnectionId,
    token: Attachment,
) -> Option<Arc<dyn FrameControl>> {
    locked(&lease.connections)
        .get(&client)?
        .attachments
        .get(&token.id)?
        .frame
        .clone()
}

async fn send(
    lease: &TerminalLease,
    client: WsConnectionId,
    token: Attachment,
    message: ClientMessage,
) {
    if let Some(frame) = frame(lease, client, token) {
        let _ = frame.send(&message).await;
    }
}

async fn set_viewport(
    lease: &TerminalLease,
    client: WsConnectionId,
    token: Attachment,
    requester: Requester,
    rows: i64,
    cols: i64,
) -> Result<(), Error> {
    let (rows, cols) = lease
        .registry()
        .set_viewport(token, requester, rows, cols)
        .await?;
    send(
        lease,
        client,
        token,
        ClientMessage::SetViewport { rows, cols },
    )
    .await;
    Ok(())
}

pub(super) async fn viewport(request: Request<'_>) -> Result<(), WsHandlerError> {
    let Some((lease, token, requester)) = owned(&request) else {
        return stale(&request).await;
    };
    let _terminal = lease.registry().lock(token.terminal_id).await;
    let (rows, cols) = size(request.data);
    match set_viewport(lease, request.connection.id, token, requester, rows, cols).await {
        Ok(()) => Ok(()),
        Err(Error::StaleAttachment) => stale(&request).await,
        Err(Error::InvalidDimensions) => {
            let _ = request
                .reply(&json!({"type": "terminal_error", "code": "invalid_dimensions"}))
                .await;
            Ok(())
        }
        Err(_) => Err(WsHandlerError),
    }
}

pub(super) async fn resize(request: Request<'_>) -> Result<(), WsHandlerError> {
    let Some((lease, token, requester)) = owned(&request) else {
        return stale(&request).await;
    };
    let _terminal = lease.registry().lock(token.terminal_id).await;
    if lease.effects().authority_lost() {
        return attachment_error(&request, "runtime_unavailable").await;
    }
    let (rows, cols) = size(request.data);
    if dimensions(rows, cols).is_err() {
        return attachment_error(&request, "invalid_dimensions").await;
    }
    let sizing = match lease.registry().resize(token, requester, rows, cols).await {
        Ok(sizing) => sizing,
        Err(Error::StaleAttachment) => return stale(&request).await,
        Err(_) => return Err(WsHandlerError),
    };
    // The registry can make this wait, so the loss is checked again before the first frame.
    if lease.effects().authority_lost() {
        return attachment_error(&request, "runtime_unavailable").await;
    }
    set_viewport(lease, request.connection.id, token, requester, rows, cols)
        .await
        .map_err(|_| WsHandlerError)?;
    if sizing.applied {
        if let Err(code) = apply(lease, token.terminal_id, &sizing).await {
            return attachment_error(&request, code).await;
        }
    } else {
        let _ = request
            .reply(&json!({
                "type": "terminal_resize_result", "attachment_id": request.data["attachment_id"],
                "applied": false, "owner_viewer": sizing.owner.map(|viewer| match viewer {
                    Viewer::Web => "web", Viewer::Gclient => "gclient",
                }),
            }))
            .await;
    }
    Ok(())
}

/// Resizes the host and records its size. The error is the reply code of a resize the lost
/// lease refused, or of a resized host whose new size was not recorded.
async fn apply(lease: &TerminalLease, terminal: Uuid, sizing: &Sizing) -> Result<(), &'static str> {
    let (Some(rows), Some(cols)) = (sizing.rows, sizing.cols) else {
        return Ok(());
    };
    let effects = lease.effects();
    let Ok(Some(row)) = effects.terminal(terminal).await else {
        return Ok(());
    };
    if row.state != State::Live
        || (row.rows, row.cols) == (Some(i32::from(rows)), Some(i32::from(cols)))
    {
        return Ok(());
    }
    if effects.resize(&row, rows, cols).await.is_err() {
        return if effects.authority_lost() {
            Err("runtime_unavailable")
        } else {
            Ok(())
        };
    }
    effects
        .record_dimensions_for(&row, rows, cols)
        .await
        .map(|_| ())
        .map_err(|_| "indeterminate_backend")
}

pub(super) async fn reelected(lease: &TerminalLease, terminal: Uuid, decision: Option<&Sizing>) {
    if decision.is_some() {
        let _terminal = lease.registry().lock(terminal).await;
        let sizing = lease.registry().current_sizing(terminal).await;
        if let Some(sizing) = sizing {
            // No viewer asked for this resize, so nobody waits for its answer.
            let _ = apply(lease, terminal, &sizing).await;
        }
    }
}

pub(super) async fn scroll(request: Request<'_>) -> Result<(), WsHandlerError> {
    let Some((lease, token, requester)) = owned(&request) else {
        return stale(&request).await;
    };
    let _terminal = lease.registry().lock(token.terminal_id).await;
    let rows = request.data["rows_from_live_edge"]
        .as_i64()
        .unwrap_or_default();
    let max = request.data["max_rows"]
        .as_i64()
        .filter(|max| *max > 0)
        .unwrap_or(rows);
    let applied = match lease
        .registry()
        .set_scroll(token, requester, rows, max)
        .await
    {
        Ok(applied) => applied,
        Err(Error::StaleAttachment) => return stale(&request).await,
        Err(_) => return Err(WsHandlerError),
    };
    send(
        lease,
        request.connection.id,
        token,
        scroll_message(applied.applied_rows),
    )
    .await;
    let _ = request.reply(&json!({
        "type": "terminal_scroll_offset_applied",
        "terminal_id": request.data["terminal_id"], "attachment_id": request.data["attachment_id"],
        "applied_rows": applied.applied_rows, "max_rows": applied.max_rows,
    })).await;
    Ok(())
}

fn scroll_message(rows: u64) -> ClientMessage {
    ClientMessage::SetScrollOffset {
        rows_from_live_edge: u32::try_from(rows).unwrap_or(u32::MAX),
    }
}

pub(super) async fn theme(request: Request<'_>) -> Result<(), WsHandlerError> {
    let Some((lease, token, _)) = owned(&request) else {
        return theme_error(&request, "stale_attachment").await;
    };
    let _terminal = lease.registry().lock(token.terminal_id).await;
    if lease.registry().attachment(token).await.is_err() {
        return theme_error(&request, "stale_attachment").await;
    }
    let client = request.connection.id;
    let supported = locked(&lease.connections)
        .get(&client)
        .and_then(|conn| conn.attachments.get(&token.id))
        .is_some_and(|held| held.theme_supported && held.frame.is_some());
    if !supported {
        return theme_error(&request, "theme_not_relayed").await;
    }
    let Some(theme) = parse_theme(&request.data["theme"]) else {
        return theme_error(&request, "invalid_terminal_theme").await;
    };
    if let Some(held) = locked(&lease.connections)
        .get_mut(&client)
        .and_then(|conn| conn.attachments.get_mut(&token.id))
    {
        held.theme = Some(theme.clone());
    }
    match lease.registry().snapshot(token.terminal_id).await.holder {
        Some(holder) if holder != token.id => theme_error(&request, "theme_not_relayed").await,
        _ => {
            send(
                lease,
                client,
                token,
                ClientMessage::SetTerminalTheme { theme },
            )
            .await;
            Ok(())
        }
    }
}

fn parse_theme(raw: &Value) -> Option<ThemeDeclaration> {
    let mut theme = raw.as_object()?.clone();
    for field in ["foreground", "background"] {
        if theme
            .get(field)
            .is_some_and(|color| !color.is_null() && !color.is_object())
        {
            return None;
        }
    }
    let palette = theme.entry("palette").or_insert_with(|| json!([]));
    if !palette.as_array()?.iter().all(|entry| entry[1].is_object()) {
        return None;
    }
    serde_json::from_value(Value::Object(theme)).ok()
}

pub(super) async fn declare_holder_theme(
    lease: &TerminalLease,
    client: WsConnectionId,
    token: Attachment,
) {
    let _terminal = lease.registry().lock(token.terminal_id).await;
    if lease.registry().snapshot(token.terminal_id).await.holder == Some(token.id) {
        send_saved_theme(lease, client, token).await;
    }
}

async fn send_saved_theme(lease: &TerminalLease, client: WsConnectionId, token: Attachment) {
    let theme = locked(&lease.connections)
        .get(&client)
        .and_then(|conn| conn.attachments.get(&token.id))
        .filter(|held| held.theme_supported)
        .and_then(|held| held.theme.clone());
    if let Some(theme) = theme {
        send(
            lease,
            client,
            token,
            ClientMessage::SetTerminalTheme { theme },
        )
        .await;
    }
}

pub(super) async fn restore_frame(
    lease: &TerminalLease,
    client: WsConnectionId,
    token: Attachment,
    frame: Option<Arc<dyn FrameControl>>,
    theme_supported: bool,
) {
    let _terminal = lease.registry().lock(token.terminal_id).await;
    if let Some(held) = locked(&lease.connections)
        .get_mut(&client)
        .and_then(|conn| conn.attachments.get_mut(&token.id))
        .filter(|held| held.proxied)
    {
        held.frame = frame;
        held.theme_supported = theme_supported;
    }
    if let Ok(view) = lease.registry().attachment(token).await {
        if let Some((rows, cols)) = view.viewport {
            send(
                lease,
                client,
                token,
                ClientMessage::SetViewport { rows, cols },
            )
            .await;
        }
        if view.scroll_offset != 0 {
            send(lease, client, token, scroll_message(view.scroll_offset)).await;
        }
        let holder = lease.registry().snapshot(token.terminal_id).await.holder;
        if holder.is_none_or(|holder| holder == token.id) {
            send_saved_theme(lease, client, token).await;
        }
    }
}

async fn stale(request: &Request<'_>) -> Result<(), WsHandlerError> {
    if !request.data["attachment_id"].is_string() {
        return Ok(());
    }
    attachment_error(request, "stale_attachment").await
}

async fn attachment_error(request: &Request<'_>, code: &'static str) -> Result<(), WsHandlerError> {
    let _ = request
        .reply(&json!({
            "type": "terminal_error", "code": code, "attachment_id": request.data["attachment_id"],
        }))
        .await;
    Ok(())
}

async fn theme_error(request: &Request<'_>, code: &'static str) -> Result<(), WsHandlerError> {
    let _ = request
        .reply(&json!({
            "type": "terminal_error", "code": code, "terminal_id": request.data["terminal_id"],
        }))
        .await;
    Ok(())
}
