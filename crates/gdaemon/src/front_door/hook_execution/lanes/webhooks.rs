//! The webhooks and WebSocket lane: the hook broadcast and the webhook slot.
//!
//! The webhook slot is the hook webhooks over the live configuration epoch: each call reads the
//! endpoints from the epoch then current, so an unpublished epoch, an invalid or disabled
//! enablement, or no endpoints sends nothing. Delivery goes through the shared bounded webhook
//! transport.
//!
//! The broadcast reads its settings from the epoch then current in the same way: an unpublished
//! epoch or an invalid setting sends nothing, and an absent setting takes its default. Frames go
//! to the daemon's broker within the delivery's admission, so a confined observer is sent only
//! the hooks of its own session on this hub.

use std::sync::Arc;

use gobby_core::family::ConfigEpoch;
use gobby_core::hook_ledger::EpochScope;
use gobby_core::route_family::BoxFut;
use gobby_ingress::pipeline::{DispatchError, ordering::ResponseObservers};
use gobby_ingress::sessions::lookup::BoundSession;
use gobby_sessions::model::SessionRow;
use gobby_workflows::event::{ContextPart, HookEvent, HookResponse};
use serde::Deserialize;
use serde_json::{Map, Value};
use tokio::sync::watch;
use uuid::Uuid;

use super::{HookBroadcast, LaneHandles, WebhookPorts};
use crate::hook_response_observers::{HookBroadcastSettings, NativeResponseObservers};
use crate::hook_webhooks::HookWebhooks;
use crate::websocket::broker::BroadcastBroker;

pub(super) fn ports(handles: &LaneHandles) -> WebhookPorts {
    WebhookPorts {
        broadcast: Arc::new(FeedBroadcast {
            broker: handles.broker.clone(),
            hub: handles.hub,
            config: handles.config.clone(),
        }),
        webhooks: Arc::new(HookWebhooks::new(handles.config.clone())),
    }
}

/// The hook feed over the daemon's WebSocket broker.
struct FeedBroadcast {
    broker: BroadcastBroker,
    hub: Uuid,
    config: watch::Receiver<ConfigEpoch>,
}

impl FeedBroadcast {
    /// The current epoch's settings, or `None` when it is unpublished or one of them is invalid.
    fn settings(&self) -> Option<HookBroadcastSettings> {
        let values = {
            let epoch = self.config.borrow();
            if epoch.revision == 0 {
                return None;
            }
            Arc::clone(&epoch.active_values)
        };
        let defaults = HookBroadcastSettings::default();
        Some(HookBroadcastSettings {
            enabled: setting(
                &values,
                "hook_extensions.websocket.enabled",
                defaults.enabled,
            )?,
            broadcast_events: setting(
                &values,
                "hook_extensions.websocket.broadcast_events",
                defaults.broadcast_events,
            )?,
            include_payload: setting(
                &values,
                "hook_extensions.websocket.include_payload",
                defaults.include_payload,
            )?,
        })
    }
}

/// The value stored under `key`, its default when absent, or `None` when it has the wrong type.
fn setting<'v, T: Deserialize<'v>>(
    values: &'v Map<String, Value>,
    key: &str,
    default: T,
) -> Option<T> {
    let Some(value) = values.get(key) else {
        return Some(default);
    };
    let parsed = T::deserialize(value).ok();
    if parsed.is_none() {
        tracing::warn!(target: "gobby.hooks.broadcast", key, "Invalid active hook broadcast setting");
    }
    parsed
}

impl HookBroadcast for FeedBroadcast {
    fn broadcast<'a>(
        &'a self,
        scope: &'a EpochScope,
        admission: Option<(&'a BoundSession, &'a SessionRow)>,
        event: &'a HookEvent,
        exported: &'a HookResponse,
    ) -> BoxFut<'a, ()> {
        Box::pin(async move {
            let settings = self.settings();
            let publisher = self
                .broker
                .hook_event_publisher(*scope, self.hub, admission);
            let observers =
                NativeResponseObservers::new(&BroadcastOnly, &publisher, settings.as_ref());
            if let Err(error) = observers.broadcast(event, exported).await {
                tracing::warn!(target: "gobby.hooks.broadcast", %error, "Hook broadcast failed");
            }
        })
    }
}

/// The enricher of an observer that only broadcasts: the response is already exported.
struct BroadcastOnly;

impl ResponseObservers for BroadcastOnly {
    fn enrich<'a>(
        &'a self,
        _event: &'a HookEvent,
        _response: &'a mut HookResponse,
        _workflow_context: &'a [ContextPart],
    ) -> BoxFut<'a, Result<(), DispatchError>> {
        Box::pin(async { Ok(()) })
    }

    fn broadcast<'a>(
        &'a self,
        _event: &'a HookEvent,
        _response: &'a HookResponse,
    ) -> BoxFut<'a, Result<(), DispatchError>> {
        Box::pin(async { Ok(()) })
    }
}
