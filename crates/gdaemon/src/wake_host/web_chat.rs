//! The default dormant web-chat answer and the fenced adapter for a live chat binding.

use std::sync::{Arc, OnceLock, Weak};

use chrono::Utc;
use gobby_agents::host::WakeEffect;
use gobby_agents::messaging::wake::WebChatWake;
use gobby_chat::ws_heartbeat::ChatRuntime;
use gobby_chat::ws_turn::wake::WebChatWakeAdmission;
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_core::route_family::BoxFut;
use uuid::Uuid;

#[cfg(test)]
mod tests;

/// The daemon's web chat wake seam for `LiveWakeDispatcher`.
pub struct NativeWebChatWake;

impl WebChatWake for NativeWebChatWake {
    fn wake_web_chat(&self, _session: Uuid) -> BoxFut<'_, WakeEffect> {
        Box::pin(async { WakeEffect::Failed("no_live_web_chat_session") })
    }
}

/// The process's web-chat wake. It answers like an absent chat until `bind`, and takes the
/// fence at each wake because one process serves several generations.
pub struct FencedWebChatWake {
    runtime: OnceLock<Weak<ChatRuntime>>,
    pool: Arc<Pool>,
    machine: Uuid,
}

impl FencedWebChatWake {
    pub fn new(pool: Arc<Pool>, machine: Uuid) -> Self {
        Self {
            runtime: OnceLock::new(),
            pool,
            machine,
        }
    }

    /// Attach the published chat runtime. A process publishes one, so the first binding stays.
    pub fn bind(&self, runtime: &Arc<ChatRuntime>) {
        let _ = self.runtime.set(Arc::downgrade(runtime));
    }
}

impl WebChatWake for FencedWebChatWake {
    fn wake_web_chat(&self, session: Uuid) -> BoxFut<'_, WakeEffect> {
        Box::pin(async move {
            let Some(runtime) = self.runtime.get().and_then(Weak::upgrade) else {
                return WakeEffect::Failed("no_live_web_chat_session");
            };
            let fence = self.pool.effective_capture();
            if fence.with_current_binding(&self.pool, || ()).is_err() {
                return WakeEffect::Refused("write_fence_revoked");
            }
            let Some(target) = runtime.wake_target(session) else {
                return WakeEffect::Failed("no_live_web_chat_session");
            };
            let Ok(project) = Uuid::parse_str(&target.project_id) else {
                return WakeEffect::Failed("no_live_web_chat_session");
            };
            let pool = self.pool.clone();
            let machine = self.machine;
            let still_pending = Arc::new(move || -> BoxFut<'static, bool> {
                let pool = pool.clone();
                Box::pin(async move { pending_for_chat(&pool, machine, project, session).await })
            });
            let admission = WebChatWakeAdmission {
                fence: Some(fence),
                still_pending,
            };
            if runtime.queue_web_chat_wake_with_admission(target, admission) {
                WakeEffect::Delivered(Utc::now())
            } else {
                WakeEffect::Failed("no_live_web_chat_session")
            }
        })
    }
}

async fn pending_for_chat(pool: &Pool, machine: Uuid, project: Uuid, session: Uuid) -> bool {
    let pending: Result<bool, TransactionError> = pool
        .fenced_transaction(None, async |tx| {
            let row = tx
                .query_one(
                    "SELECT EXISTS (
                         SELECT 1 FROM sessions s JOIN inter_session_messages m ON m.to_session = s.id
                         WHERE s.id = $1 AND s.machine_id = $2 AND s.project_id = $3
                           AND s.session_type = 'web_chat' AND m.delivered_at IS NULL
                           AND m.metadata_json ->> 'wake_requested' = 'true'
                     )",
                    &[&session, &machine, &project],
                )
                .await?;
            row.try_get(0).map_err(TransactionError::from)
        })
        .await;
    match pending {
        Ok(pending) => pending,
        Err(error) => {
            tracing::warn!(target: super::TARGET, %session, %error, "web-chat wake pending check refused");
            false
        }
    }
}
