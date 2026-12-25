use std::sync::{Arc, Mutex};

use gobby_core::postgres_pool::Pool;
use tokio::sync::oneshot;
use uuid::Uuid;

use super::{
    BoundSession, BoxFut, EpochScope, HookBroadcast, HookEvent, HookResponse, LaneHandles,
    LaneOverrides, Lanes, SessionRow, WebhookPorts, webhooks,
};

struct ToolStartProbe {
    pool: Arc<Pool>,
    session: Uuid,
    tool: String,
    result: oneshot::Sender<anyhow::Result<i64>>,
}

pub(crate) async fn tool_starts(pool: &Pool, session: Uuid, tool: &str) -> anyhow::Result<i64> {
    let row = pool
        .get()
        .await?
        .query_one(
            "SELECT count(*) FROM loop_progress
             WHERE session_id = $1 AND progress_type = 'tool_started' AND tool_name = $2",
            &[&session, &tool],
        )
        .await?;
    Ok(row.try_get(0)?)
}

#[derive(Clone, Default)]
pub(crate) struct ReplayObservation {
    events: Arc<Mutex<Vec<(HookEvent, HookResponse)>>>,
    tool_start: Arc<Mutex<Option<ToolStartProbe>>>,
}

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
        std::mem::take(&mut *self.events.lock().expect("hook replay observation lock"))
    }

    pub(crate) fn observe_tool_start(
        &self,
        pool: Arc<Pool>,
        session: Uuid,
        tool: String,
    ) -> oneshot::Receiver<anyhow::Result<i64>> {
        let (result, receiver) = oneshot::channel();
        let mut pending = self.tool_start.lock().expect("tool start probe lock");
        assert!(pending.is_none(), "duplicate tool start probe");
        *pending = Some(ToolStartProbe {
            pool,
            session,
            tool,
            result,
        });
        receiver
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
            let probe = self
                .capture
                .tool_start
                .lock()
                .expect("tool start probe lock")
                .take();
            if let Some(probe) = probe {
                let count = tool_starts(&probe.pool, probe.session, &probe.tool).await;
                let _ = probe.result.send(count);
            }
            self.native
                .broadcast(scope, admission, event, exported)
                .await;
            self.capture
                .events
                .lock()
                .expect("hook replay observation lock")
                .push((event.clone(), exported.clone()));
        })
    }
}
