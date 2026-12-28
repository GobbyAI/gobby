//! Shared process lifetime for the SessionEnd shutdown fixtures.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, ensure};
use gobby_core::bootstrap::{HubDatabaseBootstrap, RouteBackend, RunMode};
use gobby_core::family::{BackendStatus, ConfigEpoch, Extensions};
use gobby_core::postgres_pool::{Pool, PoolSettings, TransactionError};
use gobby_core::route_family::RouteFamily;
use tokio::sync::{Notify, watch};
use tokio::time::{Instant, timeout};
use tracing::instrument::WithSubscriber;

use super::PROMPT;
use super::daemon::{
    family_start::{ConfigEpochSource, PrepareInputs, prepare},
    front_door::{FrontDoorState, routes::terminal_route_latch},
    lease::{ActiveDaemonLease, LeaseMode, NamedLock},
    lifecycle::{
        backend::{BackendConfig, BackendSupervisor},
        pid_file::{Role, claim_pid_file},
        stop::control::{StopControl, StopIntent, StopRequest},
        worker_handshake::RunnerMode,
    },
    state::RuntimeState,
    websocket::broker::{BroadcastBroker, BroadcastBrokerPublisher},
};

struct NoStoredEpoch;

impl ConfigEpochSource for NoStoredEpoch {
    fn read(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<ConfigEpoch>> + Send + '_>> {
        Box::pin(async { Ok(ConfigEpoch::unpublished()) })
    }
}

pub(super) struct StopRuntime {
    pub(super) control: StopControl,
    owner: tokio::task::JoinHandle<Result<()>>,
    _home: tempfile::TempDir,
}

/// Whether the pool still takes a guarded write.
pub(super) async fn fence_open(pool: &Pool) -> Result<bool> {
    let outcome: Result<u64, TransactionError> = pool
        .transaction(None, async |tx| tx.execute("SELECT 1", &[]).await)
        .await;
    match outcome {
        Ok(_) => Ok(true),
        Err(TransactionError::Stale(_)) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

impl Drop for StopRuntime {
    fn drop(&mut self) {
        self.owner.abort();
    }
}

impl StopRuntime {
    /// A lifetime whose worker, when it has one, runs `worker`, a JSON argv.
    pub(super) async fn start(
        database_url: &str,
        hub: &str,
        pool: &Arc<Pool>,
        family: &'static dyn RouteFamily<FrontDoorState>,
        activated: &Notify,
        worker: Option<&str>,
    ) -> Result<(Self, watch::Receiver<BackendStatus>, watch::Sender<bool>)> {
        let home = tempfile::tempdir()?;
        let lease_pool = Arc::new(Pool::build(
            database_url,
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-stop-join-test".to_owned(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?);
        let lease = ActiveDaemonLease::new(
            lease_pool,
            &uuid::Uuid::new_v4().to_string(),
            hub,
            LeaseMode::Hub,
        )?;
        let observer = lease.subscribe();
        let lease = Arc::new(NamedLock::new(lease));
        let claim = claim_pid_file(&home.path().join("gobby.pid"), Role::Daemon)?
            .context("test PID claim")?;
        let config = BackendConfig::from_command_json(home.path(), worker)?;
        let write_token = config.write_token.clone();
        let mut supervisor = BackendSupervisor::with_runner(
            Some(Arc::clone(&lease)),
            claim,
            config,
            RunnerMode::Rust,
        );
        if worker.is_none() {
            supervisor = supervisor.without_child();
        }
        let control = supervisor.stop_control();
        let worker = supervisor.subscribe();
        let state = RuntimeState {
            mode: RunMode::Hub,
            lease: Some(lease),
            lease_state: Some(observer.clone()),
            backend: supervisor.subscribe(),
            backend_wait: supervisor.subscribe_wait(),
            write_token,
            terminal_route: Default::default(),
        };
        let families = prepare(PrepareInputs {
            serve_pool: Some(Arc::clone(pool)),
            home: home.path().to_owned(),
            routes: BTreeMap::from([(family.name().to_owned(), RouteBackend::Native)]),
            publisher: Arc::new(BroadcastBrokerPublisher::new(BroadcastBroker::default())),
            backend: None,
            lease: Some(observer),
            epoch_source: Arc::new(NoStoredEpoch),
            cpu_count: 8,
            families: vec![family],
            extensions: Extensions::new(),
            startup: None,
        })
        .await
        .map_err(|failure| anyhow!("{}: {}", failure.family, failure.message))?;
        let bootstrap = HubDatabaseBootstrap {
            mode: RunMode::Hub,
            hub_daemon_url: None,
            hub_cert: None,
            database_url: None,
            api_key: None,
            daemon_url: None,
            bind_host: "127.0.0.1".into(),
            daemon_port: 0,
            websocket_port: 0,
            ui_port: 0,
            lease_heartbeat_timeout: gobby_core::bootstrap::DEFAULT_LEASE_HEARTBEAT_TIMEOUT,
            front_door: Default::default(),
        };
        let terminals = terminal_route_latch(&bootstrap.front_door.routes)?;
        let (stop, shutdown) = watch::channel(false);
        let owner_home = home.path().to_owned();
        let owner = tokio::spawn(
            async move {
                state
                    .run(
                        supervisor,
                        shutdown,
                        bootstrap,
                        terminals,
                        owner_home,
                        (families, Default::default()),
                        None,
                    )
                    .await
            }
            .with_current_subscriber(),
        );
        timeout(PROMPT, activated.notified())
            .await
            .context("the lifetime was never admitted")?;
        Ok((
            Self {
                control,
                owner,
                _home: home,
            },
            worker,
            stop,
        ))
    }

    /// Commits a process-ending stop begun at `t0`.
    pub(super) fn stop(&self, t0: Instant) -> Result<()> {
        let request = StopRequest {
            intent: StopIntent::Stop,
            drain_terminals: false,
            source: "http_shutdown",
            marker: None,
        };
        self.commit(t0, request)
    }

    pub(super) fn commit(&self, t0: Instant, request: StopRequest) -> Result<()> {
        let reservation = (self.control.begin(t0)).map_err(|error| anyhow!("begin: {error:?}"))?;
        let handed = reservation.hand_off(request);
        ensure!(handed.is_ok(), "the running supervisor receives the stop");
        Ok(())
    }

    /// The stop has not reached its services after `waits`.
    pub(super) async fn assert_waits(&self, stopping: &Notify, waits: Duration) {
        let reached = timeout(waits, stopping.notified()).await;
        assert!(reached.is_err(), "the stop went past a held end");
    }

    pub(super) async fn ended(&mut self, within: Duration) -> Result<()> {
        timeout(within, &mut self.owner)
            .await
            .context("the stop did not end")??
    }
}
