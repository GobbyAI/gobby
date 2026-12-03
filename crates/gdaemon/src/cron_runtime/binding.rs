use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::Utc;
use deadpool_postgres::Pool;
use gobby_cron::output_files::OutputFiles;
use gobby_cron::scheduler::{ClaimedRun, RecoveryReport, RunOutcome, SchedulerConfig, StopSignal};
use tokio::sync::{Mutex, watch};
use uuid::Uuid;

use crate::periodic::registry::NativeIterationFuture;
use crate::periodic::{NativeFuture, NativeOutcome, NativeStep, NativeStop, Registry, WorkerPort};

use super::{CLEANUP_GROUP, CronRuntime, TICK_GROUP};

pub struct CronSettings {
    pub scheduler: SchedulerConfig,
    pub check_interval_seconds: u64,
    pub cleanup_after_days: i64,
}

type Work = Pin<Box<dyn Future<Output = Option<RunOutcome>> + Send>>;
type Event = Pin<Box<dyn Future<Output = ()> + Send>>;
type Dispatch = dyn Fn(ClaimedRun, Arc<CronSettings>, watch::Receiver<bool>) -> Work + Send + Sync;

/// Services supplied when the native cron family is activated on a hub.
pub struct CronBinding {
    pool: Pool,
    capture: Box<dyn Fn() -> Result<CronSettings> + Send + Sync>,
    dispatch: Box<Dispatch>,
    emit: Box<dyn Fn(Uuid) -> Event + Send + Sync>,
    output_files: Option<OutputFiles>,
}

impl CronBinding {
    pub fn new<W, E>(
        pool: Pool,
        capture: impl Fn() -> Result<CronSettings> + Send + Sync + 'static,
        dispatch: impl Fn(ClaimedRun, Arc<CronSettings>, watch::Receiver<bool>) -> W
        + Send
        + Sync
        + 'static,
        emit: impl Fn(Uuid) -> E + Send + Sync + 'static,
    ) -> Self
    where
        W: Future<Output = Option<RunOutcome>> + Send + 'static,
        E: Future<Output = ()> + Send + 'static,
    {
        Self {
            pool,
            capture: Box::new(capture),
            dispatch: Box::new(move |claimed, settings, stop| {
                Box::pin(dispatch(claimed, settings, stop))
            }),
            emit: Box::new(move |id| Box::pin(emit(id))),
            output_files: None,
        }
    }

    pub fn with_output_files(mut self, files: OutputFiles) -> Self {
        self.output_files = Some(files);
        self
    }
}

pub(crate) struct CronLease {
    binding: Arc<CronBinding>,
    runtime: Mutex<CronRuntime>,
    stop: StopSignal,
}

impl CronLease {
    pub(crate) fn new(binding: Arc<CronBinding>, mut runtime: CronRuntime) -> Arc<Self> {
        if let Some(files) = &binding.output_files {
            runtime.scheduler.set_output_files(files.clone());
        }
        let stop = runtime.scheduler.stop_signal();
        Arc::new(Self {
            binding,
            runtime: Mutex::new(runtime),
            stop,
        })
    }

    pub(crate) fn successor(&self, owner_id: Uuid) -> Result<CronRuntime> {
        self.stop.request();
        let predecessor = self
            .runtime
            .try_lock()
            .context("the predecessor cron owner is busy")?;
        Ok(CronRuntime {
            scheduler: predecessor.scheduler.successor(owner_id),
        })
    }

    pub(crate) fn bind(self: &Arc<Self>, registry: &Registry) -> Result<()> {
        for group in [CronGroup::Tick, CronGroup::Cleanup] {
            registry
                .bind_native(
                    group.step(),
                    Arc::new(CronStep {
                        lease: Arc::clone(self),
                        group,
                    }),
                )
                .map_err(|error| anyhow::anyhow!("native cron binding refused: {error:?}"))?;
        }
        Ok(())
    }

    pub(crate) async fn recover(&self) -> Result<RecoveryReport> {
        let mut db = self
            .binding
            .pool
            .get()
            .await
            .context("acquire cron recovery connection")?;
        let mut runtime = self.runtime.lock().await;
        Ok(runtime.recover(&mut db, Utc::now()).await?)
    }

    pub(crate) async fn stop(&self, bound: Duration) {
        self.stop.request();
        if tokio::time::timeout(bound, async {
            self.runtime.lock().await.scheduler.stop().await;
        })
        .await
        .is_err()
        {
            tracing::warn!("cron workers outlived the lease stop bound");
        }
    }

    async fn tick(self: &Arc<Self>, settings: Arc<CronSettings>) -> Result<()> {
        let mut db = self
            .binding
            .pool
            .get()
            .await
            .context("acquire cron tick connection")?;
        let mut runtime = self.runtime.lock().await;
        let claimed = runtime
            .tick(&mut db, &settings.scheduler, Utc::now())
            .await?;
        for claim in claimed {
            let run_id = Uuid::parse_str(&claim.run.id).context("read claimed cron run ID")?;
            let lease = Arc::clone(self);
            let settings = Arc::clone(&settings);
            runtime.scheduler.track(run_id, |stop| async move {
                lease.dispatch(run_id, claim, settings, stop).await;
            });
        }
        Ok(())
    }

    async fn dispatch(
        &self,
        run_id: Uuid,
        claim: ClaimedRun,
        settings: Arc<CronSettings>,
        mut stop: watch::Receiver<bool>,
    ) {
        if *stop.borrow() {
            return;
        }
        let Some(outcome) = (self.binding.dispatch)(claim, settings, stop.clone()).await else {
            return;
        };
        let complete = async {
            let mut db = self
                .binding
                .pool
                .get()
                .await
                .context("acquire cron completion connection")?;
            let committed = self
                .runtime
                .lock()
                .await
                .scheduler
                .finish(&mut db, run_id, outcome, Utc::now())
                .await?;
            drop(db);
            if committed {
                (self.binding.emit)(run_id).await;
            }
            anyhow::Ok(())
        };
        tokio::select! {
            biased;
            _ = stop.wait_for(|stopping| *stopping) => {},
            result = complete => if let Err(error) = result {
                tracing::warn!(%run_id, %error, "cron completion failed");
            },
        }
    }

    async fn cleanup(&self, settings: &CronSettings) -> Result<()> {
        let mut db = self
            .binding
            .pool
            .get()
            .await
            .context("acquire cron history connection")?;
        let mut runtime = self.runtime.lock().await;
        runtime
            .scheduler
            .cleanup(
                &mut db,
                &settings.scheduler,
                settings.cleanup_after_days,
                Utc::now(),
            )
            .await?;
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum CronGroup {
    Tick,
    Cleanup,
}

impl CronGroup {
    fn step(self) -> &'static str {
        match self {
            Self::Tick => TICK_GROUP,
            Self::Cleanup => CLEANUP_GROUP,
        }
    }
}

struct CronStep {
    lease: Arc<CronLease>,
    group: CronGroup,
}

impl NativeStep for CronStep {
    fn run(&self, stop: NativeStop) -> NativeFuture {
        let run = self.run_iteration(stop, None);
        Box::pin(async move { run.await.0 })
    }

    fn run_iteration(
        &self,
        mut stop: NativeStop,
        _worker: Option<&dyn WorkerPort>,
    ) -> NativeIterationFuture {
        let lease = Arc::clone(&self.lease);
        let group = self.group;
        Box::pin(async move {
            let mut next_delay = None;
            let action = async {
                let settings = (lease.binding.capture)()?;
                match group {
                    CronGroup::Tick => {
                        next_delay =
                            Some(Duration::from_secs(settings.check_interval_seconds.max(60)));
                        lease.tick(Arc::new(settings)).await
                    }
                    CronGroup::Cleanup => lease.cleanup(&settings).await,
                }
            };
            let result = tokio::select! {
                biased;
                () = stop.stopped() => Ok(()),
                result = action => result,
            };
            (
                NativeOutcome {
                    ok: result.is_ok(),
                    error: result.err().map(|error| error.to_string()),
                },
                next_delay,
            )
        })
    }
}
