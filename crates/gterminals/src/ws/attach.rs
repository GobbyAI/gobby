//! `terminal_attach`, `terminal_detach` and the machine-ownership check.

use std::sync::Arc;

use gobby_core::admission::Caller;
use gobby_core::family::websocket::WsHandlerError;
use serde_json::{Value, json};
use uuid::Uuid;

use super::lifecycle::{Held, Request, finalized_event, wire_id};
use super::relay::{AbortOnDrop, Proxied, Relay, pump};
use super::{AttachFailure, FrameStream, Locator, TerminalEffects, TerminalLease, locked};
use crate::frames::RenderEncoding;
use crate::inventory::project_visible;
use crate::leases::{Attachment, Requester, Viewer};
use crate::repository::{Backend, State, Terminal};
use crate::turn_observer::TerminalTurnObserver;
use crate::ws_protocol::is_falsy;

/// The one host capability the daemon relays for a proxied pane.
pub(super) const THEME_CAPABILITY: &str = "terminal_theme";

pub(super) const OWNERSHIP_REASON: &str =
    "terminal machine ownership is not verified for this caller";

const SCOPE_REASON: &str = "terminal belongs to a project this caller is not held to";

/// The user a machine must belong to, or `None` for a caller bound to no user.
async fn bound_user(
    effects: &dyn TerminalEffects,
    caller: &Caller,
) -> Result<Option<Uuid>, &'static str> {
    let user = match caller {
        Caller::BreakGlass => return Ok(None),
        Caller::ApiKey { user_id, .. } | Caller::Browser { user_id } => {
            Uuid::parse_str(user_id).ok()
        }
        Caller::BrowserConfined(confinement) => Uuid::parse_str(&confinement.user_id).ok(),
        Caller::Agent(claims) => match Uuid::parse_str(&claims.machine_id) {
            Ok(machine) => effects
                .machine_owner(machine)
                .await
                .map_err(|_| "machine_ownership_unavailable")?,
            Err(_) => None,
        },
        // None of these comes from a terminal socket: a renewal is produced only on the
        // runtime handshake, and the terminal family binds no runtime grant.
        Caller::Internal { .. }
        | Caller::DaemonOwned { .. }
        | Caller::AgentRenewal(_)
        | Caller::RuntimeGrant(_) => None,
    };
    user.filter(|user| !user.is_nil())
        .map(Some)
        .ok_or("machine_not_owned")
}

/// Check that the caller's user owns `machine`. The answer is the registry identity of
/// the caller, nil for one bound to no user. The error is the refusal code.
pub async fn require_machine_owned(
    effects: &dyn TerminalEffects,
    caller: &Caller,
    machine: Uuid,
) -> Result<Uuid, &'static str> {
    let Some(user) = bound_user(effects, caller).await? else {
        return Ok(Uuid::nil());
    };
    match effects.machine_owner(machine).await {
        Ok(Some(owner)) if owner == user => Ok(user),
        Ok(Some(_)) => Err("machine_not_owned"),
        Ok(None) => Err("machine_not_found"),
        Err(_) => Err("machine_ownership_unavailable"),
    }
}

/// What carries the attachment's frames, ready before the attach result goes out.
enum Transport {
    Direct(Locator),
    Proxy(Locator, Box<dyn FrameStream>),
}

pub(super) async fn attach(request: Request<'_>) -> Result<(), WsHandlerError> {
    let data = request.data;
    let request_id = &data["request_id"];
    let encoding = match data.get("encoding").map(Value::as_str) {
        None | Some(Some("terminal_ansi")) => RenderEncoding::TerminalAnsi,
        Some(Some("semantic_frame")) => RenderEncoding::SemanticFrame,
        Some(_) => {
            let refusal = json!({
                "type": "terminal_error",
                "request_id": request_id,
                "code": "invalid_encoding",
            });
            let _ = request.reply(&refusal).await;
            return Ok(());
        }
    };
    let refuse = async |code: &str, reason: &str| {
        let refusal = json!({
            "type": "terminal_attach_result",
            "request_id": request_id,
            "success": false,
            "code": code,
            "reason": reason,
            "terminal_id": data["terminal_id"],
        });
        let _ = request.reply(&refusal).await;
        Ok(())
    };
    let gone = ("terminal_gone", "terminal row is unavailable");
    let (Some(lease), Some(id)) = (
        request.lease,
        data["terminal_id"].as_str().filter(|id| !id.is_empty()),
    ) else {
        return refuse(gone.0, gone.1).await;
    };
    let id = Uuid::parse_str(id).map_err(|_| WsHandlerError)?;
    let effects = lease.effects();
    let Some(row) = effects.terminal(id).await.map_err(|_| WsHandlerError)? else {
        return refuse(gone.0, gone.1).await;
    };
    let ended = match row.state {
        State::Exited => Some("terminal_exited"),
        State::Orphaned => Some("terminal_orphaned"),
        State::Pending | State::Live => None,
    };
    if let Some(code) = ended {
        return refuse(code, AttachFailure::TerminalExited.reason()).await;
    }
    let caller = &request.connection.caller;
    let caller = match require_machine_owned(effects.as_ref(), caller, row.machine_id).await {
        Ok(caller) => caller,
        Err(code) => return refuse(code, OWNERSHIP_REASON).await,
    };
    // D106: attach reaches only a terminal the caller could list.
    if !project_visible(&request.connection.caller, row.project_id) {
        return refuse("terminal_out_of_scope", SCOPE_REASON).await;
    }

    let delivery = match &data["frame_delivery"] {
        value if is_falsy(value) => "proxy".to_owned(),
        Value::String(delivery) => delivery.clone(),
        other => other.to_string(),
    };
    let direct = delivery == "direct";
    let requester = Requester {
        connection: Uuid::from_u128(u128::from(request.connection.id.get())),
        caller,
    };
    // Every attach over the daemon socket is a web viewer: the socket carries one
    // bearer identity, so a viewer label it sends is never trusted.
    let token = lease
        .registry()
        .attach(id, requester, Viewer::Web, row.backend)
        .await
        .map_err(|_| WsHandlerError)?;
    // No await may come between these two steps. A disconnect cancels this handler,
    // and its cleanup finds only the attachments listed here.
    hold(request, lease, token, requester, &row, !direct);

    let transport = match open(effects.as_ref(), &row, direct, encoding).await {
        Ok(transport) => transport,
        Err(failure) => {
            let _ = lease
                .registry()
                .finalize(token, requester, failure.code())
                .await;
            release(request, lease, token.id);
            let refusal = json!({
                "type": "terminal_attach_result",
                "request_id": request_id,
                "terminal_id": data["terminal_id"],
                "attachment_id": wire_id(token.id),
                "success": false,
                "code": failure.code(),
                "reason": failure.reason(),
            });
            let _ = request.reply(&refusal).await;
            return Ok(());
        }
    };
    let (block, capabilities) = match &transport {
        Transport::Direct(locator) => (
            json!({
                "host_epoch": locator.host_epoch,
                "frame_socket_path": locator.frame_socket,
                "host_terminal_id": locator.host_terminal_id,
                "pane": null,
            }),
            locator.capabilities.clone(),
        ),
        Transport::Proxy(locator, _) => (
            Value::Null,
            locator
                .capabilities
                .iter()
                .filter(|capability| *capability == THEME_CAPABILITY)
                .cloned()
                .collect(),
        ),
    };
    let view = lease.registry().snapshot(id).await;
    let holder = lease.registry().holder_info(&row).await;
    let accepted = json!({
        "type": "terminal_attach_result",
        "request_id": request_id,
        "terminal_id": data["terminal_id"],
        "attachment_id": wire_id(token.id),
        "rows": row.rows.filter(|rows| *rows != 0).unwrap_or(24),
        "cols": row.cols.filter(|cols| *cols != 0).unwrap_or(80),
        "backend": match row.backend {
            Backend::Native => "native",
        },
        "frame_delivery": delivery,
        "direct": block,
        "host_capabilities": capabilities,
        "lease_generation": view.generation,
        "lease_holder": holder,
        "success": true,
    });
    if request.reply(&accepted).await.is_err() {
        let _ = lease
            .registry()
            .finalize(token, requester, "ws_close")
            .await;
        release(request, lease, token.id);
        return Ok(());
    }
    // Frames are keyed by the attachment ID the client learns from the result, so
    // none may reach the socket before it does.
    if let Transport::Proxy(locator, stream) = transport {
        let proxied = Proxied {
            token,
            terminal: row,
            encoding,
            locator,
        };
        start_pump(request, lease, proxied, stream);
    }
    Ok(())
}

async fn open(
    effects: &dyn TerminalEffects,
    row: &Terminal,
    direct: bool,
    encoding: RenderEncoding,
) -> Result<Transport, AttachFailure> {
    let locator = effects.locate(row).await?;
    if direct {
        let complete = !locator.host_epoch.is_empty()
            && !locator.frame_socket.as_os_str().is_empty()
            && locator
                .host_terminal_id
                .as_deref()
                .is_some_and(|id| !id.is_empty());
        return if complete {
            Ok(Transport::Direct(locator))
        } else {
            Err(AttachFailure::LocatorInvalid)
        };
    }
    let stream = effects.open(&locator, encoding).await?;
    Ok(Transport::Proxy(locator, stream))
}

/// List the attachment under its connection, with a relay when it is proxied.
fn hold(
    request: Request<'_>,
    lease: &Arc<TerminalLease>,
    token: Attachment,
    requester: Requester,
    terminal: &Terminal,
    proxied: bool,
) {
    let connection = request.connection;
    let mut connections = locked(&lease.connections);
    let state = connections.entry(connection.id).or_default();
    if proxied && state.relay.is_none() {
        let observer = lease.turn_observer().or_else(|| {
            request
                .context
                .extension::<Arc<dyn TerminalTurnObserver>>()
                .as_deref()
                .cloned()
        });
        state.relay = Some(Relay::start(
            lease,
            connection.id,
            Arc::clone(&connection.sender),
            observer,
        ));
    }
    state.attachments.insert(
        token.id,
        Held {
            token,
            requester,
            terminal: Arc::new(terminal.clone()),
            proxied,
            pump: None,
            frame: None,
            theme_supported: false,
            theme: None,
        },
    );
}

/// The attachment is finalized, so no other path may finalize it again.
fn release(request: Request<'_>, lease: &TerminalLease, id: Uuid) {
    if let Some(held) = locked(&lease.connections)
        .get_mut(&request.connection.id)
        .and_then(|state| state.attachments.get_mut(&id))
    {
        held.proxied = false;
    }
}

/// Start relaying unless the attachment was finalized while its result was sent. The
/// stream is dropped in that case.
fn start_pump(
    request: Request<'_>,
    lease: &Arc<TerminalLease>,
    proxied: Proxied,
    stream: Box<dyn FrameStream>,
) {
    let connection = request.connection.id;
    let mut connections = locked(&lease.connections);
    let Some(state) = connections.get_mut(&connection) else {
        return;
    };
    let (Some(relay), Some(held)) = (
        state.relay.clone(),
        state
            .attachments
            .get_mut(&proxied.token.id)
            .filter(|held| held.proxied),
    ) else {
        return;
    };
    held.frame = stream.control();
    held.theme_supported = proxied
        .locator
        .capabilities
        .iter()
        .any(|cap| cap == THEME_CAPABILITY);
    let task = pump(Arc::downgrade(lease), connection, relay, proxied, stream);
    held.pump = Some(AbortOnDrop::new(tokio::spawn(task)));
}

pub(super) async fn detach(request: Request<'_>) -> Result<(), WsHandlerError> {
    let data = request.data;
    let connection = request.connection;
    let mut result = json!({
        "type": "terminal_detach_result",
        "success": true,
        "terminal_id": data["terminal_id"],
        "attachment_id": data["attachment_id"],
        "request_id": data["request_id"],
    });
    if let Some(id) = data["attachment_id"].as_str() {
        let owned = request
            .lease
            .and_then(|lease| Some((lease, lease.created_by(connection.id, id)?)));
        let Some((lease, (token, requester))) = owned else {
            result["success"] = json!(false);
            result["code"] = json!("stale_attachment");
            let _ = request.reply(&result).await;
            return Ok(());
        };
        let proxied = lease
            .finalize_proxied(connection.id, token.id, "detach", None)
            .await;
        if !proxied {
            let finalized = lease
                .registry()
                .finalize(token, requester, "detach")
                .await
                .map_err(|_| WsHandlerError)?;
            if let Some(finalized) = finalized {
                super::sizing::reelected(lease, token.terminal_id, finalized.sizing.as_ref()).await;
                let event = finalized_event(token, "detach", &finalized);
                lease
                    .publish_to(event, &[Arc::clone(&connection.sender)])
                    .await;
            }
        }
    }
    let _ = request.reply(&result).await;
    Ok(())
}
