//! A stop that ends the process waits for a session end past its first write, inside the stop's
//! own bound, and refuses a later one before it writes anything.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, ensure};
use gobby_agents::runs::completion::{CompletionDelivery, CompletionHandoff, CompletionRefusal};
use gobby_core::bootstrap::{HubDatabaseBootstrap, RouteBackend, RunMode};
use gobby_core::family::lifecycle::{Activation, HookError, StopFailure, StopMode};
use gobby_core::family::{ConfigEpoch, Extensions};
use gobby_core::postgres_pool::{PoolSettings, TransactionError};
use gobby_core::route_family::RouteFamily;
use gobby_daemon::family_start::{ConfigEpochSource, PrepareInputs, prepare};
use gobby_daemon::front_door::FrontDoorState;
use gobby_daemon::front_door::hook_execution::HookExecution;
use gobby_daemon::front_door::routes::terminal_route_latch;
use gobby_daemon::lease::{ActiveDaemonLease, LeaseMode, NamedLock};
use gobby_daemon::lifecycle::backend::{BackendConfig, BackendSupervisor};
use gobby_daemon::lifecycle::pid_file::{Role, claim_pid_file};
use gobby_daemon::lifecycle::stop::budget::TEARDOWN_END;
use gobby_daemon::lifecycle::stop::control::{StopControl, StopIntent, StopRequest};
use gobby_daemon::lifecycle::worker_handshake::RunnerMode;
use gobby_daemon::state::RuntimeState;
use gobby_daemon::websocket::broker::{BroadcastBroker, BroadcastBrokerPublisher};
use gobby_ingress::adapter_execution::AdapterExecutionError;
use tokio::sync::{Notify, watch};
use tokio::time::{Instant, timeout};

use super::*;

/// A hang guard, far above what any step here takes.
const PROMPT: Duration = Duration::from_secs(10);
/// How long a stop is watched to show that it waits.
const WAITS: Duration = Duration::from_millis(300);

/// What a managed end leaves: session status, run settled, worktrees, dispatch leases.
type Settled = (String, bool, i64, i64);

fn whole() -> Settled {
    ("expired".to_owned(), true, 0, 0)
}

async fn settled(pool: &Pool) -> Result<Settled> {
    let row = pool
        .get()
        .await?
        .query_one(
            "SELECT s.status, r.completed_at IS NOT NULL,
                    (SELECT count(*) FROM worktrees WHERE agent_session_id = s.id),
                    (SELECT count(*) FROM task_dispatch_mutex WHERE run_id = r.id)
             FROM sessions s, agent_runs r WHERE s.id::text = $1 AND r.id::text = $2",
            &[&SESSION, &RUN],
        )
        .await?;
    Ok((row.get(0), row.get(1), row.get(2), row.get(3)))
}

/// A managed seat with a running run, its worktree, dispatch lease, live terminal, step row and
/// planning label.
fn managed_hub() -> Result<Hub> {
    // Each lifetime's own lease arms this pool's fence.
    let hub = summarized(Hub::new(Some(HUB))?)?;
    hub.session(SUCCESSOR, "end-run-parent", HUB, "claude", PROJECT)?;
    connect_readwrite_without_grant(hub.database.url())?.batch_execute(&format!(
        "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id, provider,
                                 prompt, status)
         VALUES ('{RUN}', '{HUB}', '{SUCCESSOR}', '{SESSION}', 'claude', 'Synthetic run', 'running');
         UPDATE sessions SET agent_run_id = '{RUN}' WHERE id = '{SESSION}';
         INSERT INTO worktrees (id, project_id, machine_id, worktree_path, agent_session_id)
         VALUES (gen_random_uuid(), '{PROJECT}', '{HUB}', 'fixture-worktree', '{SESSION}');
         INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id,
                                project_id, session_id, locator, locator_key, host_epoch)
         VALUES ('{TERMINAL}', 'native', 'gobby', 'live', 'session-end-seat', '{HUB}',
                 '{PROJECT}', '{SESSION}', '{{\"host_terminal_id\":\"end-seat\"}}',
                 'end-seat', 'end-epoch');
         INSERT INTO agent_step_instances (id, session_id, agent_name, snapshot_json)
         VALUES (gen_random_uuid(), '{SESSION}', 'end-fixture', '{{}}');
         INSERT INTO tasks (id, project_id, title, seq_num, labels, validation_criteria)
         VALUES ('{TASK}', '{PROJECT}', 'Synthetic planning', 7,
                 '[\"interactive:planning-in-progress:{SESSION}\",\"retained\"]', 'fixture');
         INSERT INTO task_dispatch_mutex (task_id, lease_until, lease_holder, run_id, action_kind)
         VALUES ('{TASK}', now() + interval '1 hour', 'fixture-holder', '{RUN}', 'spawn');"
    ))?;
    Ok(hub)
}

/// Every row an end can write, as stored.
async fn rows(pool: &Pool) -> Result<Vec<String>> {
    let row = pool
        .get()
        .await?
        .query_one(
            "SELECT to_jsonb(s)::text, to_jsonb(r)::text, to_jsonb(t)::text, to_jsonb(i)::text,
                    to_jsonb(a)::text, to_jsonb(w)::text, to_jsonb(m)::text
             FROM sessions s, agent_runs r, terminals t, agent_step_instances i, tasks a,
                  worktrees w, task_dispatch_mutex m
             WHERE s.id::text = $1 AND r.id::text = $2 AND t.id::text = $3
               AND i.session_id = s.id AND a.id::text = $4 AND w.agent_session_id = s.id
               AND m.run_id = r.id",
            &[&SESSION, &RUN, &TERMINAL, &TASK],
        )
        .await?;
    Ok((0..7).map(|index| row.get(index)).collect())
}

#[derive(Default)]
struct Deliveries(Mutex<Vec<uuid::Uuid>>);

impl CompletionDelivery for Deliveries {
    fn deliver_completion(
        &self,
        handoff: CompletionHandoff,
    ) -> BoxFut<'_, Result<(), CompletionRefusal>> {
        let (CompletionHandoff::Existing { run_id, .. }
        | CompletionHandoff::Composed { run_id, .. }) = handoff;
        self.0.lock().unwrap().push(run_id);
        Box::pin(async { Ok(()) })
    }
}

/// The lanes' own end services, whose run decision, the first call after the status write,
/// waits for `resume` when it is `held`.
struct HeldEnd {
    lanes: Lanes,
    held: AtomicBool,
    panics: bool,
    reached: Notify,
    resume: Notify,
    steps: Mutex<Vec<String>>,
}

impl HeldEnd {
    fn new(hub: &Hub, held: bool, panics: bool) -> Result<Arc<Self>> {
        Ok(Arc::new(Self {
            lanes: Lanes::build(super::super::super::seam::handles(hub)?, None),
            held: AtomicBool::new(held),
            panics,
            reached: Notify::new(),
            resume: Notify::new(),
            steps: Mutex::default(),
        }))
    }
}

impl EndServices for HeldEnd {
    fn apply<'a>(
        &'a self,
        owner: WakeBinding<'a>,
        step: SessionEndStep<'a>,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        self.steps.lock().unwrap().push(format!("{step:?}"));
        self.lanes.end_services().apply(owner, step)
    }

    fn attested_turns<'a>(
        &'a self,
        owner: WakeBinding<'a>,
    ) -> BoxFut<'a, Result<u32, HandlerError>> {
        self.lanes.end_services().attested_turns(owner)
    }

    fn workflow_cleanup_available(&self) -> Result<bool, HandlerError> {
        self.lanes.end_services().workflow_cleanup_available()
    }

    fn live_terminal<'a>(
        &'a self,
        owner: WakeBinding<'a>,
    ) -> BoxFut<'a, Result<Option<SessionEndTerminal>, HandlerError>> {
        self.lanes.end_services().live_terminal(owner)
    }

    fn admit_run<'a>(
        &'a self,
        owner: WakeBinding<'a>,
    ) -> BoxFut<'a, Result<Option<EndRun<'a>>, HandlerError>> {
        self.lanes.end_services().admit_run(owner)
    }

    fn decision<'a>(
        &'a self,
        owner: WakeBinding<'a>,
        run_id: uuid::Uuid,
        attested_turns: Option<u32>,
    ) -> BoxFut<'a, Result<EndDecision, HandlerError>> {
        Box::pin(async move {
            if self.held.swap(false, Ordering::SeqCst) {
                self.reached.notify_one();
                self.resume.notified().await;
                assert!(!self.panics, "the fixture end panics");
            }
            self.lanes
                .end_services()
                .decision(owner, run_id, attested_turns)
                .await
        })
    }
}

/// The lifetime's one service. Its stop comes before the fence is revoked, records what the end
/// has settled by then, and waits for `proceed` when `pauses`.
struct Service {
    pool: Arc<Pool>,
    deliveries: Arc<Deliveries>,
    activated: Notify,
    stopping: Notify,
    at_stop: Mutex<Option<(Settled, usize)>>,
    pauses: bool,
    proceed: Notify,
}

impl RouteFamily<FrontDoorState> for Service {
    fn name(&self) -> &'static str {
        "fixture_stop_join"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &[]
    }

    fn router(&self) -> axum::Router<FrontDoorState> {
        axum::Router::new()
    }

    fn activate<'a>(
        &'a self,
        _activation: &'a mut Activation<'_>,
    ) -> BoxFut<'a, Result<(), HookError>> {
        self.activated.notify_one();
        Box::pin(async { Ok(()) })
    }

    fn deactivate<'a>(&'a self, _mode: StopMode) -> BoxFut<'a, Result<(), StopFailure>> {
        Box::pin(async move {
            let settled = settled(&self.pool).await.expect("read the end's rows");
            let delivered = self.deliveries.0.lock().unwrap().len();
            *self.at_stop.lock().unwrap() = Some((settled, delivered));
            self.stopping.notify_one();
            if self.pauses {
                self.proceed.notified().await;
            }
            Ok(())
        })
    }
}

struct NoStoredEpoch;

impl ConfigEpochSource for NoStoredEpoch {
    fn read(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<ConfigEpoch>> + Send + '_>> {
        Box::pin(async { Ok(ConfigEpoch::unpublished()) })
    }
}

/// One daemon lifetime over the hub's pool: the runtime owner with its lease and no worker, and
/// the hook door sharing its stop control.
struct Daemon {
    door: Arc<HookExecution>,
    end: Arc<HeldEnd>,
    summaries: Arc<FailedSummary>,
    service: &'static Service,
    control: StopControl,
    owner: tokio::task::JoinHandle<Result<()>>,
    _stop: watch::Sender<bool>,
    _home: tempfile::TempDir,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        self.owner.abort();
    }
}

impl Daemon {
    async fn start(hub: &Hub, end: Arc<HeldEnd>, pauses: bool) -> Result<Self> {
        let home = tempfile::tempdir()?;
        let lease_pool = Arc::new(Pool::build(
            hub.database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-stop-join-test".to_owned(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?);
        let lease = ActiveDaemonLease::new(
            lease_pool,
            &uuid::Uuid::new_v4().to_string(),
            HUB,
            LeaseMode::Hub,
        )?;
        let observer = lease.subscribe();
        let lease = Arc::new(NamedLock::new(lease));
        let claim = claim_pid_file(&home.path().join("gobby.pid"), Role::Daemon)?
            .context("test PID claim")?;
        let config = BackendConfig::from_command_json(home.path(), None)?;
        let write_token = config.write_token.clone();
        let supervisor = BackendSupervisor::with_runner(
            Some(Arc::clone(&lease)),
            claim,
            config,
            RunnerMode::Rust,
        )
        .without_child();
        let control = supervisor.stop_control();
        let state = RuntimeState {
            mode: RunMode::Hub,
            lease: Some(lease),
            lease_state: Some(observer.clone()),
            backend: supervisor.subscribe(),
            backend_wait: supervisor.subscribe_wait(),
            write_token,
            terminal_route: Default::default(),
        };
        let deliveries = Arc::new(Deliveries::default());
        let service: &'static Service = Box::leak(Box::new(Service {
            pool: Arc::clone(&hub.pool),
            deliveries: Arc::clone(&deliveries),
            activated: Notify::new(),
            stopping: Notify::new(),
            at_stop: Mutex::default(),
            pauses,
            proceed: Notify::new(),
        }));
        let family: &'static dyn RouteFamily<FrontDoorState> = service;
        let families = prepare(PrepareInputs {
            serve_pool: Some(Arc::clone(&hub.pool)),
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
        let owner = tokio::spawn(async move {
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
        });
        timeout(PROMPT, service.activated.notified())
            .await
            .context("the lifetime was never admitted")?;

        let summaries = Arc::new(FailedSummary::default());
        let pass = Recorder::new(allow);
        let mut parts = Parts::with(&pass);
        parts.stop = Some(control.clone());
        parts.completion = Some(deliveries);
        parts.lanes = Some(Arc::new(EndServicesOverride(end.clone())));
        let model = SummaryModelPort(summaries.clone());
        let door = Arc::new(binding_with_summary_model(hub, parts, Some(model)));
        Ok(Self {
            door,
            end,
            summaries,
            service,
            control,
            owner,
            _stop: stop,
            _home: home,
        })
    }

    /// Delivers the managed end and returns once it is held after its status write.
    async fn hold_an_end(&self, hub: &Hub) -> Result<tokio::task::JoinHandle<bool>> {
        let (door, delivery) = (Arc::clone(&self.door), managed_end(hub).admitted());
        let ending = tokio::spawn(async move { door.execute(delivery).await.is_ok() });
        timeout(PROMPT, self.end.reached.notified())
            .await
            .context("the end never reached its run's completion")?;
        let (status, run_settled, ..) = settled(&hub.pool).await?;
        assert_eq!(
            (status.as_str(), run_settled),
            ("expired", false),
            "the end is held between its status write and its run"
        );
        Ok(ending)
    }

    /// Commits a process-ending stop begun at `t0`.
    fn stop(&self, t0: Instant) -> Result<()> {
        let reservation = (self.control.begin(t0)).map_err(|error| anyhow!("begin: {error:?}"))?;
        let handed = reservation.hand_off(StopRequest {
            intent: StopIntent::Stop,
            drain_terminals: false,
            source: "http_shutdown",
            marker: None,
        });
        ensure!(handed.is_ok(), "the running supervisor receives the stop");
        Ok(())
    }

    /// The stop has not reached its services after [`WAITS`].
    async fn assert_waits(&self) {
        let reached = timeout(WAITS, self.service.stopping.notified()).await;
        assert!(reached.is_err(), "the stop went past a held end");
    }

    async fn ended(&mut self, within: Duration) -> Result<()> {
        timeout(within, &mut self.owner)
            .await
            .context("the stop did not end")??
    }

    fn at_stop(&self) -> Option<(Settled, usize)> {
        self.service.at_stop.lock().unwrap().clone()
    }
}

/// Whether the pool still takes a guarded write.
async fn fence_open(pool: &Pool) -> Result<bool> {
    let outcome: Result<u64, TransactionError> = pool
        .transaction(None, async |tx| tx.execute("SELECT 1", &[]).await)
        .await;
    match outcome {
        Ok(_) => Ok(true),
        Err(TransactionError::Stale(_)) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?)
}

/// Row a.
#[test]
fn a_stop_waits_for_a_held_end_before_it_revokes_the_fence() -> Result<()> {
    let hub = managed_hub()?;
    runtime()?.block_on(async {
        let mut daemon = Daemon::start(&hub, HeldEnd::new(&hub, true, false)?, false).await?;
        let ending = daemon.hold_an_end(&hub).await?;
        daemon.stop(Instant::now())?;
        daemon.assert_waits().await;
        daemon.end.resume.notify_one();
        assert!(timeout(PROMPT, ending).await??, "the held end is answered");
        daemon.ended(PROMPT).await?;
        assert_eq!(
            daemon.at_stop(),
            Some((whole(), 1)),
            "the run, its releases and its hand-off precede the services' stop"
        );
        assert!(!fence_open(&hub.pool).await?, "the stop revoked the fence");
        Ok(())
    })
}

/// Row b.
#[test]
fn an_end_after_the_close_writes_nothing_and_replays_whole_in_the_next_lifetime() -> Result<()> {
    let hub = managed_hub()?;
    let mut envelope = queued_end(&hub);
    envelope["input_data"]["terminal_context"] = json!({"gobby_agent_run_id": RUN});
    let inbox = hub.home.join("hook-inbox");
    std::fs::create_dir_all(&inbox)?;
    let ledger = Ledger::new(inbox);
    let ingress = Door::default();
    let (machine, session) = (uuid::Uuid::parse_str(HUB)?, uuid::Uuid::parse_str(SESSION)?);
    runtime()?.block_on(async {
        let replay = async |execution: Arc<HookExecution>| {
            let replay = Replay {
                ledger: &ledger,
                envelope_id: ENVELOPE_ID,
                envelope: &envelope,
                hub: machine,
                session: Some(session),
                timeout: Duration::from_secs(5),
            };
            ingress
                .replay(replay, |delivery| {
                    Box::pin(async move { execution.replay(delivery).await })
                })
                .await
        };
        let before = rows(&hub.pool).await?;
        // The service's stop is held, so the fence stays open and only the close can refuse.
        let mut daemon = Daemon::start(&hub, HeldEnd::new(&hub, false, false)?, true).await?;
        daemon.stop(Instant::now())?;
        timeout(PROMPT, daemon.service.stopping.notified()).await?;
        assert!(fence_open(&hub.pool).await?);

        let late = daemon.door.execute(managed_end(&hub).admitted()).await;
        assert!(
            matches!(
                late,
                Err(AdapterExecutionError::Unavailable { .. }
                    | AdapterExecutionError::DaemonNotReady { .. })
            ),
            "a late end gets the retry answer"
        );
        assert_eq!(
            replay(Arc::clone(&daemon.door)).await,
            ReplayOutcome::Failed,
            "a late replay stays queued"
        );
        assert!(fence_open(&hub.pool).await?);
        assert_eq!(*daemon.end.steps.lock().unwrap(), Vec::<String>::new());
        assert_eq!(rows(&hub.pool).await?, before);
        assert_eq!(daemon.summaries.0.load(Ordering::SeqCst), 0);
        assert_eq!(daemon.service.deliveries.0.lock().unwrap().len(), 0);
        daemon.service.proceed.notify_one();
        daemon.ended(PROMPT).await?;

        let next = Daemon::start(&hub, HeldEnd::new(&hub, false, false)?, false).await?;
        assert_eq!(replay(Arc::clone(&next.door)).await, ReplayOutcome::Settled);
        assert_eq!(settled(&hub.pool).await?, whole());
        assert_eq!(next.service.deliveries.0.lock().unwrap().len(), 1);
        Ok(())
    })
}

/// Row c.
#[test]
fn an_end_that_never_finishes_leaves_the_stop_inside_its_bound() -> Result<()> {
    let hub = managed_hub()?;
    let logs = Logs::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let _logging = tracing::subscriber::set_default(subscriber);
    runtime()?.block_on(async {
        let mut daemon = Daemon::start(&hub, HeldEnd::new(&hub, true, false)?, false).await?;
        let ending = daemon.hold_an_end(&hub).await?;
        // Three seconds of the stop's own bound are left.
        let t0 = Instant::now() - (TEARDOWN_END - Duration::from_secs(3));
        daemon.stop(t0)?;
        daemon.assert_waits().await;
        daemon.ended(PROMPT).await?;
        let late = Instant::now().saturating_duration_since(t0 + TEARDOWN_END);
        assert!(late.is_zero(), "the stop ended {late:?} after its bound");
        assert!(daemon.at_stop().is_some(), "the services still stopped");
        ending.abort();
        let warned = (logs.lines().into_iter())
            .filter(|line| {
                line.contains("session ends outlasted the stop") && line.contains("held=1")
            })
            .count();
        assert_eq!(warned, 1, "one count is logged when the bound runs out");
        Ok(())
    })
}

/// Row d: the stop waits while the end is held, and no longer once it has left. Returns whether
/// the services then stopped.
fn stops_once_the_end_leaves(panics: bool) -> Result<bool> {
    let hub = managed_hub()?;
    runtime()?.block_on(async {
        let mut daemon = Daemon::start(&hub, HeldEnd::new(&hub, true, panics)?, false).await?;
        let ending = daemon.hold_an_end(&hub).await?;
        daemon.stop(Instant::now())?;
        daemon.assert_waits().await;
        if panics {
            daemon.end.resume.notify_one();
        } else {
            ending.abort();
        }
        let left = timeout(PROMPT, ending).await?;
        assert!(left.is_err(), "the end left without an answer");
        // Far inside the bound, which has some thirty seconds left.
        daemon.ended(PROMPT).await?;
        Ok(daemon.at_stop().is_some())
    })
}

#[test]
fn a_panicking_end_releases_the_stop() -> Result<()> {
    assert!(stops_once_the_end_leaves(true)?, "the services stopped");
    Ok(())
}

#[test]
fn a_cancelled_end_releases_the_stop() -> Result<()> {
    assert!(stops_once_the_end_leaves(false)?, "the services stopped");
    Ok(())
}
