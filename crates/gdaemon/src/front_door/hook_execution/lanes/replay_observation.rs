use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use gobby_core::postgres_pool::Pool;
use tokio::sync::oneshot;
use uuid::Uuid;

use super::{
    BoundSession, BoxFut, EpochScope, HookBroadcast, HookEvent, HookResponse, LaneHandles,
    LaneOverrides, Lanes, SessionRow, WebhookPorts, webhooks,
};

pub(crate) enum BroadcastProbe {
    ToolProgress {
        session: Uuid,
        tool: String,
        kind: &'static str,
    },
    AwaitingHandoff(Uuid),
    ContextReset {
        session: Uuid,
        previous: Option<DateTime<Utc>>,
    },
    FaultHits,
}

struct PendingProbe {
    pool: Arc<Pool>,
    probe: BroadcastProbe,
    result: oneshot::Sender<anyhow::Result<i64>>,
}

pub(crate) async fn tool_progress(
    pool: &Pool,
    session: Uuid,
    tool: &str,
    kind: &str,
) -> anyhow::Result<i64> {
    let row = pool
        .get()
        .await?
        .query_one(
            "SELECT count(*) FROM loop_progress
             WHERE session_id = $1 AND progress_type = $2 AND tool_name = $3",
            &[&session, &kind, &tool],
        )
        .await?;
    Ok(row.try_get(0)?)
}

async fn awaiting_handoff(pool: &Pool, session: Uuid) -> anyhow::Result<i64> {
    let row = pool
        .get()
        .await?
        .query_one(
            "SELECT count(*) FROM sessions WHERE id = $1 AND status = 'awaiting_handoff'",
            &[&session],
        )
        .await?;
    Ok(row.try_get(0)?)
}

async fn context_resets(
    pool: &Pool,
    session: Uuid,
    previous: Option<DateTime<Utc>>,
) -> anyhow::Result<i64> {
    let row = pool
        .get()
        .await?
        .query_one(
            "SELECT count(*) FROM sessions
             WHERE id = $1 AND context_usage_source = 'grok'
               AND context_usage_confidence = 'unknown'
               AND context_used_tokens IS NULL AND context_usage_ratio IS NULL
               AND context_usage_updated_at IS NOT NULL
               AND ($2::timestamptz IS NULL OR context_usage_updated_at > $2)",
            &[&session, &previous],
        )
        .await?;
    Ok(row.try_get(0)?)
}

pub(crate) async fn fault_hits(pool: &Pool) -> anyhow::Result<i64> {
    let row = pool
        .get()
        .await?
        .query_one(
            "SELECT CASE WHEN is_called THEN last_value ELSE 0 END FROM hook_corpus_hits",
            &[],
        )
        .await?;
    Ok(row.try_get(0)?)
}

#[derive(Clone, Default)]
pub(crate) struct ReplayObservation {
    events: Arc<Mutex<Vec<(HookEvent, HookResponse)>>>,
    pending: Arc<Mutex<Option<PendingProbe>>>,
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

    pub(crate) fn observe_before_broadcast(
        &self,
        pool: Arc<Pool>,
        probe: BroadcastProbe,
    ) -> oneshot::Receiver<anyhow::Result<i64>> {
        let (result, receiver) = oneshot::channel();
        let mut pending = self.pending.lock().expect("broadcast probe lock");
        assert!(pending.is_none(), "duplicate broadcast probe");
        *pending = Some(PendingProbe {
            pool,
            probe,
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
                .pending
                .lock()
                .expect("broadcast probe lock")
                .take();
            if let Some(pending) = probe {
                let count = match pending.probe {
                    BroadcastProbe::ToolProgress {
                        session,
                        tool,
                        kind,
                    } => tool_progress(&pending.pool, session, &tool, kind).await,
                    BroadcastProbe::AwaitingHandoff(session) => {
                        awaiting_handoff(&pending.pool, session).await
                    }
                    BroadcastProbe::ContextReset { session, previous } => {
                        context_resets(&pending.pool, session, previous).await
                    }
                    BroadcastProbe::FaultHits => fault_hits(&pending.pool).await,
                };
                let _ = pending.result.send(count);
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
