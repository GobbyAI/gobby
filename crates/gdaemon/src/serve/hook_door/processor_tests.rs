use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::DateTime;
use gobby_core::bootstrap::RunMode;
use gobby_core::domain_error::DomainError;
use gobby_core::family::lifecycle::ActivationEntry;
use gobby_core::family::{ConfigEpoch, config_channel};
use gobby_core::mcp::{ToolCaller, ToolContext, ToolRegistry};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::recovery_step::{RecoveryProgress, RecoverySlot};
use gobby_core::route_family::BoxFut;
use gobby_core::write_fence::WriteFence;
use gobby_ingress::family::HooksFamily;
use gobby_sessions::processor::{
    LiveLedger, Processor, ProcessorEvent, ProcessorHost, ProcessorSession, QuotaSignal,
};
use gobby_test_support::database::RunDatabase;
use serde_json::{Value, json};
use tokio::sync::Notify;
use uuid::Uuid;

use super::processor_registration_tests::{DEPLOYMENT, registration_database};
use super::*;
use crate::front_door::FrontDoorState;
use crate::front_door::hook_execution::HookExecution;
use crate::front_door::hook_execution::lanes::{LaneOverrides, Lanes, fixture_handles};
use crate::lifecycle::backend::{BackendConfig, BackendSupervisor};
use crate::lifecycle::ownership::{OWNER_TABLE, OwnerKey};
use crate::lifecycle::pid_file::{Role, claim_pid_file};
use crate::lifecycle::recovery::driver::RecoveryDriver;
use crate::lifecycle::recovery::{RECOVERY_ORDER, SlotSpec};
use crate::lifecycle::services::StartEntry;
use crate::lifecycle::test_channel::ScriptedChannel;
use crate::lifecycle::worker_handshake::{RunnerMode, WorkerSession};
use crate::mcp::registry_hook::{ServeDeps, production_registry};
use crate::periodic::Registry;
use crate::startup::progress::StartupProgress;
use crate::terminal_tools::tests::{CALLER, with_bound_terminal};

mod handoff_slot_tests;

static HOOKS: HooksFamily<FrontDoorState> = HooksFamily::new(|state| state.context.as_ref());
const SESSION: Uuid = Uuid::from_u128(1);
const MACHINE: Uuid = Uuid::from_u128(2);
const MISSING: Uuid = Uuid::from_u128(3);
const START: &[StartEntry] = &[
    StartEntry::MessageProcessor,
    StartEntry::HttpServe,
    StartEntry::StartupReady,
];

// Hold a real pass at its first effect. The pool is lazy so no external server is needed.
struct Host {
    root: PathBuf,
    entered: Notify,
    release: Notify,
    completed: AtomicUsize,
    idle: Notify,
}

impl ProcessorHost for Host {
    fn ledger(&self) -> Option<LiveLedger<'_>> {
        None
    }

    fn wall_clock(&self) -> DateTime<Utc> {
        Utc::now()
    }

    fn reads_quota(&self, _: &str, _: &QuotaSignal) -> bool {
        false
    }

    fn turn_generation(&self, _: Uuid) -> BoxFut<'_, Result<i64, DomainError>> {
        Box::pin(async { Ok(1) })
    }

    fn observe_quota<'a>(
        &'a self,
        _: &'a str,
        _: String,
        _: Vec<QuotaSignal>,
    ) -> BoxFut<'a, Result<(), DomainError>> {
        Box::pin(async { Ok(()) })
    }

    fn local_machine(&self) -> Uuid {
        MACHINE
    }

    fn transcript_roots(&self) -> Vec<PathBuf> {
        vec![self.root.clone()]
    }

    fn session(&self, id: Uuid) -> BoxFut<'_, Result<Option<ProcessorSession>, DomainError>> {
        Box::pin(async move {
            let name = match id {
                SESSION => "session.jsonl",
                MISSING => "missing.jsonl",
                _ => return Ok(None),
            };
            Ok(Some(ProcessorSession {
                machine_id: MACHINE,
                source: "claude".into(),
                transcript_path: Some(self.root.join(name)),
            }))
        })
    }

    fn observe(&self, event: ProcessorEvent) -> BoxFut<'_, Result<(), DomainError>> {
        Box::pin(async move {
            if matches!(event, ProcessorEvent::Touch(SESSION)) {
                self.entered.notify_one();
                self.release.notified().await;
                self.completed.fetch_add(1, Ordering::SeqCst);
            }
            Ok(())
        })
    }

    fn now(&self) -> Duration {
        Duration::ZERO
    }

    fn sleep(&self, _: Duration) -> BoxFut<'_, ()> {
        self.idle.notify_one();
        Box::pin(std::future::pending())
    }
}

struct TestProcessor(Arc<Processor>);

impl LaneOverrides for TestProcessor {
    fn processor(&self) -> Option<Arc<Processor>> {
        Some(Arc::clone(&self.0))
    }
}

struct Fixture {
    home: tempfile::TempDir,
    host: Arc<Host>,
    processor: Arc<Processor>,
    parts: ContextParts,
    served: ServedDoor,
}

impl Fixture {
    async fn new(backend: RouteBackend) -> Result<Self> {
        Self::with_processor_override(backend, true, None).await
    }

    async fn with_processor_override(
        backend: RouteBackend,
        override_processor: bool,
        database: Option<&RunDatabase>,
    ) -> Result<Self> {
        let pool = Arc::new(
            Pool::build(
                database.map_or("postgresql://test@127.0.0.1:1/test", RunDatabase::url),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-processor-fixture".into(),
                    acquire_timeout: Duration::from_secs(1),
                },
            )?
            .with_fence(WriteFence::new(
                database.map_or("processor-test", |_| DEPLOYMENT),
                1,
            )),
        );
        Self::with_pool(pool, backend, override_processor).await
    }

    async fn with_pool(
        pool: Arc<Pool>,
        backend: RouteBackend,
        override_processor: bool,
    ) -> Result<Self> {
        let home = tempfile::tempdir()?;
        let root = home.path().to_path_buf();
        let ctx = FamilyContext::unconfigured();
        let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
        let mut parts = ContextParts {
            publisher: ctx.publisher(),
            backend: None,
            lease: None,
            budget: None,
            serve_pool: Some(Arc::clone(&pool)),
            config,
            home: root.clone(),
            degraded: Default::default(),
            config_publisher,
            startup: None,
            extensions: Extensions::default(),
        };
        let inputs = HookExtensionInputs {
            pool: Arc::clone(&pool),
            hub: MACHINE,
            home: root.clone(),
            user_home: Some(root.clone()),
            environment: Vec::new(),
            observer: ObserverHost {
                user_home: root.clone(),
                archive_dir: root.join("archive"),
                transcript_permits: Arc::clone(
                    TranscriptHost::new(Arc::clone(&pool), root.clone()).permits(),
                ),
                config: parts.config.clone(),
                native_failures: Default::default(),
            },
            tools: NativeToolsSlot::default(),
            coordinator: Arc::new(SessionCoordinator::default()),
        };
        let door = hook_extensions_with_backend(inputs, &mut parts.extensions, backend).await;
        let served = bind_drain_consumers(&ctx, &mut parts, door, |_, _, _| {});
        let host = Arc::new(Host {
            root: root.clone(),
            entered: Notify::new(),
            release: Notify::new(),
            completed: AtomicUsize::new(0),
            idle: Notify::new(),
        });
        let processor = Arc::new(Processor::new(host.clone(), root.join("cache")));
        let handles = LaneHandles {
            home: root.clone(),
            user_home: root,
            hub: MACHINE,
            ..fixture_handles(pool, Arc::clone(&parts.publisher))
        };
        if override_processor {
            let lanes = Lanes::build(handles, Some(Arc::new(TestProcessor(processor.clone()))));
            parts.extensions.insert(lanes);
        } else {
            parts.extensions.insert(handles);
        }
        Ok(Self {
            home,
            host,
            processor,
            parts,
            served,
        })
    }

    async fn register(&self) -> Result<()> {
        register_fixture_transcript(&self.processor, self.home.path()).await
    }
}

async fn register_fixture_transcript(processor: &Processor, root: &Path) -> Result<()> {
    let path = root.join("session.jsonl");
    std::fs::write(&path, b"")?;
    processor
        .register(SESSION, &path, "claude")
        .await
        .map_err(|error| anyhow::anyhow!("fixture registration: {error:?}"))?;
    std::fs::write(path, transcript_record("message"))?;
    Ok(())
}

async fn seed_processor_rows(pool: &Pool, root: &Path, caller: &ToolContext) -> Result<()> {
    let project: Uuid = caller
        .project_id
        .as_deref()
        .context("fixture project")?
        .parse()?;
    let caller: Uuid = CALLER.parse()?;
    let client = pool.get().await?;
    client
        .execute(
            "INSERT INTO machines (id, owner_user_id)
             SELECT $1, m.owner_user_id FROM sessions s JOIN machines m ON m.id = s.machine_id
             WHERE s.id = $2",
            &[&MACHINE, &caller],
        )
        .await?;
    for (session, name) in [(SESSION, "session.jsonl"), (MISSING, "missing.jsonl")] {
        let path = root.join(name);
        let path = path.to_str().context("fixture transcript path")?;
        client
            .execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, transcript_path)
                 VALUES ($1, $2, $3, 'claude', $4, 'paused', $5)",
                &[&session, &session.to_string(), &MACHINE, &project, &path],
            )
            .await?;
    }
    client
        .execute(
            "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
             VALUES ('processor-test', 1, 'fixture')",
            &[],
        )
        .await?;
    pool.rebind_fence(WriteFence::new("processor-test", 1));
    Ok(())
}

fn transcript_record(id: &str) -> String {
    format!(
        "{}\n",
        json!({
            "type": "user",
            "timestamp": "2026-01-02T03:04:05Z",
            "message": {"id": id, "role": "user",
                "content": [{"type": "text", "text": "fixture"}]}
        })
    )
}

#[test]
fn native_pump_registers_existing_sessions_before_its_first_pass() -> Result<()> {
    with_bound_terminal(|pool, caller| async move {
        let mut fixture = Fixture::with_pool(Arc::clone(&pool), RouteBackend::Native, true).await?;
        seed_processor_rows(&pool, fixture.home.path(), &caller).await?;
        let text = transcript_record("preexisting");
        std::fs::write(fixture.home.path().join("session.jsonl"), &text)?;

        fixture.host.release.notify_one();
        publish_door(fixture.served, &mut fixture.parts, true).await;
        let ctx = FamilyContext::new(fixture.parts);
        tokio::time::timeout(Duration::from_secs(2), fixture.host.idle.notified()).await?;
        let observed = fixture.processor.state(SESSION);
        let missing = fixture.processor.state(MISSING);
        shutdown(bind(&ctx)).await;

        let observed =
            observed.context("the first pass must have an existing local registration")?;
        assert_eq!(observed.mirror_start_offset, text.len() as u64);
        assert!(observed.caught_up);
        assert!(
            missing.is_none(),
            "a missing transcript cannot prevent a usable row from starting"
        );
        Ok(())
    })
}

async fn write_status_line(
    registry: &ToolRegistry,
    caller: &ToolContext,
    text: &str,
) -> Result<Value> {
    Ok(registry
        .call(
            "gobby-sessions",
            "set_status_line",
            caller.clone(),
            json!({"status_line": text}),
        )
        .await?)
}

#[test]
fn served_status_line_flushes_the_generation_processor() -> Result<()> {
    with_bound_terminal(|pool, mut caller| async move {
        let mut fixture = Fixture::with_pool(Arc::clone(&pool), RouteBackend::Native, true).await?;
        seed_processor_rows(&pool, fixture.home.path(), &caller).await?;
        caller.session_id = Some(SESSION.to_string());
        caller.caller = Some(ToolCaller::Session {
            session_id: SESSION.to_string(),
            project_id: caller.project_id.clone().context("fixture project")?,
            user_id: None,
        });
        let registry = production_registry(&mut ServeDeps {
            pool: Arc::clone(&pool),
            services: &mut fixture.parts.extensions,
            composer_release: None,
            #[cfg(unix)]
            worker_ops: WorkerOps::new(tokio::sync::watch::channel(None).1),
        })?;
        publish_door(fixture.served, &mut fixture.parts, true).await;
        let ctx = FamilyContext::new(fixture.parts);
        tokio::time::timeout(Duration::from_secs(2), fixture.host.idle.notified()).await?;
        assert!(
            fixture.processor.state(SESSION).is_none(),
            "no transcript at startup"
        );
        let unregistered = write_status_line(&registry, &caller, "unregistered").await?;
        assert_eq!(
            unregistered["success"], true,
            "unregistered is a benign flush result"
        );

        register_fixture_transcript(&fixture.processor, fixture.home.path()).await?;
        fixture.host.release.notify_one();
        let registered = write_status_line(&registry, &caller, "registered").await?;
        assert_eq!(registered["success"], true);
        assert_eq!(fixture.host.completed.load(Ordering::SeqCst), 1);
        assert!(
            fixture
                .processor
                .state(SESSION)
                .context("registered session")?
                .caught_up
        );

        fixture.processor.stop().await;
        let refused = write_status_line(&registry, &caller, "must not persist").await?;
        assert_eq!(refused["error_code"], "status_line_transcript_unavailable");
        let stored: Option<String> = pool
            .get()
            .await?
            .query_one(
                "SELECT status_line FROM sessions WHERE id = $1",
                &[&SESSION],
            )
            .await?
            .get(0);
        assert_eq!(stored.as_deref(), Some("registered"));
        assert_eq!(
            write_status_line(&registry, &caller, "").await?["success"],
            true
        );
        shutdown(bind(&ctx)).await;
        Ok(())
    })
}

fn with_registration_database(test: impl AsyncFnOnce(&RunDatabase) -> Result<()>) -> Result<()> {
    let database = registration_database()?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(test(&database));
    drop(runtime);
    result?;
    database.teardown()?;
    Ok(())
}

// Rust readiness requires the agent monitor and its recovery prerequisites.
static ORDER: LazyLock<Vec<SlotSpec>> = LazyLock::new(|| {
    RECOVERY_ORDER
        .iter()
        .copied()
        .filter(|spec| {
            matches!(
                spec.slot,
                RecoverySlot::HookInboxDrain
                    | RecoverySlot::HookBarrierClassification
                    | RecoverySlot::RestartSessionReconciliation
                    | RecoverySlot::DeadHandoffResume
                    | RecoverySlot::WakeReplayOpen
                    | RecoverySlot::AgentRunReconciliation
                    | RecoverySlot::CompletionSubscriberRecovery
                    | RecoverySlot::AgentLifecycleMonitor
                    | RecoverySlot::PipelineRecovery
                    | RecoverySlot::RecoveryReady
            )
        })
        .collect()
});

fn supervisor(
    home: &Path,
    ctx: &FamilyContext,
    backend: RouteBackend,
    recovery: bool,
) -> Result<BackendSupervisor> {
    let claim =
        claim_pid_file(&home.join("gobby.pid"), Role::Daemon)?.context("fresh fixture pid file")?;
    let config = BackendConfig::from_command_json(home, Some(r#"["/bin/sh","-c","exit 0"]"#))?;
    let activation = [ActivationEntry {
        family: &HOOKS,
        backend,
    }];
    let supervisor = BackendSupervisor::with_runner(None, claim, config, RunnerMode::Rust)
        .with_service_list(START)
        .with_native_families(ctx, &activation);
    if recovery {
        // Exercise the production start cut with scripted inbox replies. The native
        // inbox owner has its own database and registration requirements.
        let owners = OWNER_TABLE
            .iter()
            .find(|row| {
                row.keys
                    .contains(&OwnerKey::Start(StartEntry::MessageProcessor))
            })
            .map_or(&[][..], std::slice::from_ref);
        let supervisor = supervisor.with_owner_table(owners, &activation, ctx)?;
        Ok(supervisor.with_recovery(Arc::new(RecoveryDriver::new(
            &ORDER,
            Vec::new(),
            activation.to_vec(),
            ctx.clone(),
            RecoveryProgress::new(),
            RunMode::Standalone,
            0,
        ))))
    } else {
        Ok(supervisor.with_worker_owners(ctx, &activation)?)
    }
}

async fn attach(
    supervisor: &BackendSupervisor,
    generation: u64,
    native: bool,
    recovery: bool,
) -> Result<()> {
    let mut session = WorkerSession::new(generation).expect("nonzero worker generation");
    let progress = StartupProgress::new();
    let driver = supervisor.recovery_driver();
    let registry = Arc::new(Registry::new(crate::periodic::steps::groups()));
    if let Some(driver) = driver {
        driver.monitor_readiness.set_registry(&registry);
        driver.begin_round(&progress);
        driver.note_spawned();
    }
    let mut results: Vec<_> = START
        .iter()
        .filter(|entry| !native || **entry != StartEntry::MessageProcessor)
        .map(|entry| json!({"entry": entry.name(), "ran": true, "result": {"bound": true}}))
        .collect();
    if recovery {
        results.extend([
            json!({
                "_type": "HookInboxBarrierResult",
                "replayed": 0,
                "timed_out": false,
                "unresolved_run_ids": [],
                "unresolved_session_ids": [],
                "residue_hook_count": 0,
                "live_hook_count": 0,
                "receipt_count": 0,
            }),
            json!({
                "settled": true,
                "session_recovery_safe": true,
                "excluded_session_ids": [],
                "queued_run_ids": [],
                "queued_session_ids": [],
            }),
        ]);
        for spec in &ORDER[2..] {
            results.push(match spec.slot {
                RecoverySlot::AgentLifecycleMonitor | RecoverySlot::PipelineRecovery => {
                    json!({"completed": [], "errors": []})
                }
                RecoverySlot::RecoveryReady => json!(true),
                _ => Value::Null,
            });
        }
    }
    let replies = results.into_iter().enumerate().map(|(index, result)| {
        Ok(json!({
            "protocol_version": 1,
            "generation": generation,
            "operation_id": format!("{generation}:{}", index + 1),
            "result": result,
        })
        .to_string()
        .into_bytes())
    });
    let mut channel = ScriptedChannel::replying(replies);
    let outcome = supervisor
        .start_services(&mut channel, &mut session, &progress, &|| {})
        .await;
    let requests = channel
        .requests
        .iter()
        .map(|request| serde_json::from_slice::<Value>(request))
        .collect::<Result<Vec<_>, _>>()?;
    let operations: Vec<_> = requests
        .iter()
        .map(|request| request["body"]["op"].as_str().expect("service operation"))
        .collect();
    let mut expected = vec!["services.start.http_serve", "services.start.startup_ready"];
    if !native {
        expected.insert(0, "services.start.message_processor");
    }
    if recovery {
        expected.extend(ORDER.iter().filter_map(|spec| spec.python_op));
    }
    assert_eq!(operations, expected);
    if let Some(driver) = driver {
        assert!(matches!(outcome, Ok(Some(_))), "{outcome:?}");
        let report: Value = serde_json::from_slice(&progress.body())?;
        assert_eq!(report["restart_recovery_pending"], false);
        assert_eq!(driver.startup_entries(&session).len(), 1);
        assert_eq!(
            session.proved_owner_skip(OwnerKey::Start(StartEntry::MessageProcessor)),
            native
        );
        driver.note_child_exited(&progress);
        driver.note_worker_reaped();
    } else {
        assert!(matches!(outcome, Ok(None)));
    }
    Ok(())
}

#[tokio::test]
async fn dormant_and_proxy_select_the_python_processor() -> Result<()> {
    for (backend, requested) in [(RouteBackend::Native, false), (RouteBackend::Proxy, true)] {
        let mut fixture = Fixture::new(backend).await?;
        let native = processor_requested(&fixture.parts, backend, requested);
        publish_door(fixture.served, &mut fixture.parts, native).await;
        let ctx = FamilyContext::new(fixture.parts);
        let supervisor = supervisor(fixture.home.path(), &ctx, backend, false)?;
        attach(&supervisor, 1, false, false).await?;
        assert!(!fixture.processor.is_running());
        shutdown(bind(&ctx)).await;
    }
    Ok(())
}

#[tokio::test]
async fn disabled_tracking_never_starts_a_pump() -> Result<()> {
    let backend = RouteBackend::Native;
    let mut fixture = Fixture::new(backend).await?;
    fixture
        .parts
        .config_publisher
        .reload(|| async {
            Ok::<_, anyhow::Error>(ConfigEpoch {
                revision: 1,
                active_values: Arc::new(serde_json::Map::from_iter([(
                    "message_tracking.enabled".into(),
                    json!(false),
                )])),
            })
        })
        .await?;
    let native = processor_requested(&fixture.parts, backend, true);
    publish_door(fixture.served, &mut fixture.parts, native).await;
    let ctx = FamilyContext::new(fixture.parts);
    let supervisor = supervisor(fixture.home.path(), &ctx, backend, true)?;
    attach(&supervisor, 1, false, true).await?;
    assert!(!fixture.processor.is_running());
    shutdown(bind(&ctx)).await;
    Ok(())
}

#[test]
fn native_processor_owns_cold_start_and_worker_respawn() -> Result<()> {
    with_registration_database(async |database| {
        for recovery in [false, true] {
            let backend = RouteBackend::Native;
            let mut fixture =
                Fixture::with_processor_override(backend, true, Some(database)).await?;
            fixture.register().await?;
            fixture.host.release.notify_one();
            let native = processor_requested(&fixture.parts, backend, true);
            publish_door(fixture.served, &mut fixture.parts, native).await;
            let ctx = FamilyContext::new(fixture.parts);
            let supervisor = supervisor(fixture.home.path(), &ctx, backend, recovery)?;
            attach(&supervisor, 1, true, recovery).await?;
            assert!(fixture.processor.is_running());
            tokio::time::timeout(Duration::from_secs(5), fixture.host.idle.notified()).await?;
            let registered = fixture
                .processor
                .state(SESSION)
                .context("registered session")?;
            assert!(registered.caught_up);
            attach(&supervisor, 2, true, recovery).await?;
            assert!(fixture.processor.is_running());
            assert_eq!(fixture.processor.state(SESSION), Some(registered));
            shutdown(bind(&ctx)).await;
            assert_eq!(fixture.host.completed.load(Ordering::SeqCst), 1);
            assert!(!fixture.processor.is_running());
        }
        Ok(())
    })
}

#[test]
fn native_processor_and_hook_execution_share_the_registered_lanes() -> Result<()> {
    with_registration_database(async |database| {
        let Fixture {
            home: _home,
            mut parts,
            served,
            ..
        } = Fixture::with_processor_override(RouteBackend::Native, false, Some(database)).await?;
        let requested = processor_requested(&parts, RouteBackend::Native, true);
        assert!(requested);
        publish_door(served, &mut parts, requested).await;

        let lanes = parts
            .extensions
            .get::<Lanes>()
            .context("registered lanes")?;
        let owner = parts
            .extensions
            .get::<ProcessorOwner>()
            .context("processor owner")?;
        let ProcessorOwner::Native(processor) = owner.as_ref() else {
            anyhow::bail!("the native processor owns this generation");
        };
        let ctx = FamilyContext::new(parts);
        let execution = HookExecution::new(ctx.clone());
        let shared_lanes = execution.shares_lanes(&lanes);
        let shared_processor = Arc::ptr_eq(processor, lanes.processor().context("lane processor")?);
        let served = bind(&ctx).context("published hook door")?;
        shutdown(Some(served)).await;
        assert!(shared_lanes);
        assert!(shared_processor);
        Ok(())
    })
}

#[tokio::test]
async fn missing_door_inputs_refuse_native_worker_startup() -> Result<()> {
    let backend = RouteBackend::Native;
    for missing in ["pool", "transcripts", "tools", "machine"] {
        for requested in [false, true] {
            let mut fixture = Fixture::new(backend).await?;
            let parts = &mut fixture.parts;
            let pool = parts.serve_pool.clone().context("fixture pool")?;
            let mut extensions = Extensions::default();
            extensions.insert(gateway_slot::GatewaySlot::default());
            if missing != "transcripts" {
                extensions.insert(TranscriptHost::new(pool, parts.home.clone()));
            }
            if missing != "tools" {
                extensions.insert(NativeToolsSlot::default());
            }
            if missing != "machine" {
                std::fs::write(parts.home.join("machine_id"), MACHINE.to_string())?;
            }
            if missing == "pool" {
                parts.serve_pool = None;
            }
            parts.extensions = extensions;
            let ctx = FamilyContext::new(ContextParts {
                publisher: Arc::clone(&parts.publisher),
                backend: None,
                lease: None,
                budget: None,
                serve_pool: parts.serve_pool.clone(),
                config: parts.config.clone(),
                home: parts.home.clone(),
                degraded: Default::default(),
                config_publisher: Arc::clone(&parts.config_publisher),
                startup: None,
                extensions: parts.extensions.clone(),
            });
            install_with_processor(&ctx, parts, requested, false, false)
                .await
                .expect("processor fixture installs without Chat");
            let ctx = FamilyContext::new(fixture.parts);
            assert!(bind(&ctx).is_none());
            assert!(!fixture.processor.is_running());
            let owner = supervisor(fixture.home.path(), &ctx, backend, false);
            assert_eq!(owner.is_err(), requested, "missing {missing}");
            shutdown(Some(fixture.served)).await;
        }
    }
    Ok(())
}

#[test]
fn processor_joins_before_serve_pool_release() -> Result<()> {
    with_registration_database(async |database| {
        let backend = RouteBackend::Native;
        let mut missing = Fixture::new(backend).await?;
        missing.parts.serve_pool = None;
        assert!(
            install_processor(&mut missing.served, &mut missing.parts)
                .await
                .is_err(),
            "a missing pool must refuse startup"
        );
        assert!(!missing.processor.is_running());
        shutdown(Some(missing.served)).await;

        let mut unarmed = Fixture::new(backend).await?;
        unarmed.parts.serve_pool.as_ref().unwrap().revoke_fence();
        assert!(
            install_processor(&mut unarmed.served, &mut unarmed.parts)
                .await
                .is_err(),
            "a revoked fence must refuse startup"
        );
        assert!(!unarmed.processor.is_running());
        shutdown(Some(unarmed.served)).await;

        let mut incomplete = Fixture::new(backend).await?;
        incomplete.parts.extensions = Extensions::default();
        assert!(
            install_processor(&mut incomplete.served, &mut incomplete.parts)
                .await
                .is_err(),
            "missing processor ports must refuse startup"
        );
        assert!(!incomplete.processor.is_running());
        shutdown(Some(incomplete.served)).await;

        let mut fixture = Fixture::with_processor_override(backend, true, Some(database)).await?;
        fixture.register().await?;
        publish_door(fixture.served, &mut fixture.parts, true).await;
        let ctx = FamilyContext::new(fixture.parts);
        let served = bind(&ctx).context("published processor door")?;
        assert!(bind(&ctx).is_none(), "only one handoff per generation");
        tokio::time::timeout(Duration::from_secs(5), fixture.host.entered.notified()).await?;
        let stop = shutdown(Some(served));
        tokio::pin!(stop);
        assert!(
            futures_util::poll!(&mut stop).is_pending(),
            "the busy pass must finish first"
        );
        fixture.host.release.notify_one();
        tokio::time::timeout(Duration::from_secs(5), stop).await?;
        assert_eq!(fixture.host.completed.load(Ordering::SeqCst), 1);
        assert!(!fixture.processor.is_running());
        let flush = fixture
            .processor
            .flush(SESSION)
            .await
            .expect("flush result");
        assert!(!flush.flushed);
        assert_eq!(fixture.host.completed.load(Ordering::SeqCst), 1);
        let pool = ctx.serve_pool().context("pool retained through shutdown")?;
        assert!(pool.capture_fence().is_armed_for(&pool));
        Ok(())
    })
}
