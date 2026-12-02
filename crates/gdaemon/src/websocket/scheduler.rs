//! Per-connection work scheduling and daemon-owned durable work.

use std::future::Future;
use std::time::Duration;

use gobby_core::family::websocket::WsSchedule;
use tokio::task::AbortHandle;

pub(super) const DURABLE_STOP_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Default)]
pub(super) struct Scheduler;

impl Scheduler {
    pub(super) async fn dispatch(
        &mut self,
        _schedule: WsSchedule,
        _task: impl Future<Output = ()> + Send + 'static,
    ) -> Option<AbortHandle> {
        None
    }

    pub(super) async fn cancel(&mut self) {}
}
