//! The webhooks and WebSocket lane: the hook broadcast and the webhook slot. Unbound: nothing
//! is broadcast, no blocking webhook answers and nothing is dispatched, as the door does today.

use std::sync::Arc;
use std::time::{Duration, Instant};

use gobby_core::hook_ledger::EpochScope;
use gobby_core::route_family::BoxFut;
use gobby_ingress::pipeline::DispatchError;
use gobby_ingress::pipeline::ordering::Webhooks;
use gobby_ingress::sessions::lookup::BoundSession;
use gobby_sessions::model::SessionRow;
use gobby_workflows::event::{HookEvent, HookResponse};

use super::{HookBroadcast, LaneHandles, WebhookPorts};

pub(super) fn ports(_handles: &LaneHandles) -> WebhookPorts {
    WebhookPorts {
        broadcast: Arc::new(UnboundWebhooks),
        webhooks: Arc::new(UnboundWebhooks),
    }
}

struct UnboundWebhooks;

impl HookBroadcast for UnboundWebhooks {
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

impl Webhooks for UnboundWebhooks {
    fn blocking<'a>(
        &'a self,
        _event: &'a HookEvent,
        _deadline: Instant,
    ) -> BoxFut<'a, Result<Option<HookResponse>, DispatchError>> {
        Box::pin(async { Ok(None) })
    }

    fn dispatch<'a>(
        &'a self,
        _event: &'a HookEvent,
        _response: &'a HookResponse,
    ) -> BoxFut<'a, Result<(), DispatchError>> {
        Box::pin(async { Ok(()) })
    }

    fn close(&self, _timeout: Duration) -> BoxFut<'_, Result<(), DispatchError>> {
        Box::pin(async { Ok(()) })
    }
}
