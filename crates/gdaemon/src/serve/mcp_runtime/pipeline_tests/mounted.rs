use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use gobby_agents::messaging::{Message as MailMessage, WakeDispatcher, WakeOutcome};
use gobby_core::bootstrap::{DatastoreMode, FilesHomeView};
use gobby_core::break_glass;
use gobby_core::domain_error::DomainError;
use gobby_core::family::lifecycle::SpawnKind;
use gobby_core::hub_identity::{
    ensure_personal_project, ensure_system_session, require_sole_user, system_session_id,
    upsert_machine_seen,
};
use gobby_core::mcp::LauncherScope;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::Pool;
use gobby_core::project::PERSONAL_PROJECT_ID;
use gobby_core::recovery_step::{RecoveryProgress, StepInput, StepOutput};
use gobby_core::route_family::BoxFut;
use gobby_core::write_fence::WriteFence;
use gobby_pipelines::executions::{CreateExecution, ExecutionStatus, ExecutionStore};
use gobby_pipelines::executor::{ApprovalRequired, ExecError};
use gobby_pipelines::http::executions::PipelineExecutions;
use gobby_pipelines::runs::RunRequest;
use gobby_pipelines::store::{CreateDefinition, DefinitionSource, PipelineStore};
use gobby_sessions::StatusWorker;
use gobby_sessions::activity_pulse::ActivityPulse;
use gobby_sessions::transcript_service::TranscriptHost;
use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::Message;
use uuid::Uuid;

use super::{
    BTreeMap, FAMILIES, FAMILY, FamilyContext, PipelineRuntime, RecoveryRegistry, RecoverySlot,
    RouteBackend, activation_plan, install_mcp_runtime, parts,
};
use crate::completion_delivery::{DeliveryStop, hub_ports, serve_completion};
use crate::front_door::auth::AuthState;
use crate::front_door::health::BackendState;
use crate::front_door::hook_runtime::gateway_slot::GatewaySlot;
use crate::front_door::internal_call::InternalCaller;
use crate::front_door::proxy::client_for;
use crate::front_door::routes::RouteTable;
use crate::front_door::{FrontDoor, FrontDoorState};
use crate::hook_handlers::test_support::with_hook_database_on_prepared;
use crate::lifecycle::stop::control::StopControl;
use crate::lifecycle::worker_handshake::RunnerMode;
use crate::lifecycle::worker_ops::WorkerOps;
use crate::mcp::caller_sessions::HubCallerSessions;
use crate::mcp::intercept::NativeTools;
use crate::mcp::preflight::WorkerHandle;
use crate::mcp::registry_hook::pipeline_executions::{NativeKeys, StartupDefinitions};
use crate::mcp::registry_hook::{ServeDeps, production_registry};
use crate::mcp::routing::Backend;
use crate::pipeline_host::recovery::cut_active;
use crate::serve::admin_ports::{Dirs, build};
use crate::serve::mcp_runtime::{GatewayMount, McpBindHost};
use crate::serve::{backend_table, hook_door};
use crate::startup::StartForm;
use crate::websocket::broker::{Batch, BroadcastBroker, ConnectionId};
use crate::websocket::subscriptions::EntryMode;

#[path = "mounted/terminal.rs"]
mod terminal;
#[path = "mounted/websocket.rs"]
mod websocket;

const DEPLOYMENT: &str = "pipeline-mount-fixture";
const NAME: &str = "fixture-mounted-pipeline";

struct FixtureWake;

impl WakeDispatcher for FixtureWake {
    fn dispatch<'a>(
        &'a self,
        _: &'a [MailMessage],
    ) -> BoxFut<'a, Result<Vec<WakeOutcome>, DomainError>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

struct Fixture {
    home: tempfile::TempDir,
    machine: Uuid,
    user: Uuid,
    project: Uuid,
    broker: BroadcastBroker,
    registry: RecoveryRegistry,
}

impl Fixture {
    fn new() -> Result<Self> {
        let fixture = Self {
            home: tempfile::tempdir()?,
            machine: Uuid::new_v4(),
            user: Uuid::new_v4(),
            project: PERSONAL_PROJECT_ID.parse()?,
            broker: BroadcastBroker::default(),
            registry: RecoveryRegistry::default(),
        };
        std::fs::write(
            fixture.home.path().join("machine_id"),
            fixture.machine.to_string(),
        )?;
        Ok(fixture)
    }

    fn prepare(&self, url: &str) -> Result<()> {
        let mut client = connect_readwrite_without_grant(url)?;
        client.execute(
            "INSERT INTO users (id, email, name, password_hash)
             VALUES ($1, 'pipeline-mount@example.invalid', 'Fixture', 'unused')",
            &[&self.user],
        )?;
        assert_eq!(require_sole_user(&mut client)?, self.user);
        ensure_personal_project(
            &mut client,
            &FilesHomeView {
                datastore_mode: DatastoreMode::Local,
                files_home: None,
                hub_daemon_url: None,
            },
            &mut Vec::new(),
        )?;
        upsert_machine_seen(&mut client, self.machine, self.user)?;
        ensure_system_session(&mut client, self.machine)?;
        client.execute(
            "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
             VALUES ($1, 1, 'fixture')",
            &[&DEPLOYMENT],
        )?;
        Ok(())
    }

    async fn start(&self, pool: &Arc<Pool>) -> Result<(FamilyContext, DeliveryStop)> {
        self.start_with(pool, |_| {}).await
    }

    async fn start_with(
        &self,
        pool: &Arc<Pool>,
        extend: impl FnOnce(&mut gobby_core::family::Extensions),
    ) -> Result<(FamilyContext, DeliveryStop)> {
        self.start_on(pool, RouteBackend::Native, extend).await
    }

    async fn start_on(
        &self,
        pool: &Arc<Pool>,
        backend: RouteBackend,
        extend: impl FnOnce(&mut gobby_core::family::Extensions),
    ) -> Result<(FamilyContext, DeliveryStop)> {
        let home = self.home.path();
        let mut parts = parts(home, self.registry.clone());
        parts.serve_pool = Some(Arc::clone(pool));
        let ops: WorkerOps = WorkerOps::new(watch::channel(None).1);
        let (lifecycle, _) = build(
            StartForm::NoWorker,
            RunnerMode::Rust,
            StopControl::new().0,
            ops.clone(),
            ([127, 0, 0, 1], 1).into(),
            Dirs {
                home,
                bin: home.join("bin"),
            },
            pool,
        )
        .context("isolated admin lifecycle ports")?;
        if backend == RouteBackend::Native {
            parts
                .extensions
                .insert(StartupDefinitions::load(pool).await?);
        }
        let registry = production_registry(&mut ServeDeps {
            pool: Arc::clone(pool),
            services: &mut parts.extensions,
            composer_release: None,
            worker_ops: ops.clone(),
        })?;
        let keys = parts.extensions.get::<NativeKeys>();
        let selected = keys.as_deref().map_or(&[][..], |keys| keys.0.as_slice());
        let routes = BTreeMap::from([(FAMILY.to_owned(), backend)]);
        let auth = AuthState::new(
            "pipeline-mount-fixture".to_owned(),
            None,
            home.join("bootstrap.yaml"),
        )?;
        let caller = InternalCaller::for_backend(
            ([127, 0, 0, 1], 1).into(),
            Arc::new(auth),
            StartForm::NoWorker,
        );
        let worker: WorkerHandle = WorkerHandle::new(watch::channel(None).1);
        let policy = hook_door::gateway(
            &routes,
            crate::mcp::serve_policy(worker.with_policy_http(caller)),
            &mut parts.extensions,
        );
        let table = backend_table(&registry, selected, policy)?;
        let tools = NativeTools::new(
            registry,
            table,
            Arc::new(HubCallerSessions::new(Arc::clone(pool))),
        )
        .with_machine(Some(self.machine.to_string()));
        parts.extensions.insert(tools);
        parts.extensions.insert(GatewaySlot::default());
        parts.extensions.insert(self.broker.clone());
        parts.extensions.insert(lifecycle);
        parts.extensions.insert(ops.clone());
        parts.extensions.insert(ActivityPulse::default());
        parts.extensions.insert(StatusWorker(Arc::new(|_, _| {})));
        let wakes: Arc<dyn WakeDispatcher> = Arc::new(FixtureWake);
        parts.extensions.insert(wakes);
        parts
            .extensions
            .insert(TranscriptHost::new(Arc::clone(pool), home.to_path_buf()));
        parts
            .extensions
            .insert(McpBindHost("127.0.0.1".to_owned(), GatewayMount::Native));
        let stop = serve_completion(
            &mut parts.extensions,
            ops,
            hub_ports(pool, home, None),
            RecoveryProgress::default(),
        );
        extend(&mut parts.extensions);
        let activation = activation_plan(FAMILIES, &routes);
        let startup = install_mcp_runtime(parts, &activation).await;
        match startup {
            Ok(parts) => Ok((FamilyContext::new(parts), stop)),
            Err(failure) => {
                stop.stop().await;
                Err(anyhow::anyhow!(
                    "{} startup: {}",
                    failure.family,
                    failure.message
                ))
            }
        }
    }

    async fn create_running(&self, executions: &ExecutionStore) -> Result<Uuid> {
        let execution = executions
            .create_execution(CreateExecution {
                pipeline_name: NAME.into(),
                session_id: Some(system_session_id(self.machine)),
                ..Default::default()
            })
            .await?;
        let running = executions
            .update_execution_status(execution.id, ExecutionStatus::Running, None, None)
            .await?
            .context("start the fixture execution")?;
        assert_eq!(running.status, ExecutionStatus::Running);
        Ok(running.id)
    }
}

#[test]
fn mounted_pipeline_registers_recovery_with_the_pre_admission_cutoff() -> Result<()> {
    let fixture = Fixture::new()?;
    with_hook_database_on_prepared(
        &mut tokio::runtime::Builder::new_current_thread(),
        |url| fixture.prepare(url),
        async |pool| {
            pool.rebind_fence(WriteFence::new(DEPLOYMENT, 1));
            let executions = ExecutionStore::new(Arc::clone(&pool), Some(fixture.project));
            let previous = fixture.create_running(&executions).await?;
            let (context, stop) = fixture.start(&pool).await?;
            let result = async {
                let fresh = fixture.create_running(&executions).await?;
                let steps = fixture.registry.freeze();
                let recovery: Vec<_> = steps
                    .iter()
                    .filter(|entry| entry.slot == RecoverySlot::PipelineRecovery)
                    .collect();
                anyhow::ensure!(
                    recovery.len() == 1,
                    "serve startup must register one pipeline recovery callback"
                );
                assert!(context.extension::<PipelineRuntime>().is_some());
                assert!(cut_active(&context));
                let output = recovery[0]
                    .step
                    .run(
                        &context,
                        StepInput {
                            spawn: SpawnKind::FirstStart,
                            restart_horizon_ms: 0,
                            drain: None,
                            outcome: None,
                            barrier: None,
                            barrier_complete: Some(true),
                        },
                    )
                    .await
                    .map_err(|error| anyhow::anyhow!("pipeline recovery: {error:?}"))?;
                assert_eq!(output, StepOutput::Done);
                let previous = executions
                    .get_execution(previous)
                    .await?
                    .context("previous execution")?;
                let fresh = executions
                    .get_execution(fresh)
                    .await?
                    .context("fresh execution")?;
                assert_eq!(previous.status, ExecutionStatus::Interrupted);
                assert_eq!(fresh.status, ExecutionStatus::Running);
                Ok(())
            }
            .await;
            stop.stop().await;
            result
        },
    )
}

#[test]
fn mounted_pipeline_publishes_to_the_serving_broker() -> Result<()> {
    let fixture = Fixture::new()?;
    with_hook_database_on_prepared(
        &mut tokio::runtime::Builder::new_current_thread(),
        |url| fixture.prepare(url),
        async |pool| {
            pool.rebind_fence(WriteFence::new(DEPLOYMENT, 1));
            create_approval_pipeline(&pool, fixture.project).await?;
            let (proxy, proxy_stop) = fixture.start_on(&pool, RouteBackend::Proxy, |_| {}).await?;
            proxy_stop.stop().await;
            let proxy_tools = proxy.extension::<NativeTools>().context("Proxy tools")?;
            let server = "gobby-workflows";
            let exposed = format!("pipeline:{NAME}");
            for name in ["run_pipeline", "list_pipelines"] {
                assert_eq!(proxy_tools.table().backend(server, name), Backend::Proxy);
            }
            assert!(proxy_tools.registry().tool(server, &exposed).is_none());
            assert!(proxy.extension::<PipelineRuntime>().is_none());
            assert!(proxy.extension::<PipelineExecutions>().is_none());
            assert!(!cut_active(&proxy));
            let (context, stop) = fixture.start(&pool).await?;
            let result = async {
                let native = context.extension::<NativeTools>().context("Native tools")?;
                for name in ["run_pipeline", "list_pipelines", exposed.as_str()] {
                    assert!(native.registry().tool(server, name).is_some(), "{name}");
                    assert_eq!(
                        native.table().backend(server, name),
                        Backend::Native,
                        "{name}"
                    );
                }
                assert!(context.extension::<PipelineExecutions>().is_some());
                receive_pipeline_events(&fixture, &context).await?;
                mounted_execution_post_refuses_missing_project(&fixture, context).await
            }
            .await;
            stop.stop().await;
            result
        },
    )
}

async fn mounted_execution_post_refuses_missing_project(
    fixture: &Fixture,
    context: FamilyContext,
) -> Result<()> {
    let home = fixture.home.path();
    break_glass::ensure_credential(home)?;
    let credential =
        break_glass::credential(&break_glass::path(home)).context("fixture credential")?;
    let auth = AuthState::new(
        "pipeline-mount-fixture".to_owned(),
        None,
        home.join("bootstrap.yaml"),
    )?;
    let mut state = FrontDoorState::new(
        ([127, 0, 0, 1], 1).into(),
        BackendState::Down,
        Arc::new(auth),
    );
    state.client = client_for(StartForm::NoWorker);
    state.context = Arc::new(context);
    state.credential_home = Some(Arc::from(home));
    let routes = BTreeMap::from([(FAMILY.to_owned(), RouteBackend::Native)]);
    let table = RouteTable::new(FAMILIES, &routes, &state);
    let request = Request::builder()
        .method(Method::POST)
        .uri("/api/pipelines/run")
        .header("content-type", "application/json")
        .header(break_glass::HEADER, credential)
        .body(Body::from(r#"{"name":"synthetic-pipeline"}"#))?;
    let response = FrontDoor::new(state, table)
        .handle(request, ([127, 0, 0, 1], 42000).into(), false)
        .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body: Value = serde_json::from_slice(&to_bytes(response.into_body(), 4096).await?)?;
    assert_eq!(body["detail"], "project_id required for pipeline execution");
    Ok(())
}

async fn receive_pipeline_events(fixture: &Fixture, context: &FamilyContext) -> Result<()> {
    let broker = &fixture.broker;
    let (send, mut receive) = mpsc::unbounded_channel::<Message>();
    let sink = futures_util::sink::unfold(send, |send, frame| async move {
        send.send(frame)
            .map_err(|_| std::io::Error::other("fixture receiver closed"))?;
        Ok::<_, std::io::Error>(send)
    });
    let socket = broker
        .register(
            ConnectionId::new(1),
            EntryMode::Browser,
            false,
            Box::pin(sink),
            || {},
        )
        .map_err(|error| anyhow::anyhow!("register fixture subscriber: {error:?}"))?;
    broker.add_subscriptions(socket.id(), vec!["pipeline_event".into()]);
    let approval = run_to_approval(fixture, context).await?;
    let marker = "fixture pipeline publication boundary";
    broker.reply(
        &socket,
        Batch::text(marker.into()).expect("small fixture marker"),
    );
    let mut events = Vec::new();
    loop {
        let Some(Message::Text(frame)) =
            tokio::time::timeout(Duration::from_secs(3), receive.recv()).await?
        else {
            anyhow::bail!("expected pipeline text frames");
        };
        if frame.as_str() == marker {
            break;
        }
        events.push(serde_json::from_str::<Value>(frame.as_str())?);
    }
    assert_eq!(
        events.first().map(|frame| &frame["event"]),
        Some(&json!("pipeline_started"))
    );
    assert_eq!(
        events.last().map(|frame| &frame["event"]),
        Some(&json!("approval_required"))
    );
    for event in events {
        assert_eq!(event["type"], "pipeline_event");
        assert_eq!(event["execution_id"], json!(approval.execution_id));
    }
    Ok(())
}

async fn create_approval_pipeline(pool: &Arc<Pool>, project: Uuid) -> Result<()> {
    PipelineStore::from_shared_pool(Arc::clone(pool))
        .create(CreateDefinition {
            project_id: Some(project),
            name: NAME.into(),
            description: None,
            enabled: true,
            version: "1.0.0".into(),
            definition_json: json!({"name": NAME, "type": "pipeline", "expose_as_tool": true, "steps": [{
                "id": "gate",
                "mcp": {"server": "fixture", "tool": "echo"},
                "approval": {"required": true},
            }]}),
            canvas_json: None,
            source: DefinitionSource::Custom,
            tags: None,
        })
        .await?;
    Ok(())
}

async fn run_to_approval(fixture: &Fixture, context: &FamilyContext) -> Result<ApprovalRequired> {
    let runtime = context
        .extension::<PipelineRuntime>()
        .context("serve startup must publish the native pipeline runtime")?;
    let settled = runtime
        .control
        .run_foreground(RunRequest {
            name: NAME.into(),
            inputs: Map::new(),
            project_id: fixture.project,
            session_id: Some(system_session_id(fixture.machine)),
            continuation_prompt: None,
            launcher: LauncherScope::bound(Some(fixture.user.to_string())),
        })
        .await
        .map_err(|error| anyhow::anyhow!("start fixture pipeline: {error}"))?;
    let Err(ExecError::ApprovalRequired(approval)) = settled else {
        anyhow::bail!("pipeline must reach its synthetic approval gate");
    };
    Ok(approval)
}
