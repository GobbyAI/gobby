use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use gobby_core::{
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
use gobby_sessions::{hook_rows::HookRows, mutate::StatusSink};
use gobby_test_support::{
    database::start_migrated_run_database,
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
use crate::{hook_definition_reads::hook_definition_reads, lifecycle::worker_ops::WorkerOps};

const HUB: Uuid = Uuid::from_u128(201);
const FOREIGN: Uuid = Uuid::from_u128(202);
const PROJECT: Uuid = Uuid::from_u128(203);
const LOCAL_SESSION: Uuid = Uuid::from_u128(204);
const FOREIGN_SESSION: Uuid = Uuid::from_u128(205);

#[derive(Debug, PartialEq)]
enum Seen {
    Rule(Option<Uuid>, PassProject),
    Handler(serde_json::Value),
}

#[derive(Default)]
struct Fixture(Mutex<Vec<Seen>>);

impl DriverLifecycle for Fixture {
    fn run<'a>(
        &'a self,
        context: LifecycleContext<'a>,
        pass: &'a mut dyn PassRunner,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        Box::pin(async move {
            self.0
                .lock()
                .unwrap()
                .push(Seen::Rule(context.session_id, context.project));
            let decision = pass
                .evaluate(
                    &[RuleTriggerEvent::BeforeAgent],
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
        event == HookEventType::BeforeAgent
    }

    fn handle_session_start<'a>(
        &'a self,
        _: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<HookResponse, HandlerError>> {
        panic!("dispatch selected the start handler")
    }

    fn handle_session_end<'a>(
        &'a self,
        _: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<HookResponse, HandlerError>> {
        panic!("dispatch selected the end handler")
    }

    fn handle_event<'a>(
        &'a self,
        event: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<HookResponse, HandlerError>> {
        Box::pin(async move {
            self.0.lock().unwrap().push(Seen::Handler(
                event.metadata["_platform_session_id"].clone(),
            ));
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
        panic!("project is admitted")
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
        panic!("this is not a terminal delivery")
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
        _: &'a HookEvent,
        _: Instant,
    ) -> BoxFut<'a, Result<Option<HookResponse>, DispatchError>> {
        Box::pin(async { Ok(None) })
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

struct Release;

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
    composition
        .dispatch(
            manager,
            AdmittedDelivery {
                event: &mut event(session),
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

#[test]
fn dormant_hook_dispatch_runs_the_admitted_session_and_refuses_the_foreign_row()
-> anyhow::Result<()> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|key| std::env::var(key).ok(), None)?;
    anyhow::ensure!(
        guard.mode == GuardMode::TestHub,
        "use the isolated test hub"
    );
    let identity = schema_identity();
    let database = start_migrated_run_database(
        &guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |url| {
            let mut client = connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut client, "public")?.apply()?;
            Ok(())
        },
    )?;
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
                pool: &pool,
                rows: &rows,
                coordinator: &coordinator,
                hub_machine: HUB,
                project: PassProject::Project(PROJECT),
                worker: &worker,
                remaining_preparation: fixture.as_ref(),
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
                *fixture.0.lock().unwrap(),
                [
                    Seen::Rule(Some(LOCAL_SESSION), PassProject::Project(PROJECT)),
                    Seen::Handler(json!(LOCAL_SESSION))
                ]
            );
            Ok(())
        })
}
