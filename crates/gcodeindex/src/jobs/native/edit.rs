//! Edit batches run independently by root. The driver must keep the run
//! alive to deliver a stop. Revisit this design before setting an iteration
//! timeout on the group. The driver's stop bound is the only join deadline.

use std::sync::Arc;
use std::time::Instant;

use gobby_code::node::hub::job_trigger::index_files_fenced;
use gobby_core::periodic::{NativeFuture, NativeOutcome, NativeStep, NativeStop};

use super::{EditState, EditTick, JobCtx, NO_PASS_TIMEOUT, RETRY_BASE, failed, skipped};

struct CancelOnDrop(JobCtx);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

impl NativeStep for EditTick {
    fn run(&self, stop: NativeStop) -> NativeFuture {
        let state = Arc::clone(&self.0);
        Box::pin(async move {
            let trigger = &state.trigger;
            let Some(_slot) = trigger.slot.try_begin() else {
                return skipped(None);
            };
            if trigger.busy() || *stop.0.borrow() || !trigger.is_ready(Instant::now()) {
                return skipped(None);
            }
            let worker = CancelOnDrop(JobCtx::new(NO_PASS_TIMEOUT));
            let outcome = state.drive(stop, &worker.0).await;
            worker.0.cancel();
            while trigger.busy() {
                state.wait().await;
            }
            outcome
        })
    }
}

impl EditState {
    async fn wait(&self) {
        tokio::select! {
            () = self.trigger.changed.notified() => {}
            () = tokio::time::sleep(RETRY_BASE) => {}
        }
    }

    async fn drive(&self, mut stop: NativeStop, worker: &JobCtx) -> NativeOutcome {
        loop {
            let busy = self.trigger.busy();
            let ready = self.trigger.is_ready(Instant::now());
            if !busy && !ready {
                return if self.hub.admitted().await {
                    skipped(None)
                } else {
                    failed("lost lease".into())
                };
            }
            let settings = if ready {
                tokio::select! {
                    biased;
                    () = stop.stopped() => return skipped(None),
                    settings = self.settings() => match settings {
                        Ok(settings) => Some(settings),
                        Err(unread) if !busy => return failed(unread.text()),
                        Err(_) => None,
                    }
                }
            } else {
                None
            };
            let admitted = tokio::select! {
                biased;
                () = stop.stopped() => return skipped(None),
                admitted = self.hub.admitted() => admitted,
            };
            if !admitted {
                return failed("lost lease".into());
            }
            if let Some(settings) = settings {
                if *stop.0.borrow() || stop.0.has_changed().is_err() {
                    return skipped(None);
                }
                let url = self.hub.database_url.clone();
                let machine = self.hub.machine_id.clone();
                let lease = self.hub.lease.clone();
                let worker = worker.clone();
                if self.trigger.start_one(settings.enabled, move |batch| {
                    worker.bind_worker();
                    index_files_fenced(
                        &url,
                        &machine,
                        &batch.root,
                        &batch.files,
                        &settings.indexing,
                        settings.falkor.as_ref(),
                        &lease,
                    )
                }) {
                    continue;
                }
            }
            if !self.trigger.busy() {
                return skipped(None);
            }
            tokio::select! {
                biased;
                () = stop.stopped() => return skipped(None),
                () = self.wait() => {}
            }
        }
    }
}
