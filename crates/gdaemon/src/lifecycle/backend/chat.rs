//! Chat follows serving admission, independently of the worker generation.

use std::{
    sync::{Arc, OnceLock},
    time::Duration,
};

use anyhow::{Context, Result};
use gobby_chat::ws_heartbeat::ChatRuntime;
use gobby_core::postgres_pool::{FenceCapture, Pool};
use tokio::{
    task::JoinHandle,
    time::{Instant, MissedTickBehavior, interval_at},
};

use super::BackendSupervisor;
use crate::lease::{LeaseLoss, LeaseState};
use crate::lifecycle::stop::budget::{StopBudget, TEARDOWN};

const IDLE_SWEEP: Duration = Duration::from_secs(300);
const UNCOMMITTED_CHAT_END: Duration = Duration::from_secs(5);

pub(super) struct ServingChat {
    runtime: Arc<ChatRuntime>,
    pool: Option<Arc<Pool>>,
    idle: Option<JoinHandle<()>>,
    retirement_deadline: OnceLock<Instant>,
}

impl Drop for ServingChat {
    fn drop(&mut self) {
        if let Some(idle) = &self.idle {
            self.runtime.close_intake();
            idle.abort();
        }
    }
}

impl BackendSupervisor {
    pub(crate) fn bind_chat(&mut self, runtime: Arc<ChatRuntime>, pool: Option<Arc<Pool>>) {
        self.chat = Some(ServingChat {
            runtime,
            pool,
            idle: None,
            retirement_deadline: OnceLock::new(),
        });
    }

    pub(super) fn start_serving_chat(&mut self) -> Result<()> {
        let Some(chat) = &mut self.chat else {
            return Ok(());
        };
        let mut closed = chat
            .runtime
            .admit_serving()
            .context("prior serving Chat did not retire")?;
        chat.retirement_deadline = OnceLock::new();
        let runtime = chat.runtime.clone();
        let sweep = async move {
            let mut ticks = interval_at(Instant::now() + IDLE_SWEEP, IDLE_SWEEP);
            ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    biased;
                    _ = closed.wait_for(|closed| *closed) => return,
                    _ = ticks.tick() => runtime.sweep_idle(chrono::Utc::now()).await,
                }
            }
        };
        chat.idle = Some(match &chat.pool {
            Some(pool) => tokio::spawn(pool.capture_fence().scope(sweep)),
            None => tokio::spawn(sweep),
        });
        Ok(())
    }

    // At observed lease loss, refuse new turns and old writes even while the worker drains.
    pub(super) fn fence_lost_chat(&self) {
        if let Some(chat) = &self.chat
            && chat.idle.is_some()
        {
            if let Some(pool) = &chat.pool {
                pool.revoke_fence();
            }
            chat.runtime.close_intake();
        }
    }

    pub(super) async fn retire_serving_chat(&self, budget: Option<StopBudget>, lease_lost: bool) {
        let Some(chat) = &self.chat else {
            return;
        };
        if chat.idle.is_none() {
            return;
        }
        chat.runtime.close_intake();
        let lease = self.loss.as_ref().map(LeaseLoss::watch);
        let notify = !lease_lost
            && lease
                .as_ref()
                .is_none_or(|state| *state.borrow() == LeaseState::Active);
        if !notify {
            self.fence_lost_chat();
        }
        let deadline = *chat.retirement_deadline.get_or_init(|| {
            budget.map_or_else(
                || Instant::now() + UNCOMMITTED_CHAT_END,
                |budget| budget.teardown - TEARDOWN,
            )
        });
        let retire = chat
            .runtime
            .shutdown_serving(deadline, notify, lease.clone());
        let mut shutdown = std::pin::pin!(async {
            if let Some(pool) = &chat.pool {
                pool.capture_fence().scope(retire).await;
            } else {
                FenceCapture::carry(retire).await;
            }
        });
        if notify && let Some(mut lease) = lease {
            tokio::select! {
                biased;
                _ = lease.wait_for(|state| *state != LeaseState::Active) => self.fence_lost_chat(),
                () = &mut shutdown => return,
            }
        }
        shutdown.await;
    }

    pub(super) async fn finish_serving_chat(&mut self) {
        if let Some(chat) = &mut self.chat
            && let Some(mut idle) = chat.idle.take()
        {
            idle.abort();
            if let Err(error) = (&mut idle).await
                && !error.is_cancelled()
            {
                tracing::warn!(%error, "Chat idle sweep failed");
            }
        }
    }
}
