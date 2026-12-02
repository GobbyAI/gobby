//! Per-connection work scheduling and daemon-owned durable work.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gobby_core::family::websocket::WsSchedule;
use tokio::sync::watch;
use tokio::task::{AbortHandle, JoinError, JoinSet};
use tokio::time::timeout;

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "drained once NativeWs shutdown runs")
)]
pub(super) const DURABLE_STOP_TIMEOUT: Duration = Duration::from_secs(2);

type Completion = watch::Receiver<()>;

#[derive(Default)]
struct ChainTail {
    previous: Option<Completion>,
    durable: Option<Completion>,
}

impl ChainTail {
    fn pending(&self) -> bool {
        self.previous
            .iter()
            .chain(&self.durable)
            .any(|completion| completion.has_changed().is_ok())
    }
}

pub(super) struct DurableWork(Mutex<Option<JoinSet<()>>>);

impl Default for DurableWork {
    fn default() -> Self {
        Self(Mutex::new(Some(JoinSet::new())))
    }
}

impl DurableWork {
    fn spawn(&self, task: impl Future<Output = ()> + Send + 'static) {
        let mut tasks = self.0.lock().expect("durable work lock poisoned");
        if let Some(tasks) = tasks.as_mut() {
            reap(tasks);
            tasks.spawn(task);
        }
    }

    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "drained once NativeWs shutdown runs")
    )]
    pub(super) async fn drain(&self) {
        let tasks = self.0.lock().expect("durable work lock poisoned").take();
        if let Some(mut tasks) = tasks
            && timeout(DURABLE_STOP_TIMEOUT, join(&mut tasks))
                .await
                .is_err()
        {
            tasks.abort_all();
            join(&mut tasks).await;
        }
    }
}

pub(super) struct Scheduler {
    cancellable: JoinSet<()>,
    durable: Arc<DurableWork>,
    chains: HashMap<String, ChainTail>,
}

impl Scheduler {
    pub(super) fn new(durable: Arc<DurableWork>) -> Self {
        Self {
            cancellable: JoinSet::new(),
            durable,
            chains: HashMap::new(),
        }
    }

    pub(super) async fn dispatch(
        &mut self,
        schedule: WsSchedule,
        task: impl Future<Output = ()> + Send + 'static,
    ) -> Option<AbortHandle> {
        reap(&mut self.cancellable);
        let (key, durable) = match schedule {
            WsSchedule::OnLoop => {
                task.await;
                return None;
            }
            WsSchedule::OffLoop { chain_key } => (chain_key, false),
            WsSchedule::Durable { chain_key } => (chain_key, true),
        };
        self.chains.retain(|_, tail| tail.pending());
        let tail = self.chains.entry(key).or_default();
        let (completed, completion) = watch::channel(());
        let previous = tail.previous.replace(completion.clone());
        // Keep the durable fence even when the immediate predecessor is aborted.
        let durable_predecessor = tail.durable.clone();
        if durable {
            tail.durable = Some(completion);
        }
        let run = async move {
            // Dropping the sender also completes an aborted task's signal.
            let _completed = completed;
            for mut predecessor in previous.into_iter().chain(durable_predecessor) {
                let _ = predecessor.changed().await;
            }
            task.await;
        };
        if durable {
            self.durable.spawn(run);
            None
        } else {
            Some(self.cancellable.spawn(run))
        }
    }

    pub(super) async fn cancel(&mut self) {
        self.cancellable.abort_all();
        join(&mut self.cancellable).await;
    }
}

fn reap(tasks: &mut JoinSet<()>) {
    while let Some(result) = tasks.try_join_next() {
        report_join(result);
    }
}

async fn join(tasks: &mut JoinSet<()>) {
    while let Some(result) = tasks.join_next().await {
        report_join(result);
    }
}

fn report_join(result: Result<(), JoinError>) {
    if let Err(error) = result
        && !error.is_cancelled()
    {
        tracing::warn!(%error, "WebSocket callback task failed");
    }
}
