//! The webhooks and WebSocket lane: the hook broadcast and the webhook slot.
//!
//! The webhook slot is the hook webhooks over the live configuration epoch: each call reads the
//! endpoints from the epoch then current, so an unpublished epoch, an invalid or disabled
//! enablement, or no endpoints sends nothing. Delivery goes through the shared bounded webhook
//! transport. Unbound broadcast: nothing is broadcast, as the door does today.

use std::sync::Arc;

use gobby_core::hook_ledger::EpochScope;
use gobby_core::route_family::BoxFut;
use gobby_ingress::sessions::lookup::BoundSession;
use gobby_sessions::model::SessionRow;
use gobby_workflows::event::{HookEvent, HookResponse};

use super::{HookBroadcast, LaneHandles, WebhookPorts};
use crate::hook_webhooks::HookWebhooks;

pub(super) fn ports(handles: &LaneHandles) -> WebhookPorts {
    WebhookPorts {
        broadcast: Arc::new(UnboundBroadcast),
        webhooks: Arc::new(HookWebhooks::new(handles.config.clone())),
    }
}

struct UnboundBroadcast;

impl HookBroadcast for UnboundBroadcast {
    fn broadcast<'a>(
        &'a self,
        _scope: &'a EpochScope,
        _admission: Option<(&'a BoundSession, &'a SessionRow)>,
        _event: &'a HookEvent,
        _exported: &'a HookResponse,
    ) -> BoxFut<'a, ()> {
        Box::pin(async {})
    }
}
