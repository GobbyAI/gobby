//! Chat follows serving admission, independently of the worker generation.

use std::{
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use gobby_chat::ws_heartbeat::ChatRuntime;
use gobby_core::postgres_pool::{FenceCapture, Pool};
use tokio::{
    sync::watch,
    task::JoinHandle,
    time::{Instant, MissedTickBehavior, interval_at, timeout_at},
};

use super::BackendSupervisor;
use crate::lease::{LeaseLoss, LeaseState};
use crate::lifecycle::stop::budget::{StopBudget, TEARDOWN};

const IDLE_SWEEP: Duration = Duration::from_secs(300);
const UNCOMMITTED_CHAT_END: Duration = Duration::from_secs(15);

pub(super) struct ServingChat {
    runtime: Arc<ChatRuntime>,
    pool: Option<Arc<Pool>>,
    idle: Option<JoinHandle<()>>,
    admission: Arc<Mutex<Admission>>,
}

#[derive(Default)]
struct Admission {
    serving: bool,
    retired: Option<Retirement>,
}

/// Kept across serving lifetimes when the provider has not confirmed its stop by the deadline.
struct Retirement {
    deadline: Instant,
    done: watch::Receiver<bool>,
    task: JoinHandle<()>,
}

impl Drop for Retirement {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn admission_lock(admission: &Mutex<Admission>) -> MutexGuard<'_, Admission> {
    admission.lock().unwrap_or_else(PoisonError::into_inner)
}

fn admit_chat(admission: &mut Admission, runtime: &ChatRuntime) -> Option<watch::Receiver<bool>> {
    let intake = runtime.admit_serving()?;
    admission.retired = None;
    Some(intake)
}

impl Drop for ServingChat {
    fn drop(&mut self) {
        if let Some(idle) = &self.idle {
            let mut admission = admission_lock(&self.admission);
            admission.serving = false;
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
            admission: Arc::default(),
        });
    }

    pub(super) fn start_serving_chat(&mut self) {
        let Some(chat) = &mut self.chat else {
            return;
        };
        let (intake, retired) = {
            let mut admission = admission_lock(&chat.admission);
            admission.serving = true;
            let retired = admission
                .retired
                .as_ref()
                .map(|retirement| retirement.done.clone());
            if retired.as_ref().is_some_and(|done| !*done.borrow()) {
                (None, retired)
            } else {
                (admit_chat(&mut admission, &chat.runtime), None)
            }
        };
        let runtime = chat.runtime.clone();
        let admission = chat.admission.clone();
        let lease = self.loss.as_ref().map(LeaseLoss::watch);
        let sweep = async move {
            let mut closed = match (intake, retired) {
                (Some(closed), _) => closed,
                (_, Some(mut retired)) => {
                    if retired.wait_for(|done| *done).await.is_err() {
                        return;
                    }
                    let mut admission = admission_lock(&admission);
                    if !admission.serving
                        || lease
                            .as_ref()
                            .is_some_and(|state| *state.borrow() != LeaseState::Active)
                    {
                        return;
                    }
                    let Some(closed) = admit_chat(&mut admission, &runtime) else {
                        return;
                    };
                    closed
                }
                _ => return,
            };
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
    }

    // At observed lease loss, refuse new turns and old writes even while the worker drains.
    pub(super) fn fence_lost_chat(&self) {
        if let Some(chat) = &self.chat
            && chat.idle.is_some()
        {
            admission_lock(&chat.admission).serving = false;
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
        let lease = self.loss.as_ref().map(LeaseLoss::watch);
        let notify = !lease_lost
            && lease
                .as_ref()
                .is_none_or(|state| *state.borrow() == LeaseState::Active);
        if !notify {
            self.fence_lost_chat();
        }
        let (mut done, deadline) = {
            let mut admission = admission_lock(&chat.admission);
            admission.serving = false;
            chat.runtime.close_intake();
            let retirement = admission.retired.get_or_insert_with(|| {
                let deadline = budget.map_or_else(
                    || Instant::now() + UNCOMMITTED_CHAT_END,
                    |budget| budget.teardown - TEARDOWN,
                );
                let runtime = chat.runtime.clone();
                let fence = chat.pool.as_ref().map(|pool| pool.capture_fence());
                let lease = lease.clone();
                let (finished, done) = watch::channel(false);
                let task = tokio::spawn(FenceCapture::carry(async move {
                    let retire = runtime.shutdown_serving(deadline, notify, lease);
                    if let Some(fence) = fence {
                        fence.scope(retire).await;
                    } else {
                        retire.await;
                    }
                    finished.send_replace(true);
                }));
                Retirement {
                    deadline,
                    done,
                    task,
                }
            });
            (retirement.done.clone(), retirement.deadline)
        };
        let mut shutdown = std::pin::pin!(timeout_at(deadline, done.wait_for(|done| *done)));
        if notify && let Some(mut lease) = lease {
            tokio::select! {
                biased;
                _ = lease.wait_for(|state| *state != LeaseState::Active) => self.fence_lost_chat(),
                result = &mut shutdown => {
                    if result.is_err() {
                        tracing::warn!("Chat shutdown reached its serving deadline");
                    }
                    return;
                }
            }
        }
        if shutdown.await.is_err() {
            tracing::warn!("Chat shutdown reached its serving deadline");
        }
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
