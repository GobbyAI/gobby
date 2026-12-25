use std::sync::{Arc, Mutex};

use super::{
    BoundSession, BoxFut, EpochScope, HookBroadcast, HookEvent, HookResponse, LaneHandles,
    LaneOverrides, Lanes, SessionRow, WebhookPorts, webhooks,
};

#[derive(Clone, Default)]
pub(crate) struct ReplayObservation(Arc<Mutex<Vec<(HookEvent, HookResponse)>>>);

impl ReplayObservation {
    pub(crate) fn bind(&self, handles: LaneHandles) -> Lanes {
        let ports = webhooks::ports(&handles);
        let broadcast = Arc::new(RecordingBroadcast {
            native: ports.broadcast,
            capture: self.clone(),
        });
        Lanes::build(
            handles,
            Some(Arc::new(ObserveWebhooks(WebhookPorts {
                broadcast,
                webhooks: ports.webhooks,
            }))),
        )
    }

    pub(crate) fn take(&self) -> Vec<(HookEvent, HookResponse)> {
        std::mem::take(&mut *self.0.lock().expect("hook replay observation lock"))
    }
}

struct ObserveWebhooks(WebhookPorts);

impl LaneOverrides for ObserveWebhooks {
    fn webhooks(&self) -> Option<WebhookPorts> {
        Some(WebhookPorts {
            broadcast: Arc::clone(&self.0.broadcast),
            webhooks: Arc::clone(&self.0.webhooks),
        })
    }
}

struct RecordingBroadcast {
    native: Arc<dyn HookBroadcast>,
    capture: ReplayObservation,
}

impl HookBroadcast for RecordingBroadcast {
    fn broadcast<'a>(
        &'a self,
        scope: &'a EpochScope,
        admission: Option<(&'a BoundSession, &'a SessionRow)>,
        event: &'a HookEvent,
        exported: &'a HookResponse,
    ) -> BoxFut<'a, ()> {
        Box::pin(async move {
            self.native
                .broadcast(scope, admission, event, exported)
                .await;
            self.capture
                .0
                .lock()
                .expect("hook replay observation lock")
                .push((event.clone(), exported.clone()));
        })
    }
}
