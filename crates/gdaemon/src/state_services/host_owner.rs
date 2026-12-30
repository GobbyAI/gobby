//! What this daemon does for the native terminal host it owns: it settles terminals from the
//! host's events, parks the runs of a dead host, and reports the host's health.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use chrono::TimeDelta;
use gobby_agents::runs::restart::{park_run_in, revoke_parked_run};
use gobby_agents::spawn_occupancy::{
    ReconciledSpawnClaims, SpawnClaim, SpawnOccupancy, launch_claims,
};
use gobby_core::family::{FamilyContext, FramePublisher};
use gobby_core::postgres_pool::{FenceCapture, Pool, Transaction};
use gobby_core::process_identity::group::{GroupSignal, GroupState, System, recorded_group};
use gobby_core::write_fence::WriteFence;
use gobby_sessions::mutate::StatusSink;
use gobby_terminals::control::Inventory;
use gobby_terminals::host::{EpochSnapshot, HostOptions, HostSupervisor, open_control};
use gobby_terminals::local_spawn::{Launching, LocalSpawner};
use gobby_terminals::reconcile::{Effects, ProcessStatus};
use gobby_terminals::repository::{State, Terminal};
use gobby_terminals::settler::{HostEffects, Ready, Settler, clear_viewer_latches};
use gobby_terminals::workspace_placement::{PlacementAttempt, is_settled};
use gobby_terminals::ws::TerminalHandle;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::task::JoinSet;
use tokio::time::timeout;
use uuid::Uuid;

use super::host_health::{HostHealth, follow_host};
use crate::front_door::health::GtermHealthPort;
use crate::hub_launch::native::NativeLaunches;
use crate::run_terminal::recorded_group_identity;
use crate::startup::workspace_occupancy;
use crate::wake_host::settle::{HostStream, HostView, reap_recorded, settle, signal_recorded};
use crate::wake_host::{NativeAttentionHost, NativeComposerLedger};

const KILL_GRACE_MS: u64 = 1000;
const LIST_DEADLINE: Duration = Duration::from_secs(5);
/// How long to wait before a settled launch's placement is read again.
const CLAIM_RETRY: Duration = Duration::from_secs(1);

/// The settling and reporting tasks. Dropping it ends them.
pub(super) struct HostOwner {
    _tasks: JoinSet<()>,
    health: Option<Arc<GtermHealthPort>>,
    attention: Option<Arc<NativeAttentionHost>>,
    launches: Option<Arc<NativeLaunches>>,
}

impl HostOwner {
    pub fn start(
        ctx: &FamilyContext,
        pool: &Arc<Pool>,
        supervisor: Arc<HostSupervisor>,
        options: &HostOptions,
        settling: Option<(WriteFence, UnboundedReceiver<HostStream>)>,
    ) -> Result<Self> {
        let mut tasks = JoinSet::new();
        let health = ctx.extension::<GtermHealthPort>();
        let attention = ctx.extension::<NativeAttentionHost>();
        let launches = ctx.extension::<NativeLaunches>();
        if let Some(port) = &health {
            let host = Arc::clone(&supervisor);
            let health = Arc::new(HostHealth {
                status: supervisor.subscribe(),
                record: Box::new(move || host.record()),
                pool: Arc::clone(pool),
            });
            port.bind(Arc::new(move || {
                let health = Arc::clone(&health);
                Box::pin(async move { health.snapshot().await })
            }));
        }
        if let Some(startup) = ctx.startup() {
            let (status, ctx) = (supervisor.subscribe(), ctx.clone());
            tasks.spawn(async move { follow_host(status, startup.as_ref(), ctx.degraded()).await });
        }
        if let Some((fence, streams)) = settling {
            let machine = Uuid::parse_str(&options.machine_id)?;
            let effects = OwnerEffects {
                machine,
                pool: Arc::clone(pool),
                supervisor: Arc::clone(&supervisor),
                options: options.clone(),
                sessions: gobby_sessions::status_sink(ctx),
                viewers: ctx.extension::<TerminalHandle>(),
                publisher: ctx.publisher(),
                occupancy: ctx.extension::<SpawnOccupancy>(),
                launching: launches
                    .as_ref()
                    .map(|launches| launches.launching())
                    .unwrap_or_default(),
            };
            let view = OwnerView {
                supervisor: Arc::clone(&supervisor),
                options: options.clone(),
            };
            let settler = Settler::new(Arc::clone(pool), machine, fence, in_doubt(ctx)?, effects);
            let settler = Arc::new(settler);
            if let Some(host) = &attention {
                let settler = Arc::clone(&settler);
                host.bind_orphan_sweep(Some(Arc::new(move || {
                    let (settler, supervisor) = (Arc::clone(&settler), Arc::clone(&supervisor));
                    Box::pin(async move {
                        settler
                            .settle_orphans(&supervisor.epoch_snapshot().await?)
                            .await
                    })
                })));
            }
            if let Some(launches) = &launches {
                let mut spawner =
                    LocalSpawner::new(Arc::clone(pool), Arc::new(options.clone()), settler.ready())
                        .with_launching(launches.launching());
                if let Some(composer) = ctx.extension::<NativeComposerLedger>() {
                    spawner = spawner.with_composer(Arc::clone(&composer.0));
                }
                launches.bind(Some(Arc::new(spawner)));
            }
            tasks.spawn(async move { settle(&settler, &view, streams).await });
        }
        Ok(Self {
            _tasks: tasks,
            health,
            attention,
            launches,
        })
    }
}

impl Drop for HostOwner {
    fn drop(&mut self) {
        if let Some(port) = &self.health {
            port.clear();
        }
        if let Some(host) = &self.attention {
            host.bind_orphan_sweep(None);
        }
        if let Some(launches) = &self.launches {
            launches.bind(None);
        }
    }
}

/// How old a pending launch the host does not list must be before it is settled.
fn in_doubt(ctx: &FamilyContext) -> Result<Duration> {
    let values = ctx.config_epoch().active_values;
    let seconds = match values.get("terminals.spawn_in_doubt_seconds") {
        Some(value) => value.as_f64().context("invalid spawn in-doubt seconds")?,
        None => 150.0,
    };
    ensure!(seconds > 0.0, "spawn in-doubt seconds must be positive");
    let duration = Duration::try_from_secs_f64(seconds)?;
    TimeDelta::from_std(duration).context("spawn in-doubt seconds are out of range")?;
    Ok(duration)
}

pub(super) struct OwnerEffects {
    machine: Uuid,
    pool: Arc<Pool>,
    supervisor: Arc<HostSupervisor>,
    options: HostOptions,
    sessions: StatusSink,
    viewers: Option<Arc<TerminalHandle>>,
    publisher: Arc<dyn FramePublisher>,
    /// The claims of unfinished launches; absent unless native launches are installed.
    occupancy: Option<Arc<SpawnOccupancy>>,
    /// The launches this process is running right now.
    launching: Launching,
}

#[cfg(test)]
impl OwnerEffects {
    /// These effects in a daemon that launches on the native host itself.
    pub(crate) fn with_launches(
        mut self,
        options: HostOptions,
        occupancy: Arc<SpawnOccupancy>,
        launching: Launching,
    ) -> Self {
        self.options = options;
        self.occupancy = Some(occupancy);
        self.launching = launching;
        self
    }

    /// The effects of a daemon without viewers, over a supervisor that starts no host.
    pub(super) fn fixture(
        machine: Uuid,
        pool: Arc<Pool>,
        supervisor: Arc<HostSupervisor>,
        sessions: StatusSink,
        publisher: Arc<dyn FramePublisher>,
    ) -> Self {
        Self {
            machine,
            pool,
            supervisor,
            options: HostOptions::default(),
            sessions,
            viewers: None,
            publisher,
            occupancy: None,
            launching: Launching::default(),
        }
    }
}

impl OwnerEffects {
    /// Installs the claims of unfinished launches before the first launch can read readiness.
    /// They are complete from then on, so a later recovery leaves them alone.
    async fn restore_claims(&self, ready: &Ready) -> Result<()> {
        let Some(occupancy) = &self.occupancy else {
            return Ok(());
        };
        if occupancy.holds_all(&[]).is_ok() {
            return Ok(());
        }
        let host = self
            .supervisor
            .record()
            .last
            .filter(|host| host.epoch == ready.host_epoch)
            .context("the recovered terminal host is not the supervised one")?;
        let recovered =
            ReconciledSpawnClaims::recover(&self.pool, &ready.fence, &self.supervisor, &host).await;
        workspace_occupancy::restore(
            &self.pool,
            self.machine,
            &host,
            &ready.fence,
            occupancy,
            recovered,
        )
        .await
    }

    /// Releases the claims of a launch whose row is no longer pending. A pane's claims go
    /// together, and only once its placement has settled too.
    fn release_claims(&self, row: &Terminal) {
        let Some(occupancy) = self
            .occupancy
            .as_ref()
            .filter(|_| row.state != State::Pending)
        else {
            return;
        };
        let Ok(claims) = launch_claims(row) else {
            return;
        };
        let placement = row
            .spawn_key
            .as_deref()
            .and_then(|key| PlacementAttempt::from_key(row.id, key).ok());
        let Some(placement) = placement else {
            release(occupancy, &claims);
            return;
        };
        let (pool, occupancy) = (Arc::clone(&self.pool), Arc::clone(occupancy));
        let fence = FenceCapture::current_for(&pool).unwrap_or_else(|| pool.capture_fence());
        tokio::spawn(fence.clone().scope(async move {
            let mut warned = false;
            loop {
                let settled = pool
                    .read_snapshot(async |tx| is_settled(tx, placement).await)
                    .await;
                match settled {
                    Ok(true) => return release(&occupancy, &claims),
                    // The pane still waits for its rollback, whose owner releases the claims.
                    Ok(false) => return,
                    Err(error) if !warned => {
                        warned = true;
                        tracing::warn!(
                            target: "gobby.daemon",
                            terminal_id = %placement.terminal_id,
                            "a settled launch keeps its claims for now: {error:#}"
                        );
                    }
                    Err(_) => {}
                }
                // A successor restores the claims for itself.
                if !fence.is_current_for(&pool) {
                    return;
                }
                tokio::time::sleep(CLAIM_RETRY).await;
            }
        }));
    }
}

fn release(occupancy: &SpawnOccupancy, claims: &[SpawnClaim]) {
    for &claim in claims {
        // Claims that were never restored need no release.
        let _ = occupancy.settle(claim);
    }
}

impl Effects for OwnerEffects {
    fn holds(&self, terminal_id: Uuid) -> bool {
        self.launching.holds(terminal_id)
    }

    async fn process_status(&self, terminal: &Terminal) -> Result<ProcessStatus> {
        let Some((pgid, born)) = recorded_group_identity(terminal) else {
            return Ok(ProcessStatus::Unknown);
        };
        let host: Vec<u32> = self
            .supervisor
            .record()
            .last
            .iter()
            .map(|host| host.pid)
            .collect();
        let same = |start| born.matches(&serde_json::json!(start));
        Ok(match recorded_group(pgid, &same, &host) {
            GroupState::Alive => ProcessStatus::Alive,
            GroupState::Dead => ProcessStatus::Dead,
            GroupState::Unprovable => ProcessStatus::Unknown,
        })
    }

    async fn kill(&self, host_epoch: &str, host_terminal_id: &str) -> Result<bool> {
        let (mut control, host) = open_control(&self.options).await?;
        ensure!(
            host.epoch == host_epoch,
            "the terminal host changed before the kill"
        );
        Ok(control
            .kill_reporting(host_terminal_id, KILL_GRACE_MS)
            .await?)
    }

    /// A live terminal that lost its host takes its run with it. The run is parked as after
    /// a daemon stop, so it can resume.
    async fn settle_run(
        &self,
        tx: &Transaction<'_>,
        before: &Terminal,
        after: &Terminal,
    ) -> Result<()> {
        if before.state == State::Live
            && after.state == State::Orphaned
            && let Some(run) = after.agent_run_id
        {
            park_run_in(tx, self.machine, run, after.id, &self.sessions).await?;
        }
        Ok(())
    }

    /// Runs after the commit. A run parked with its lost terminal keeps no database access;
    /// the periodic restart reconciliation retries a revocation that fails here.
    fn settled(&self, row: &Terminal) {
        if let Some(lease) = self.viewers.as_ref().and_then(|handle| handle.current()) {
            lease.publish_settled(self.publisher.as_ref(), row);
        }
        self.release_claims(row);
        if row.state == State::Orphaned
            && let Some(run) = row.agent_run_id
        {
            let (pool, machine) = (Arc::clone(&self.pool), self.machine);
            let fence = FenceCapture::current_for(&pool).unwrap_or_else(|| pool.capture_fence());
            tokio::spawn(async move {
                if let Err(error) = fence.scope(revoke_parked_run(&pool, machine, run)).await {
                    tracing::warn!(target: "gobby.daemon", "a parked run keeps its database access for now: {error:#}");
                }
            });
        }
    }
}

impl HostEffects for OwnerEffects {
    /// Write latches of viewers belong to connections of an earlier daemon, and launches wait
    /// until the claims of its unfinished ones are known.
    async fn reconciled(&self, ready: &Ready) -> Result<()> {
        clear_viewer_latches(&self.pool, ready).await?;
        self.restore_claims(ready).await
    }

    /// Asks the recorded group to end and, after the shutdown grace, kills what is left.
    async fn reap(&self, terminal: &Terminal) {
        if !reap_recorded(&System, terminal) {
            return;
        }
        let (terminal, grace) = (terminal.clone(), self.options.shutdown_grace);
        tokio::spawn(async move {
            tokio::time::sleep(grace).await;
            let left = signal_recorded(&System, &terminal, true);
            if !matches!(left, GroupSignal::Dead | GroupSignal::Sent) {
                tracing::warn!(
                    target: "gobby.daemon",
                    terminal_id = %terminal.id,
                    ?left,
                    "processes of a dead terminal host may remain"
                );
            }
        });
    }
}

struct OwnerView {
    supervisor: Arc<HostSupervisor>,
    options: HostOptions,
}

impl HostView for OwnerView {
    async fn epochs(&self) -> Result<EpochSnapshot> {
        Ok(self.supervisor.epoch_snapshot().await?)
    }

    async fn inventory(&self) -> Result<Inventory> {
        timeout(LIST_DEADLINE, async {
            let (mut control, _) = open_control(&self.options).await?;
            Ok(control.list().await?)
        })
        .await?
    }
}
