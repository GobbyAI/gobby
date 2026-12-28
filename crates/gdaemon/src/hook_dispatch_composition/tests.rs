use std::{
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use gobby_core::{
    bootstrap::RouteBackend,
    hook_ledger::EpochScope,
    postgres::connect_readwrite_without_grant,
    postgres_pool::{Pool, PoolSettings},
    route_family::BoxFut,
    schema::{SchemaRunner, schema_identity},
};
use gobby_ingress::{
    pipeline::{
        DispatchError,
        compaction::UnboundCompactionReader,
        health::{HealthMonitor, HealthStatus},
        ordering::{AdmittedDelivery, HookCallerScope, HookManager, ResponseObservers, Webhooks},
        project::{ProjectCheckout, ProjectReads, ProjectSession},
    },
    seams::{HandlerError, HookHandlers},
    sessions::{
        activation::UnboundDeferredMaterialization,
        coordinator::{SessionCoordinator, StartupKey, StartupMark, StartupRegistration},
        lookup::{BindingRow, BoundSession, TerminalChecks},
        preparation::{PreparationEffect, PreparationOwner, SelectedSession, Selection},
    },
};
use gobby_sessions::{hook_rows::HookRows, mutate::StatusSink, processor::Processor};
use gobby_terminals::{
    family::{OWNERSHIP_DEFAULT, RouteLatch, SupervisorMode, TerminalFamily, WsRoutes},
    host::{HostOptions, PostgresEpochAuthority},
    native_write::NativeWrite,
    write_api::{Route, TokenSlot},
};
use gobby_test_support::{
    database::{RunDatabase, start_migrated_run_database},
    hub_guard::{GuardMode, check_test_hub, database_url_for_tests},
};
use gobby_workflows::{
    definitions::RuleTriggerEvent,
    engine::{
        compiled::HubRuleSource,
        driver::{AdmissionRelease, DriverError, DriverOutcome, PassProject},
        native_driver::{
            DriverLifecycle, LifecycleContext, NativeRuleDriver, OwnedHubDriverStore, PassMode,
            PassRunner,
        },
        tool_class::ToolClassPolicy,
    },
    event::{ContextPart, HookDecision, HookEvent, HookEventType, HookResponse, SessionSource},
};
use serde_json::json;
use time::OffsetDateTime;
use uuid::Uuid;

use super::HookDispatchComposition;
use crate::{
    hook_definition_reads::hook_definition_reads,
    hook_handoff_delivery::{HandoffDeliveryRequest, delegate_after_tool_handoff},
    hook_preparation_composition::test_processor,
    hook_session_end::unregister_session_end_processor,
    lifecycle::worker_ops::WorkerOps,
};

mod admitted_activation;
mod dormant_assembly;
mod flip_owners;
mod manager_start;
mod post_compact;
mod project_reads;
mod recorded_receipt;
pub(crate) use recorded_receipt::native_receipt_lifecycle;
mod summary;
mod typed_stop;

const HUB: Uuid = Uuid::from_u128(201);
const FOREIGN: Uuid = Uuid::from_u128(202);
const PROJECT: Uuid = Uuid::from_u128(203);
const LOCAL_SESSION: Uuid = Uuid::from_u128(204);
const FOREIGN_SESSION: Uuid = Uuid::from_u128(205);
const RECEIPT_VARIABLE: &str = "fixture_receipt_settled";

#[derive(Debug, PartialEq)]
enum Seen {
    Rule(Option<Uuid>, PassProject),
    Handler(serde_json::Value),
    ReceiptVariable(Option<serde_json::Value>),
}

#[derive(Default)]
struct Fixture {
    seen: Mutex<Vec<Seen>>,
    active_project_read: Option<Result<Option<ProjectSession>, DispatchError>>,
    receipt_variable: Option<&'static str>,
    end_processor: Option<Processor>,
    block_end: AtomicBool,
    handoff: Option<HandoffFixture>,
}

struct HandoffFixture {
    terminals: RouteLatch,
    route: Option<Arc<Route>>,
    eligible_attempt: Option<(Uuid, &'static str)>,
    requested: Mutex<Vec<HandoffDeliveryRequest<'static>>>,
}

impl DriverLifecycle for Fixture {
    fn run<'a>(
        &'a self,
        context: LifecycleContext<'a>,
        pass: &'a mut dyn PassRunner,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        Box::pin(async move {
            self.seen
                .lock()
                .unwrap()
                .push(Seen::Rule(context.session_id, context.project));
            let trigger = if context.event.event_type == HookEventType::BeforeTool {
                let variable = self.receipt_variable.unwrap_or(RECEIPT_VARIABLE);
                self.seen.lock().unwrap().push(Seen::ReceiptVariable(
                    context.variables.get(variable).cloned(),
                ));
                RuleTriggerEvent::BeforeTool
            } else {
                RuleTriggerEvent::BeforeAgent
            };
            let decision = pass
                .evaluate(
                    &[trigger],
                    &context.event.data,
                    context.variables,
                    &Default::default(),
                    PassMode::Full,
                )
                .await?;
            Ok(DriverOutcome {
                response: decision.response,
                eager_changes: decision.eager_changes,
                staged_effects: Default::default(),
                outcome: decision.outcome,
                audit_records: Vec::new(),
                observed_claim_task_id: None,
            })
        })
    }
}

impl HookHandlers for Fixture {
    fn has_handler(&self, event: HookEventType) -> bool {
        matches!(
            event,
            HookEventType::BeforeAgent | HookEventType::BeforeTool
        ) || (event == HookEventType::SessionEnd && self.end_processor.is_some())
            || (event == HookEventType::AfterTool && self.handoff.is_some())
    }

    fn handle_session_start<'a>(
        &'a self,
        _: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<HookResponse, HandlerError>> {
        panic!("dispatch selected the start handler")
    }

    fn handle_session_end<'a>(
        &'a self,
        event: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<HookResponse, HandlerError>> {
        Box::pin(async move {
            let processor = self.end_processor.as_ref().expect("end handler is enabled");
            let admitted_id = &event.metadata["_platform_session_id"];
            assert_eq!(admitted_id, &json!(LOCAL_SESSION));
            self.seen
                .lock()
                .unwrap()
                .push(Seen::Handler(admitted_id.clone()));
            unregister_session_end_processor(processor, LOCAL_SESSION);
            Ok(HookResponse::default())
        })
    }

    fn handle_event<'a>(
        &'a self,
        event: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<HookResponse, HandlerError>> {
        Box::pin(async move {
            self.seen.lock().unwrap().push(Seen::Handler(
                event.metadata["_platform_session_id"].clone(),
            ));
            if let (HookEventType::AfterTool, Some(handoff)) = (event.event_type, &self.handoff) {
                let session_id = event.metadata["_platform_session_id"]
                    .as_str()
                    .unwrap()
                    .parse::<Uuid>()
                    .unwrap();
                // The fixture supplies the classified result independently of hook text.
                let completion = handoff.eligible_attempt.map(|(session_id, attempt_id)| {
                    HandoffDeliveryRequest {
                        session_id,
                        attempt_id,
                    }
                });
                delegate_after_tool_handoff(
                    &handoff.terminals,
                    handoff.route.as_deref(),
                    session_id,
                    completion,
                    |_, request| handoff.requested.lock().unwrap().push(request),
                );
            }
            Ok(HookResponse {
                reason: Some("handled fixture delivery".into()),
                ..Default::default()
            })
        })
    }
}

impl HealthMonitor for Fixture {
    fn cached_status(&self) -> Result<HealthStatus, DispatchError> {
        Ok(HealthStatus {
            ready: true,
            status: "healthy".into(),
            reason: None,
        })
    }

    fn check_now(&self) -> BoxFut<'_, Result<bool, DispatchError>> {
        panic!("cached health is ready")
    }
    fn sleep(&self, _: Duration) -> BoxFut<'_, ()> {
        panic!("cached health is ready")
    }
    fn restart_source(&self, _: Duration) -> Result<Option<String>, DispatchError> {
        panic!("cached health is ready")
    }
}

impl ProjectReads for Fixture {
    fn by_session_id<'a>(
        &'a self,
        _: &'a str,
    ) -> BoxFut<'a, Result<Option<ProjectSession>, DispatchError>> {
        panic!("project is admitted")
    }
    fn cached_session<'a>(
        &'a self,
        _: &'a HookEvent,
    ) -> BoxFut<'a, Result<Option<ProjectSession>, DispatchError>> {
        panic!("project is admitted")
    }
    fn active_session<'a>(
        &'a self,
        _: &'a HookEvent,
    ) -> BoxFut<'a, Result<Option<ProjectSession>, DispatchError>> {
        Box::pin(async {
            self.active_project_read
                .clone()
                .expect("project is admitted")
        })
    }
    fn recover_session<'a>(
        &'a self,
        _: &'a HookEvent,
    ) -> BoxFut<'a, Result<Option<ProjectSession>, DispatchError>> {
        panic!("project is admitted")
    }
    fn checkouts<'a>(
        &'a self,
        _: &'a str,
    ) -> BoxFut<'a, Result<Vec<ProjectCheckout>, DispatchError>> {
        panic!("project is admitted")
    }
    fn current_context(&self) -> BoxFut<'_, Result<Option<String>, DispatchError>> {
        panic!("project is admitted")
    }
    fn local_project<'a>(
        &'a self,
        _: Option<&'a str>,
    ) -> BoxFut<'a, Result<Option<String>, DispatchError>> {
        panic!("project is admitted")
    }
}

impl StartupRegistration for Fixture {
    fn read_mark<'a>(
        &'a self,
        _: StartupKey<'a>,
    ) -> BoxFut<'a, Result<Option<StartupMark>, DispatchError>> {
        panic!("the sessions owner reads startup marks")
    }
    fn register<'a>(
        &'a self,
        _: StartupKey<'a>,
        _: &'a HookEvent,
        _: Option<StartupMark>,
    ) -> BoxFut<'a, Result<BindingRow, DispatchError>> {
        panic!("the sessions owner registers sessions")
    }
    fn delete_mark<'a>(&'a self, _: StartupKey<'a>) -> BoxFut<'a, Result<(), DispatchError>> {
        panic!("the sessions owner deletes startup marks")
    }
}

impl PreparationOwner for Fixture {
    fn select<'a>(
        &'a self,
        _: &'a HookEvent,
        _: EpochScope,
        _: Selection<'a>,
    ) -> BoxFut<'a, Result<SelectedSession, DispatchError>> {
        panic!("the sessions owner selects rows")
    }

    fn effect<'a>(
        &'a self,
        _: &'a mut HookEvent,
        _: EpochScope,
        _: Option<&'a BoundSession>,
        _: PreparationEffect,
    ) -> BoxFut<'a, Result<Option<HookResponse>, DispatchError>> {
        Box::pin(async { Ok(None) })
    }

    fn reconcile<'a>(&'a self, _: &'a mut HookEvent) -> BoxFut<'a, Result<(), DispatchError>> {
        Box::pin(async { Ok(()) })
    }

    fn tool_classes<'a>(
        &'a self,
        _: &'a HookEvent,
    ) -> BoxFut<'a, Result<ToolClassPolicy, DispatchError>> {
        Box::pin(async { Ok(ToolClassPolicy::default()) })
    }
}

impl TerminalChecks for Fixture {
    fn recorded_process_is_alive<'a>(&'a self, _: &'a BindingRow) -> BoxFut<'a, bool> {
        assert!(
            self.end_processor.is_some(),
            "this is not a terminal delivery"
        );
        Box::pin(async { false })
    }
    fn sender_belongs_to_seat<'a>(
        &'a self,
        _: &'a HookEvent,
        _: &'a BindingRow,
    ) -> BoxFut<'a, bool> {
        panic!("this is not a terminal delivery")
    }
}

impl ResponseObservers for Fixture {
    fn enrich<'a>(
        &'a self,
        _: &'a HookEvent,
        _: &'a mut HookResponse,
        _: &'a [ContextPart],
    ) -> BoxFut<'a, Result<(), DispatchError>> {
        Box::pin(async { Ok(()) })
    }
    fn broadcast<'a>(
        &'a self,
        _: &'a HookEvent,
        _: &'a HookResponse,
    ) -> BoxFut<'a, Result<(), DispatchError>> {
        Box::pin(async { Ok(()) })
    }
}

impl Webhooks for Fixture {
    fn blocking<'a>(
        &'a self,
        event: &'a HookEvent,
        _: Instant,
    ) -> BoxFut<'a, Result<Option<HookResponse>, DispatchError>> {
        Box::pin(async move {
            Ok((event.event_type == HookEventType::SessionEnd
                && self.block_end.load(Ordering::Relaxed))
            .then(|| HookResponse {
                decision: HookDecision::Block,
                reason: Some("fixture blocked SessionEnd".into()),
                ..Default::default()
            }))
        })
    }
    fn dispatch<'a>(
        &'a self,
        _: &'a HookEvent,
        _: &'a HookResponse,
    ) -> BoxFut<'a, Result<(), DispatchError>> {
        Box::pin(async { Ok(()) })
    }
    fn close(&self, _: Duration) -> BoxFut<'_, Result<(), DispatchError>> {
        Box::pin(async { Ok(()) })
    }
}

pub(crate) struct Release;

impl AdmissionRelease for Release {
    fn release(&mut self) {}
}

async fn seed(pool: &Pool) -> anyhow::Result<()> {
    let user = Uuid::from_u128(206);
    let client = pool.get().await?;
    client
        .execute(
            "INSERT INTO users (id, email, name, password_hash)
         VALUES ($1, 'dispatch@example.invalid', 'Fixture', 'unused')",
            &[&user],
        )
        .await?;
    client
        .execute(
            "INSERT INTO machines (id, owner_user_id) VALUES ($1, $3), ($2, $3)",
            &[&HUB, &FOREIGN, &user],
        )
        .await?;
    client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1, 'dispatch-fixture')",
            &[&PROJECT],
        )
        .await?;
    for (id, machine) in [(LOCAL_SESSION, HUB), (FOREIGN_SESSION, FOREIGN)] {
        client
            .execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status)
             VALUES ($1, $2, $3, 'claude', $4, 'active')",
                &[&id, &id.to_string(), &machine, &PROJECT],
            )
            .await?;
    }
    Ok(())
}

fn event(session: Uuid) -> HookEvent {
    HookEvent {
        event_type: HookEventType::BeforeAgent,
        session_id: session.to_string(),
        source: SessionSource::Claude,
        timestamp: OffsetDateTime::UNIX_EPOCH,
        machine_id: Some(HUB.to_string()),
        project_id: Some(PROJECT.to_string()),
        user_id: None,
        task_id: None,
        workflow_id: None,
        cwd: None,
        data: Default::default(),
        metadata: [("_platform_session_id".into(), json!(session))]
            .into_iter()
            .collect(),
        lifecycle: Default::default(),
    }
}

async fn deliver(
    composition: &HookDispatchComposition<'_>,
    manager: &mut HookManager,
    session: Uuid,
) -> Result<HookResponse, DispatchError> {
    deliver_event(composition, manager, &mut event(session)).await
}

async fn deliver_event(
    composition: &HookDispatchComposition<'_>,
    manager: &mut HookManager,
    event: &mut HookEvent,
) -> Result<HookResponse, DispatchError> {
    composition
        .dispatch(
            manager,
            AdmittedDelivery {
                event,
                receipt_delivery_id: None,
                scope: EpochScope::Local,
                caller: Some(HookCallerScope::Project {
                    caller_project: PROJECT,
                    admitted_project: Some(PROJECT),
                }),
                received_at: OffsetDateTime::UNIX_EPOCH,
                deadline: Instant::now() + Duration::from_secs(5),
                admission: &mut Release,
            },
        )
        .await
}

fn database() -> anyhow::Result<RunDatabase> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|key| std::env::var(key).ok(), None)?;
    anyhow::ensure!(
        guard.mode == GuardMode::TestHub,
        "use the isolated test hub"
    );
    let identity = schema_identity();
    Ok(start_migrated_run_database(
        &guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |url| {
            let mut client = connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut client, "public")?.apply()?;
            Ok(())
        },
    )?)
}

#[test]
fn dormant_hook_dispatch_runs_the_admitted_session_and_refuses_the_foreign_row()
-> anyhow::Result<()> {
    let database = database()?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Arc::new(Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-dormant-dispatch-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?);
            seed(&pool).await?;
            let fixture = Arc::new(Fixture::default());
            let driver = NativeRuleDriver::new(
                HubRuleSource::new(Arc::clone(&pool)),
                OwnedHubDriverStore::new(Arc::clone(&pool), HUB),
                hook_definition_reads(Arc::clone(&pool)),
                fixture.clone(),
            );
            let status: StatusSink = Arc::new(|_| {});
            let rows = HookRows::new(&pool, &status, None, HUB);
            let coordinator = SessionCoordinator::default();
            let (_worker_tx, worker_rx) = tokio::sync::watch::channel(None);
            let worker: WorkerOps = WorkerOps::new(worker_rx);
            let composition = HookDispatchComposition {
                mcp_registry: None,
                pool: &pool,
                rows: &rows,
                coordinator: &coordinator,
                hub_machine: HUB,
                project: PassProject::Project(PROJECT),
                worker: &worker,
                remaining_preparation: fixture.as_ref(),
                receipt_inbox: None,
                terminal: fixture.as_ref(),
                refs: None,
                project_reads: fixture.as_ref(),
                health: fixture.as_ref(),
                transcript: &UnboundCompactionReader,
                deferred: &UnboundDeferredMaterialization,
                handlers: fixture.as_ref(),
                rules: &driver,
                observers: fixture.as_ref(),
                webhooks: fixture.as_ref(),
            };
            let mut manager = HookManager::default();
            let admitted = deliver(&composition, &mut manager, LOCAL_SESSION).await;
            assert_eq!(
                admitted.map(|response| (response.decision, response.reason)),
                Ok((HookDecision::Allow, Some("handled fixture delivery".into())))
            );
            let foreign = deliver(&composition, &mut manager, FOREIGN_SESSION).await;
            assert!(matches!(foreign, Err(DispatchError::CallerScopeRefused)));
            assert_eq!(
                *fixture.seen.lock().unwrap(),
                [
                    Seen::Rule(Some(LOCAL_SESSION), PassProject::Project(PROJECT)),
                    Seen::Handler(json!(LOCAL_SESSION))
                ]
            );
            let other_project = Uuid::new_v4();
            let other_session = Uuid::new_v4();
            {
                let client = pool.get().await?;
                client
                    .execute(
                        "UPDATE sessions SET seq_num = 908 WHERE id = $1",
                        &[&FOREIGN_SESSION],
                    )
                    .await?;
                client
                    .execute(
                        "INSERT INTO projects (id, name) VALUES ($1, 'outside-dispatch-fixture')",
                        &[&other_project],
                    )
                    .await?;
                client
                    .execute(
                        "INSERT INTO sessions
                         (id, external_id, machine_id, source, project_id, status, seq_num)
                         VALUES ($1, $2, $3, 'claude', $4, 'active', 908)",
                        &[
                            &other_session,
                            &other_session.to_string(),
                            &HUB,
                            &other_project,
                        ],
                    )
                    .await?;
            }
            let mut tool = event(LOCAL_SESSION);
            tool.event_type = HookEventType::BeforeTool;
            tool.data = serde_json::from_value(json!({
                "tool_name": "mcp__gobby__call_tool",
                "tool_input": {
                    "session_id": "outside-dispatch-fixture#908",
                    "arguments": {"session_id": "#908"}
                }
            }))?;
            let response = deliver_event(&composition, &mut manager, &mut tool).await?;
            assert_eq!(
                tool.data["tool_input"]["arguments"]["session_id"],
                json!(FOREIGN_SESSION)
            );
            assert_eq!(response.decision, HookDecision::Block);
            assert!(response.reason.as_deref().is_some_and(|reason| {
                reason.starts_with(
                    "session_id 'outside-dispatch-fixture#908' does not name this session",
                )
            }));
            assert_eq!(fixture.seen.lock().unwrap().len(), 2);

            let mut tool = event(LOCAL_SESSION);
            tool.event_type = HookEventType::BeforeTool;
            tool.data = serde_json::from_value(json!({
                "tool_name": "mcp__gobby__call_tool",
                "tool_input": {
                    "session_id": LOCAL_SESSION,
                    "arguments": {"session_id": "outside-dispatch-fixture#908"}
                }
            }))?;
            let response = deliver_event(&composition, &mut manager, &mut tool).await?;
            assert_eq!(response.decision, HookDecision::Allow);
            assert_eq!(
                tool.data["tool_input"]["arguments"]["session_id"],
                json!(other_session)
            );
            Ok(())
        })
}

#[test]
fn dormant_after_tool_handoff_calls_the_terminal_owner_once() -> anyhow::Result<()> {
    let database = database()?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            const ATTEMPT: &str = "d43bb416b6114c77a2af491b217b0c349";
            let pool = Arc::new(Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-dormant-handoff-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?);
            let authority = Arc::new(PostgresEpochAuthority::new(Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-dormant-handoff-authority-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?));
            seed(&pool).await?;
            let status: StatusSink = Arc::new(|_| {});
            let rows = HookRows::new(&pool, &status, None, HUB);
            let coordinator = SessionCoordinator::default();
            let (_worker_tx, worker_rx) = tokio::sync::watch::channel(None);
            let worker = WorkerOps::new(worker_rx);
            let cases = [
                (
                    "compiled default",
                    OWNERSHIP_DEFAULT,
                    true,
                    Some((LOCAL_SESSION, ATTEMPT)),
                    LOCAL_SESSION,
                    SupervisorMode::Observer,
                    false,
                ),
                (
                    "compare",
                    RouteBackend::Compare,
                    true,
                    Some((LOCAL_SESSION, ATTEMPT)),
                    LOCAL_SESSION,
                    SupervisorMode::Observer,
                    false,
                ),
                (
                    "missing route",
                    RouteBackend::Native,
                    false,
                    Some((LOCAL_SESSION, ATTEMPT)),
                    LOCAL_SESSION,
                    SupervisorMode::Owner,
                    false,
                ),
                (
                    "unrelated result",
                    RouteBackend::Native,
                    true,
                    None,
                    LOCAL_SESSION,
                    SupervisorMode::Owner,
                    false,
                ),
                (
                    "foreign delivery",
                    RouteBackend::Native,
                    true,
                    Some((LOCAL_SESSION, ATTEMPT)),
                    FOREIGN_SESSION,
                    SupervisorMode::Owner,
                    false,
                ),
                (
                    "completion for a different session",
                    RouteBackend::Native,
                    true,
                    Some((FOREIGN_SESSION, ATTEMPT)),
                    LOCAL_SESSION,
                    SupervisorMode::Owner,
                    false,
                ),
                (
                    "eligible owner",
                    RouteBackend::Native,
                    true,
                    Some((LOCAL_SESSION, ATTEMPT)),
                    LOCAL_SESSION,
                    SupervisorMode::Owner,
                    true,
                ),
            ];
            for (case, backend, configure_route, eligible_attempt, session, mode, expect_request) in
                cases
            {
                let terminals = RouteLatch::new(backend, WsRoutes::Registered)?;
                assert_eq!(terminals.mode(), mode, "{case}");
                let options = HostOptions::default();
                let family = TerminalFamily::new(&terminals, options.clone(), authority.clone());
                let family = if configure_route {
                    family.with_write_route(
                        &options,
                        Arc::clone(&pool),
                        TokenSlot::default(),
                        HUB,
                        Arc::new(NativeWrite::new(options.clone())),
                    )
                } else {
                    family
                };
                let route = family.route();
                assert_eq!(
                    route.is_some(),
                    configure_route && mode == SupervisorMode::Owner,
                    "{case}"
                );
                let fixture = Arc::new(Fixture {
                    handoff: Some(HandoffFixture {
                        terminals,
                        route,
                        eligible_attempt,
                        requested: Mutex::default(),
                    }),
                    ..Default::default()
                });
                let driver = NativeRuleDriver::new(
                    HubRuleSource::new(Arc::clone(&pool)),
                    OwnedHubDriverStore::new(Arc::clone(&pool), HUB),
                    hook_definition_reads(Arc::clone(&pool)),
                    fixture.clone(),
                );
                let composition = HookDispatchComposition {
                    mcp_registry: None,
                    pool: &pool,
                    rows: &rows,
                    coordinator: &coordinator,
                    hub_machine: HUB,
                    project: PassProject::Project(PROJECT),
                    worker: &worker,
                    remaining_preparation: fixture.as_ref(),
                    receipt_inbox: None,
                    terminal: fixture.as_ref(),
                    refs: None,
                    project_reads: fixture.as_ref(),
                    health: fixture.as_ref(),
                    transcript: &UnboundCompactionReader,
                    deferred: &UnboundDeferredMaterialization,
                    handlers: fixture.as_ref(),
                    rules: &driver,
                    observers: fixture.as_ref(),
                    webhooks: fixture.as_ref(),
                };
                let mut manager = HookManager::default();
                let mut tool = event(session);
                tool.event_type = HookEventType::AfterTool;
                let delivered = deliver_event(&composition, &mut manager, &mut tool).await;
                if session == FOREIGN_SESSION {
                    assert!(
                        matches!(delivered, Err(DispatchError::CallerScopeRefused)),
                        "{case}"
                    );
                } else {
                    let response = delivered?;
                    assert_eq!(response.decision, HookDecision::Allow, "{case}");
                    assert_eq!(response.reason.as_deref(), Some("handled fixture delivery"));
                    assert_eq!(
                        *fixture.seen.lock().unwrap(),
                        [
                            Seen::Rule(Some(LOCAL_SESSION), PassProject::Project(PROJECT)),
                            Seen::Handler(json!(LOCAL_SESSION))
                        ],
                        "{case}"
                    );
                }
                let requested = fixture.handoff.as_ref().unwrap().requested.lock().unwrap();
                if expect_request {
                    assert_eq!(
                        *requested,
                        [HandoffDeliveryRequest {
                            session_id: LOCAL_SESSION,
                            attempt_id: ATTEMPT
                        }],
                        "{case}"
                    );
                } else {
                    assert!(requested.is_empty(), "{case}: {requested:?}");
                }
            }
            Ok(())
        })
}

#[test]
fn dormant_initialization_reregisters_only_the_local_live_transcript() -> anyhow::Result<()> {
    let database = database()?;
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Arc::new(Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-transcript-registration-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?);
            seed(&pool).await?;
            let client = pool.get().await?;
            for (id, status) in [(LOCAL_SESSION, "paused"), (FOREIGN_SESSION, "active")] {
                let path = root.join(format!("{id}.jsonl"));
                std::fs::File::create(&path)?;
                let path = path.to_str().expect("UTF-8 fixture transcript path");
                client
                    .execute(
                        "UPDATE sessions SET transcript_path = $2, status = $3 WHERE id = $1",
                        &[&id, &path, &status],
                    )
                    .await?;
            }
            drop(client);
            let processor = test_processor(root, HUB, vec![LOCAL_SESSION, FOREIGN_SESSION]);
            let fixture = Arc::new(Fixture::default());
            let driver = NativeRuleDriver::new(
                HubRuleSource::new(Arc::clone(&pool)),
                OwnedHubDriverStore::new(Arc::clone(&pool), HUB),
                hook_definition_reads(Arc::clone(&pool)),
                fixture.clone(),
            );
            let status: StatusSink = Arc::new(|_| {});
            let rows = HookRows::new(&pool, &status, None, HUB);
            let coordinator = SessionCoordinator::default();
            let (_worker_tx, worker_rx) = tokio::sync::watch::channel(None);
            let worker = WorkerOps::new(worker_rx);
            let composition = HookDispatchComposition {
                mcp_registry: None,
                pool: &pool,
                rows: &rows,
                coordinator: &coordinator,
                hub_machine: HUB,
                project: PassProject::Project(PROJECT),
                worker: &worker,
                remaining_preparation: fixture.as_ref(),
                receipt_inbox: None,
                terminal: fixture.as_ref(),
                refs: None,
                project_reads: fixture.as_ref(),
                health: fixture.as_ref(),
                transcript: &UnboundCompactionReader,
                deferred: &UnboundDeferredMaterialization,
                handlers: fixture.as_ref(),
                rules: &driver,
                observers: fixture.as_ref(),
                webhooks: fixture.as_ref(),
            };

            assert_eq!(composition.initialize(None).await, 0);
            assert!(processor.state(LOCAL_SESSION).is_none());
            let registered = composition.initialize(Some(&processor)).await;
            assert!(processor.state(FOREIGN_SESSION).is_none());
            assert!(
                processor.state(LOCAL_SESSION).is_some(),
                "dormant initialization must register the local paused session's transcript"
            );
            assert_eq!(registered, 1);
            Ok(())
        })
}

#[test]
fn dormant_dispatch_tears_down_processor_only_on_allowed_session_end() -> anyhow::Result<()> {
    let database = database()?;
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    let transcript = root.join(format!("{LOCAL_SESSION}.jsonl"));
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Arc::new(Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-session-end-processor-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?);
            seed(&pool).await?;
            let processor = test_processor(root, HUB, vec![LOCAL_SESSION]);
            processor
                .register(LOCAL_SESSION, &transcript, "claude")
                .await?;
            assert!(processor.state(LOCAL_SESSION).is_some());
            let fixture = Arc::new(Fixture {
                end_processor: Some(processor),
                block_end: AtomicBool::new(true),
                ..Default::default()
            });
            let driver = NativeRuleDriver::new(
                HubRuleSource::new(Arc::clone(&pool)),
                OwnedHubDriverStore::new(Arc::clone(&pool), HUB),
                hook_definition_reads(Arc::clone(&pool)),
                fixture.clone(),
            );
            let status: StatusSink = Arc::new(|_| {});
            let rows = HookRows::new(&pool, &status, None, HUB);
            let coordinator = SessionCoordinator::default();
            let (_worker_tx, worker_rx) = tokio::sync::watch::channel(None);
            let worker: WorkerOps = WorkerOps::new(worker_rx);
            let composition = HookDispatchComposition {
                mcp_registry: None,
                pool: &pool,
                rows: &rows,
                coordinator: &coordinator,
                hub_machine: HUB,
                project: PassProject::Project(PROJECT),
                worker: &worker,
                remaining_preparation: fixture.as_ref(),
                receipt_inbox: None,
                terminal: fixture.as_ref(),
                refs: None,
                project_reads: fixture.as_ref(),
                health: fixture.as_ref(),
                transcript: &UnboundCompactionReader,
                deferred: &UnboundDeferredMaterialization,
                handlers: fixture.as_ref(),
                rules: &driver,
                observers: fixture.as_ref(),
                webhooks: fixture.as_ref(),
            };
            let processor = fixture.end_processor.as_ref().unwrap();
            let mut end = event(LOCAL_SESSION);
            end.event_type = HookEventType::SessionEnd;
            let handler = Seen::Handler(json!(LOCAL_SESSION));
            let mut blocked_event = end.clone();
            let blocked = deliver_event(
                &composition,
                &mut HookManager::default(),
                &mut blocked_event,
            )
            .await?;
            assert_eq!(blocked.decision, HookDecision::Block);
            assert_eq!(
                blocked.reason.as_deref(),
                Some("fixture blocked SessionEnd")
            );
            assert!(processor.state(LOCAL_SESSION).is_some());
            assert!(!fixture.seen.lock().unwrap().contains(&handler));

            fixture.block_end.store(false, Ordering::Relaxed);
            let allowed =
                deliver_event(&composition, &mut HookManager::default(), &mut end).await?;
            assert_eq!(allowed.decision, HookDecision::Allow);
            assert!(fixture.seen.lock().unwrap().contains(&handler));
            assert!(
                processor.state(LOCAL_SESSION).is_none(),
                "allowed SessionEnd should unregister the processor"
            );
            Ok(())
        })
}

async fn seed_receipt(
    pool: &Pool,
    inbox: &Path,
    session: Uuid,
    ack_generation: i32,
    payload: serde_json::Value,
) -> anyhow::Result<Uuid> {
    let receipt = Uuid::new_v4();
    let carrier = receipt.to_string();
    pool.get()
        .await?
        .execute(
            "INSERT INTO hook_receipt_effects
                 (receipt_id, original_envelope_id, current_envelope_id,
                  session_id, delivery_generation, state, staged_payload)
             VALUES ($1, $2, $2, $3, 2, 'prepared', $4)",
            &[&receipt, &carrier, &session, &payload],
        )
        .await?;
    let ack = json!({
        "schema_version": 1,
        "kind": "delivery-receipt",
        "enqueued_at": "2026-01-01T00:00:00Z",
        "receipt_id": receipt,
        "original_envelope_id": carrier,
        "delivery_generation": ack_generation
    });
    std::fs::write(
        inbox.join(format!("{carrier}.json")),
        serde_json::to_vec(&ack)?,
    )?;
    Ok(receipt)
}

async fn receipt_state(pool: &Pool, receipt: Uuid) -> anyhow::Result<(String, String)> {
    let row = pool
        .get()
        .await?
        .query_one(
            "SELECT state, transition_at::text FROM hook_receipt_effects WHERE receipt_id = $1",
            &[&receipt],
        )
        .await?;
    Ok((row.try_get(0)?, row.try_get(1)?))
}

#[test]
fn dormant_dispatch_settles_admitted_receipts_before_rules() -> anyhow::Result<()> {
    let database = database()?;
    let inbox = tempfile::tempdir()?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Arc::new(Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-receipt-settlement-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?);
            seed(&pool).await?;
            let message = Uuid::new_v4();
            let unacknowledged = Uuid::new_v4();
            let foreign_message = Uuid::new_v4();
            let already_delivered = Uuid::new_v4();
            pool.transaction(None, async |tx| {
                tx.execute(
                    "INSERT INTO inter_session_messages
                         (id, from_session, to_session, content, priority, sent_at, message_type,
                          delivered_at)
                     VALUES
                         ($1, $5, $6, 'fixture message', 'normal', now(), 'message', NULL),
                         ($2, $5, $6, 'unacknowledged', 'normal', now(), 'message', NULL),
                         ($3, $6, $5, 'foreign recipient', 'normal', now(), 'message', NULL),
                         ($4, $5, $6, 'already delivered', 'normal', now(), 'message',
                          TIMESTAMPTZ '2026-01-01 00:00:00+00')",
                    &[
                        &message,
                        &unacknowledged,
                        &foreign_message,
                        &already_delivered,
                        &FOREIGN_SESSION,
                        &LOCAL_SESSION,
                    ],
                )
                .await?;
                Ok::<_, anyhow::Error>(())
            })
            .await?;
            let exact = seed_receipt(
                &pool,
                inbox.path(),
                LOCAL_SESSION,
                2,
                json!({
                    "session_variables": {(RECEIPT_VARIABLE): "committed"},
                    "pending_message_ids": [message],
                    "pending_message_session_id": LOCAL_SESSION
                }),
            )
            .await?;
            let exact_carrier = inbox.path().join(format!("{exact}.json"));
            let exact_ack = std::fs::read(&exact_carrier)?;
            let stale = seed_receipt(
                &pool,
                inbox.path(),
                LOCAL_SESSION,
                1,
                json!({"session_variables": {"fixture_stale_receipt": true}}),
            )
            .await?;
            let foreign = seed_receipt(
                &pool,
                inbox.path(),
                FOREIGN_SESSION,
                2,
                json!({"session_variables": {"fixture_foreign_receipt": true}}),
            )
            .await?;
            let cross_session = seed_receipt(
                &pool,
                inbox.path(),
                LOCAL_SESSION,
                2,
                json!({
                    "session_id": FOREIGN_SESSION,
                    "session_variables": {"fixture_cross_session_receipt": true}
                }),
            )
            .await?;
            let cross_startup = seed_receipt(
                &pool,
                inbox.path(),
                LOCAL_SESSION,
                2,
                json!({
                    "session_variables": {"fixture_partial_receipt": true},
                    "startup_context": {
                        "session_id": FOREIGN_SESSION,
                        "generation": 1,
                        "owner_token": "fixture-owner"
                    }
                }),
            )
            .await?;
            let mixed = seed_receipt(
                &pool,
                inbox.path(),
                LOCAL_SESSION,
                2,
                json!({
                    "session_variables": {"fixture_mixed_receipt": true},
                    "pending_message_ids": [Uuid::new_v4()],
                    "pending_message_session_id": LOCAL_SESSION
                }),
            )
            .await?;
            let partial = seed_receipt(
                &pool,
                inbox.path(),
                LOCAL_SESSION,
                2,
                json!({
                    "session_variables": {"fixture_partial_message_receipt": true},
                    "pending_message_ids": [unacknowledged, foreign_message],
                    "pending_message_session_id": LOCAL_SESSION
                }),
            )
            .await?;
            let malformed = seed_receipt(
                &pool,
                inbox.path(),
                LOCAL_SESSION,
                2,
                json!({
                    "session_variables": {"fixture_malformed_message_receipt": true},
                    "pending_message_ids": [unacknowledged, "not-a-uuid"],
                    "pending_message_session_id": LOCAL_SESSION
                }),
            )
            .await?;
            let prior = seed_receipt(
                &pool,
                inbox.path(),
                LOCAL_SESSION,
                2,
                json!({
                    "pending_message_ids": [already_delivered],
                    "pending_message_session_id": LOCAL_SESSION
                }),
            )
            .await?;

            let fixture = Arc::new(Fixture::default());
            let driver = NativeRuleDriver::new(
                HubRuleSource::new(Arc::clone(&pool)),
                OwnedHubDriverStore::new(Arc::clone(&pool), HUB),
                hook_definition_reads(Arc::clone(&pool)),
                fixture.clone(),
            );
            let status: StatusSink = Arc::new(|_| {});
            let rows = HookRows::new(&pool, &status, None, HUB);
            let coordinator = SessionCoordinator::default();
            let (_worker_tx, worker_rx) = tokio::sync::watch::channel(None);
            let worker = WorkerOps::new(worker_rx);
            let composition = HookDispatchComposition {
                mcp_registry: None,
                pool: &pool,
                rows: &rows,
                coordinator: &coordinator,
                hub_machine: HUB,
                project: PassProject::Project(PROJECT),
                worker: &worker,
                remaining_preparation: fixture.as_ref(),
                receipt_inbox: Some(inbox.path()),
                terminal: fixture.as_ref(),
                refs: None,
                project_reads: fixture.as_ref(),
                health: fixture.as_ref(),
                transcript: &UnboundCompactionReader,
                deferred: &UnboundDeferredMaterialization,
                handlers: fixture.as_ref(),
                rules: &driver,
                observers: fixture.as_ref(),
                webhooks: fixture.as_ref(),
            };
            let mut manager = HookManager::default();
            let mut tool = event(LOCAL_SESSION);
            tool.event_type = HookEventType::BeforeTool;
            tool.data.insert("tool_name".into(), json!("Read"));
            let response = deliver_event(&composition, &mut manager, &mut tool).await?;
            assert_eq!(response.decision, HookDecision::Allow);
            let committed = receipt_state(&pool, exact).await?;
            assert_eq!(
                committed.0, "acknowledged",
                "the admitted receipt must settle its message and sibling variable"
            );
            assert!(
                fixture
                    .seen
                    .lock()
                    .unwrap()
                    .contains(&Seen::ReceiptVariable(Some(json!("committed"))))
            );
            assert_eq!(receipt_state(&pool, prior).await?.0, "acknowledged");
            for receipt in [
                stale,
                foreign,
                cross_session,
                cross_startup,
                mixed,
                partial,
                malformed,
            ] {
                assert_eq!(receipt_state(&pool, receipt).await?.0, "prepared");
            }
            let client = pool.get().await?;
            let message_marks = client
                .query_one(
                    "SELECT
                         EXISTS (SELECT 1 FROM inter_session_messages
                                 WHERE id = $1 AND delivered_at IS NOT NULL),
                         EXISTS (SELECT 1 FROM inter_session_messages
                                 WHERE id = $2 AND delivered_at = TIMESTAMPTZ '2026-01-01 00:00:00+00'),
                         NOT EXISTS (SELECT 1 FROM inter_session_messages
                                     WHERE id IN ($3, $4) AND delivered_at IS NOT NULL)",
                    &[&message, &already_delivered, &unacknowledged, &foreign_message],
                )
                .await?;
            assert!(
                message_marks.try_get::<_, bool>(0)?,
                "the represented message should settle with its receipt"
            );
            assert!(
                message_marks.try_get::<_, bool>(1)?,
                "an earlier delivery timestamp should be preserved"
            );
            assert!(
                message_marks.try_get::<_, bool>(2)?,
                "neither message in a refused receipt should be acknowledged"
            );
            let no_refused_effects: bool = client
                .query_one(
                    "SELECT NOT EXISTS (
                         SELECT 1 FROM session_variables
                         WHERE session_id IN ($1, $2)
                           AND variables ?| ARRAY[
                               'fixture_stale_receipt', 'fixture_foreign_receipt',
                               'fixture_cross_session_receipt', 'fixture_partial_receipt',
                               'fixture_mixed_receipt', 'fixture_partial_message_receipt',
                               'fixture_malformed_message_receipt'
                           ])",
                    &[&LOCAL_SESSION, &FOREIGN_SESSION],
                )
                .await?
                .try_get(0)?;
            assert!(no_refused_effects);
            drop(client);

            std::fs::write(exact_carrier, exact_ack)?;
            let mut repeated = event(LOCAL_SESSION);
            repeated.event_type = HookEventType::BeforeTool;
            repeated.data.insert("tool_name".into(), json!("Read"));
            assert_eq!(
                deliver_event(&composition, &mut manager, &mut repeated)
                    .await?
                    .decision,
                HookDecision::Allow
            );
            assert_eq!(receipt_state(&pool, exact).await?, committed);

            let key = "enforce_pending_step_transition_notice";
            let delivered_id = Uuid::from_u128(901);
            let later_id = Uuid::from_u128(902);
            let delivered = json!({"id": delivered_id, "text": "Fixture transition"});
            let later = json!({"id": later_id, "text": "Fixture transition"});
            let client = pool.get().await?;
            assert_eq!(
                client
                    .execute(
                        "UPDATE session_variables SET variables = variables || $2::jsonb
                         WHERE session_id = $1",
                        &[&LOCAL_SESSION, &json!({(key): [delivered]})],
                    )
                    .await?,
                1
            );
            let notice_receipt = seed_receipt(
                &pool,
                inbox.path(),
                LOCAL_SESSION,
                2,
                json!({
                    "session_id": LOCAL_SESSION,
                    "step_transition_notice_ids": [delivered_id],
                }),
            )
            .await?;
            let carrier = inbox.path().join(format!("{notice_receipt}.json"));
            let ack = std::fs::read(&carrier)?;
            assert_eq!(
                client
                    .execute(
                        "UPDATE session_variables
                         SET variables = jsonb_set(variables, ARRAY[$2::text],
                                                   (variables -> $2::text) || $3::jsonb)
                         WHERE session_id = $1",
                        &[&LOCAL_SESSION, &key, &json!([later])],
                    )
                    .await?,
                1
            );
            drop(client);

            for _ in 0..2 {
                std::fs::write(&carrier, &ack)?;
                let mut tool = event(LOCAL_SESSION);
                tool.event_type = HookEventType::BeforeTool;
                tool.data.insert("tool_name".into(), json!("Read"));
                let response = deliver_event(&composition, &mut manager, &mut tool).await?;
                assert_eq!(response.decision, HookDecision::Allow);
                assert_eq!(
                    receipt_state(&pool, notice_receipt).await?.0,
                    "acknowledged"
                );
                let stored: serde_json::Value = pool
                    .get()
                    .await?
                    .query_one(
                        "SELECT variables -> $2::text FROM session_variables WHERE session_id = $1",
                        &[&LOCAL_SESSION, &key],
                    )
                    .await?
                    .try_get(0)?;
                assert_eq!(stored, json!([later]));
            }
            Ok(())
        })
}
