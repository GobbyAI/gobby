//! The family's WebSocket ports, its per-connection state, and the ordered
//! publication of lifecycle messages.

use std::collections::HashMap;
use std::future::poll_fn;
use std::sync::Arc;
use std::task::Poll;

use gobby_core::family::FamilyContext;
use gobby_core::family::websocket::{
    WsClaim, WsClaimPort, WsConnection, WsConnectionId, WsDisconnectPhase, WsDisconnectReason,
    WsFamilyPorts, WsFrame, WsHandlerError, WsLifecyclePort, WsSchedule, WsSendRefused, WsSender,
};
use gobby_core::route_family::BoxFut;
use serde_json::{Value, json};
use uuid::Uuid;

use super::relay::{AbortOnDrop, Relay};
use super::{FrameStream, TerminalHandle, TerminalLease, attach, control, locked};
use crate::leases::{Attachment, Finalized, Requester};
use crate::repository::Terminal;
use crate::workspace::{read_ws, ws as workspace_ws};
use crate::ws_protocol::{TERMINAL_WS_LIFECYCLE_SEND_TIMEOUT, TERMINAL_WS_SAFE_INTEGER_MAX};

fn chain_key(frame: &Value) -> String {
    ["terminal_id", "attachment_id", "type"]
        .iter()
        .find_map(|key| frame[key].as_str().filter(|text| !text.is_empty()))
        .unwrap_or_default()
        .to_owned()
}

fn off_loop(frame: &Value) -> WsSchedule {
    WsSchedule::OffLoop {
        chain_key: chain_key(frame),
    }
}

fn durable(frame: &Value) -> WsSchedule {
    WsSchedule::Durable {
        chain_key: chain_key(frame),
    }
}

const fn claim(message_type: &'static str, schedule: fn(&Value) -> WsSchedule) -> WsClaim {
    WsClaim {
        message_type,
        schedule,
    }
}

const TERMINAL_CLAIM_COUNT: usize = 14;
const WORKSPACE_OP_CLAIM: WsClaim = claim(workspace_ws::MESSAGE, workspace_ws::schedule);
const ALL_CLAIMS: [WsClaim; TERMINAL_CLAIM_COUNT + 3] = [
    claim("terminal_attach", off_loop),
    claim("terminal_input", off_loop),
    claim("terminal_paste", off_loop),
    claim("terminal_detach", off_loop),
    claim("terminal_focus", off_loop),
    claim("terminal_release_control", off_loop),
    claim("terminal_take_control", off_loop),
    claim("terminal_create", durable),
    claim("terminal_kill", durable),
    claim("terminal_list", off_loop),
    claim("terminal_resize", off_loop),
    claim("terminal_set_viewport", |_| WsSchedule::OnLoop),
    claim("terminal_set_scroll_offset", |_| WsSchedule::OnLoop),
    claim("terminal_set_theme", |_| WsSchedule::OnLoop),
    claim(read_ws::ATTACH_MESSAGE, read_ws::schedule),
    claim(read_ws::SNAPSHOT_MESSAGE, read_ws::schedule),
    WORKSPACE_OP_CLAIM,
];

static CLAIMS_WITH_READS: [WsClaim; ALL_CLAIMS.len()] = ALL_CLAIMS;
static CLAIMS_WITH_OP_ONLY: [WsClaim; ALL_CLAIMS.len()] = {
    let mut claims = ALL_CLAIMS;
    claims[TERMINAL_CLAIM_COUNT] = WORKSPACE_OP_CLAIM;
    claims
};

/// The terminal family's claims and attachment cleanup for one listener table.
pub struct TerminalWs {
    context: Arc<FamilyContext>,
}

impl TerminalWs {
    /// The ports of a Native family. Every call resolves the lease bound then.
    pub fn ports(context: Arc<FamilyContext>) -> WsFamilyPorts {
        let ports = Arc::new(Self { context });
        WsFamilyPorts {
            claims: Some(ports.clone()),
            lifecycle: Some(ports),
            conversation_ids: None,
        }
    }
}

impl WsClaimPort for TerminalWs {
    fn claims(&self) -> &'static [WsClaim] {
        let reads = self.context.extension::<read_ws::WorkspaceRead>().is_some();
        let ops = self.context.extension::<crate::WorkspaceOps>().is_some();
        match (reads, ops) {
            (true, true) => &CLAIMS_WITH_READS,
            (true, false) => &CLAIMS_WITH_READS[..TERMINAL_CLAIM_COUNT + 2],
            (false, true) => &CLAIMS_WITH_OP_ONLY[..TERMINAL_CLAIM_COUNT + 1],
            (false, false) => &CLAIMS_WITH_OP_ONLY[..TERMINAL_CLAIM_COUNT],
        }
    }

    fn handle<'a>(
        &'a self,
        connection: &'a WsConnection,
        message_type: &'static str,
        frame: Value,
    ) -> BoxFut<'a, Result<(), WsHandlerError>> {
        Box::pin(async move {
            if message_type == workspace_ws::MESSAGE {
                return workspace_ws::handle(&self.context, connection, &frame).await;
            }
            if matches!(
                message_type,
                read_ws::ATTACH_MESSAGE | read_ws::SNAPSHOT_MESSAGE
            ) {
                let handler = self
                    .context
                    .extension::<read_ws::WorkspaceRead>()
                    .ok_or(WsHandlerError)?;
                return handler
                    .handle(connection, &frame)
                    .await
                    .map_err(|_| WsHandlerError);
            }
            let handle = self.context.extension::<TerminalHandle>();
            let lease = handle.as_ref().and_then(|handle| handle.current());
            let request = Request {
                context: &self.context,
                handle: handle.as_deref(),
                lease: lease.as_ref(),
                connection,
                data: &frame,
            };
            match message_type {
                "terminal_attach" => attach::attach(request).await,
                "terminal_input" => super::input::input(request).await,
                "terminal_paste" => super::input::paste(request).await,
                "terminal_detach" => attach::detach(request).await,
                "terminal_focus" => control::focus(request).await,
                "terminal_release_control" => control::release(request).await,
                "terminal_take_control" => control::take(request).await,
                "terminal_create" => control::create(request).await,
                "terminal_kill" => control::kill(request).await,
                "terminal_list" => super::inventory::list(request).await,
                "terminal_resize" => super::sizing::resize(request).await,
                "terminal_set_viewport" => super::sizing::viewport(request).await,
                "terminal_set_scroll_offset" => super::sizing::scroll(request).await,
                "terminal_set_theme" => super::sizing::theme(request).await,
                _ => Err(WsHandlerError),
            }
        })
    }
}

impl WsLifecyclePort for TerminalWs {
    fn connected<'a>(
        &'a self,
        connection: &'a WsConnection,
    ) -> BoxFut<'a, Result<(), WsHandlerError>> {
        Box::pin(async move {
            if let Some(handle) = self.context.extension::<TerminalHandle>() {
                locked(&handle.clients).insert(connection.id, Arc::clone(&connection.sender));
            }
            Ok(())
        })
    }

    fn disconnect_phase(&self) -> WsDisconnectPhase {
        WsDisconnectPhase::Attachment
    }

    fn disconnected<'a>(
        &'a self,
        connection: &'a WsConnection,
        reason: WsDisconnectReason,
    ) -> BoxFut<'a, Result<(), WsHandlerError>> {
        Box::pin(async move {
            let Some(handle) = self.context.extension::<TerminalHandle>() else {
                return Ok(());
            };
            locked(&handle.clients).remove(&connection.id);
            // A retired lease settled its own attachments.
            if let Some(lease) = handle.current() {
                let reason = match reason {
                    WsDisconnectReason::DaemonShutdown => "daemon_shutdown",
                    WsDisconnectReason::SocketClose => "ws_close",
                };
                lease.drop_connection(connection.id, reason).await;
            }
            Ok(())
        })
    }
}

/// One claimed frame with everything its handler may use.
#[derive(Clone, Copy)]
pub(super) struct Request<'a> {
    pub context: &'a FamilyContext,
    pub handle: Option<&'a TerminalHandle>,
    pub lease: Option<&'a Arc<TerminalLease>>,
    pub connection: &'a WsConnection,
    pub data: &'a Value,
}

impl Request<'_> {
    /// Send one reply and wait for its socket write.
    pub async fn reply(&self, payload: &Value) -> Result<(), WsSendRefused> {
        self.connection.sender.send(text(payload)).await
    }
}

pub(super) fn text(payload: &Value) -> WsFrame {
    WsFrame::Text(payload.to_string())
}

/// What one connection owns. An attachment stays listed after it finalizes, so a
/// repeated detach still succeeds.
#[derive(Default)]
pub(super) struct Connection {
    pub attachments: HashMap<Uuid, Held>,
    pub relay: Option<Arc<Relay>>,
}

pub(super) struct Held {
    pub token: Attachment,
    pub requester: Requester,
    pub terminal: Arc<Terminal>,
    /// Proxied and not yet finalized. Whoever clears it finalizes the attachment.
    pub proxied: bool,
    pub pump: Option<AbortOnDrop>,
    pub frame: Option<Arc<dyn super::FrameControl>>,
    pub theme_supported: bool,
    pub theme: Option<crate::frames::ThemeDeclaration>,
}

/// The epoch and number of the last lifecycle message on the wire.
pub(super) struct Stamp {
    epoch: Uuid,
    seq: u64,
}

impl Stamp {
    pub fn new(epoch: Uuid) -> Self {
        Self { epoch, seq: 0 }
    }
}

impl TerminalLease {
    pub fn inventory_snapshot(&self) -> Value {
        let stamp = locked(&self.wire);
        json!({"daemon_epoch": stamp.epoch, "seq": stamp.seq})
    }
}

impl TerminalLease {
    /// Number `event` and hand it to `enqueue` before any later event is numbered.
    /// `enqueue` must queue the message for every recipient before it returns.
    pub fn publish<R>(&self, mut event: Value, enqueue: impl FnOnce(Value) -> R) -> R {
        let mut stamp = locked(&self.wire);
        if stamp.seq >= TERMINAL_WS_SAFE_INTEGER_MAX {
            *stamp = Stamp::new(Uuid::new_v4());
        }
        stamp.seq += 1;
        event["daemon_epoch"] = json!(stamp.epoch);
        event["seq"] = json!(stamp.seq);
        enqueue(event)
    }

    /// Publish `event` straight to `recipients` and wait for the socket writes, each
    /// within the lifecycle timeout. A failed recipient does not affect the others.
    pub(super) async fn publish_to(&self, event: Value, recipients: &[Arc<dyn WsSender>]) {
        let mut receipts = self.publish(event, |event| {
            recipients
                .iter()
                .map(|recipient| recipient.send(text(&event)))
                .collect::<Vec<_>>()
        });
        let settled = poll_fn(|cx| {
            receipts.retain_mut(|receipt| receipt.as_mut().poll(cx).is_pending());
            if receipts.is_empty() {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        });
        let _ = tokio::time::timeout(TERMINAL_WS_LIFECYCLE_SEND_TIMEOUT, settled).await;
    }

    /// Publish `event` through the connection's relay, after the lifecycle messages
    /// already queued there. False when the connection has no relay.
    pub(super) async fn publish_relayed(&self, connection: WsConnectionId, event: Value) -> bool {
        let Some(relay) = locked(&self.connections)
            .get(&connection)
            .and_then(|state| state.relay.clone())
        else {
            return false;
        };
        match self.publish(event, |event| relay.push_lifecycle(&event)) {
            // A relay that closes first drops the receipt. Its failure path retires
            // the socket, so the lost delivery needs nothing more here.
            Ok(receipt) => drop(receipt.await),
            Err(overflow) => self.fail_relay(connection, overflow.code()).await,
        }
        true
    }

    /// The attachment `id` names when this connection created it, live or finalized.
    pub(super) fn created_by(
        &self,
        connection: WsConnectionId,
        id: &str,
    ) -> Option<(Attachment, Requester)> {
        let uuid = Uuid::parse_str(id)
            .ok()
            .filter(|uuid| wire_id(*uuid) == id)?;
        locked(&self.connections)
            .get(&connection)?
            .attachments
            .get(&uuid)
            .map(|held| (held.token, held.requester))
    }

    /// Finalize a proxied attachment once and publish it. `own` is the host stream
    /// when the attachment's own pump calls this.
    pub(super) async fn finalize_proxied(
        &self,
        connection: WsConnectionId,
        id: Uuid,
        reason: &str,
        own: Option<Box<dyn FrameStream>>,
    ) -> bool {
        let claimed = locked(&self.connections)
            .get_mut(&connection)
            .and_then(|state| state.attachments.get_mut(&id))
            .filter(|held| held.proxied)
            .map(|held| {
                held.proxied = false;
                held.frame = None;
                (held.token, held.requester, held.pump.take())
            });
        let Some((token, requester, pump)) = claimed else {
            return false;
        };
        let pump = match own {
            Some(_) => {
                // Dropping the guard would cancel the pump that is running this.
                if let Some(pump) = pump {
                    pump.release();
                }
                None
            }
            None => pump,
        };
        let finalized = self.registry.finalize(token, requester, reason).await;
        drop(own);
        if let Some(pump) = pump {
            pump.stop().await;
        }
        if let Ok(Some(finalized)) = &finalized {
            super::sizing::reelected(self, token.terminal_id, finalized.sizing.as_ref()).await;
        }
        // A closed socket has nobody left to tell.
        if reason != "ws_close"
            && let Ok(Some(finalized)) = finalized
        {
            self.publish_relayed(connection, finalized_event(token, reason, &finalized))
                .await;
        }
        true
    }

    /// Finalize every proxied attachment of `terminal`, on any connection.
    pub(super) async fn finalize_terminal(&self, terminal: Uuid, reason: &str) {
        let proxied: Vec<_> = locked(&self.connections)
            .iter()
            .flat_map(|(connection, state)| {
                state
                    .attachments
                    .values()
                    .filter(|held| held.proxied && held.token.terminal_id == terminal)
                    .map(|held| (*connection, held.token.id))
            })
            .collect();
        for (connection, id) in proxied {
            self.finalize_proxied(connection, id, reason, None).await;
        }
    }

    /// Close a socket whose relay failed and finalize what it relayed. A pump or the
    /// relay's own sender may be the caller, so their tasks are cancelled last and
    /// never joined.
    pub(super) async fn fail_relay(&self, connection: WsConnectionId, reason: &str) {
        let (relay, claimed) = {
            let mut connections = locked(&self.connections);
            let Some(state) = connections.get_mut(&connection) else {
                return;
            };
            let Some(relay) = state.relay.clone().filter(|relay| relay.close()) else {
                return;
            };
            let claimed: Vec<_> = state
                .attachments
                .values_mut()
                .filter(|held| held.proxied)
                .map(|held| {
                    held.proxied = false;
                    (held.token, held.requester, held.pump.take())
                })
                .collect();
            (relay, claimed)
        };
        // The close is requested by the call itself. Its receipt is not needed.
        drop(relay.sender().close(1000, String::new()));
        for (token, requester, _) in &claimed {
            let _ = self.registry.finalize(*token, *requester, reason).await;
        }
        drop(claimed);
        relay.abort();
    }

    /// Finalize everything a closed connection owned, then stop its tasks.
    async fn drop_connection(&self, connection: WsConnectionId, reason: &str) {
        let Some(state) = locked(&self.connections).remove(&connection) else {
            return;
        };
        for held in state.attachments.values() {
            if let Ok(Some(finalized)) = self
                .registry
                .finalize(held.token, held.requester, reason)
                .await
            {
                super::sizing::reelected(self, held.token.terminal_id, finalized.sizing.as_ref())
                    .await;
            }
        }
        state.stop().await;
    }

    /// Refuse new attachments, finalize the live ones and stop every relay. The
    /// daemon calls this after it retires the lease, because the disconnect hooks
    /// that follow no longer find it.
    pub async fn settle(&self) {
        self.stop_turn_observer();
        for attachment in self.registry.close_admission().await {
            let _ = self.registry.finalize_shutdown(attachment).await;
        }
        let connections = std::mem::take(&mut *locked(&self.connections));
        for state in connections.into_values() {
            state.stop().await;
        }
    }
}

impl Connection {
    async fn stop(self) {
        for held in self.attachments.into_values() {
            if let Some(pump) = held.pump {
                pump.stop().await;
            }
        }
        if let Some(relay) = self.relay {
            relay.close();
            relay.abort();
        }
    }
}

/// Attachment IDs are 32 lowercase hex characters on the wire, as Python mints them.
pub(super) fn wire_id(id: Uuid) -> String {
    id.simple().to_string()
}

pub(super) fn finalized_event(token: Attachment, reason: &str, finalized: &Finalized) -> Value {
    json!({
        "type": "terminal_attachment_finalized",
        "terminal_id": token.terminal_id,
        "attachment_id": wire_id(token.id),
        "reason": reason,
        "lease_generation": finalized.generation,
    })
}
