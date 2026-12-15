use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use gobby_core::{
    hook_ledger::EpochScope,
    postgres::connect_readwrite_without_grant,
    postgres_pool::{Pool, PoolSettings},
    route_family::BoxFut,
    schema::{SchemaRunner, schema_identity},
};
use gobby_ingress::{
    adapters::{Adapter, claude::ClaudeAdapter},
    envelope::AdapterDelivery,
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
    event::{ContextPart, HookDecision, HookEvent, HookEventType, HookResponse},
    seams::{CheckoutReads, LocalCheckout, memory::ScriptedCheckout},
};
use serde_json::{Value, json};
use time::OffsetDateTime;
use uuid::Uuid;

use super::HookDispatchComposition;
use crate::{hook_definition_reads::hook_definition_reads, lifecycle::worker_ops::WorkerOps};

const HUB: Uuid = Uuid::from_u128(301);
const FOREIGN_MACHINE: Uuid = Uuid::from_u128(302);
const PROJECT: Uuid = Uuid::from_u128(303);
const LOCAL_SESSION: Uuid = Uuid::from_u128(304);
const FOREIGN_SESSION: Uuid = Uuid::from_u128(305);
const FOREIGN_EXTERNAL: &str = "4f2b1c0d-9e8f-4a7b-8c6d-5e4f3a2b1c0d";

#[derive(Default)]
struct ReplayPorts {
    handlers: AtomicUsize,
    passes: AtomicUsize,
}

impl DriverLifecycle for ReplayPorts {
    fn run<'a>(
        &'a self,
        context: LifecycleContext<'a>,
        pass: &'a mut dyn PassRunner,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        Box::pin(async move {
            assert_eq!(context.session_id, Some(LOCAL_SESSION));
            assert_eq!(context.project, PassProject::Project(PROJECT));
            self.passes.fetch_add(1, Ordering::Relaxed);
            let outcome = pass
                .evaluate(
                    &[RuleTriggerEvent::BeforeTool],
                    &context.event.data,
                    context.variables,
                    &Default::default(),
                    PassMode::Full,
                )
                .await?;
            Ok(DriverOutcome {
                response: outcome.response,
                eager_changes: outcome.eager_changes,
                staged_effects: Default::default(),
                outcome: outcome.outcome,
                audit_records: Vec::new(),
                observed_claim_task_id: None,
            })
        })
    }
}

impl HookHandlers for ReplayPorts {
    fn has_handler(&self, kind: HookEventType) -> bool {
        kind == HookEventType::BeforeTool
    }

    fn handle_session_start<'a>(
        &'a self,
        _: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<HookResponse, HandlerError>> {
        panic!("the recorded delivery selects the tool handler")
    }

    fn handle_session_end<'a>(
        &'a self,
        _: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<HookResponse, HandlerError>> {
        panic!("the recorded delivery selects the tool handler")
    }

    fn handle_event<'a>(
        &'a self,
        _: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<HookResponse, HandlerError>> {
        self.handlers.fetch_add(1, Ordering::Relaxed);
        Box::pin(async { Ok(HookResponse::default()) })
    }
}

impl HealthMonitor for ReplayPorts {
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

impl ProjectReads for ReplayPorts {
    fn by_session_id<'a>(
        &'a self,
        _: &'a str,
    ) -> BoxFut<'a, Result<Option<ProjectSession>, DispatchError>> {
        panic!("the project is already admitted")
    }

    fn cached_session<'a>(
        &'a self,
        _: &'a HookEvent,
    ) -> BoxFut<'a, Result<Option<ProjectSession>, DispatchError>> {
        panic!("the project is already admitted")
    }

    fn active_session<'a>(
        &'a self,
        _: &'a HookEvent,
    ) -> BoxFut<'a, Result<Option<ProjectSession>, DispatchError>> {
        panic!("the project is already admitted")
    }

    fn recover_session<'a>(
        &'a self,
        _: &'a HookEvent,
    ) -> BoxFut<'a, Result<Option<ProjectSession>, DispatchError>> {
        panic!("the project is already admitted")
    }

    fn checkouts<'a>(
        &'a self,
        _: &'a str,
    ) -> BoxFut<'a, Result<Vec<ProjectCheckout>, DispatchError>> {
        panic!("the project is already admitted")
    }

    fn current_context(&self) -> BoxFut<'_, Result<Option<String>, DispatchError>> {
        panic!("the project is already admitted")
    }

    fn local_project<'a>(
        &'a self,
        _: Option<&'a str>,
    ) -> BoxFut<'a, Result<Option<String>, DispatchError>> {
        panic!("the project is already admitted")
    }
}

impl StartupRegistration for ReplayPorts {
    fn read_mark<'a>(
        &'a self,
        _: StartupKey<'a>,
    ) -> BoxFut<'a, Result<Option<StartupMark>, DispatchError>> {
        panic!("the seeded session needs no registration")
    }

    fn register<'a>(
        &'a self,
        _: StartupKey<'a>,
        _: &'a HookEvent,
        _: Option<StartupMark>,
    ) -> BoxFut<'a, Result<BindingRow, DispatchError>> {
        panic!("the seeded session needs no registration")
    }

    fn delete_mark<'a>(&'a self, _: StartupKey<'a>) -> BoxFut<'a, Result<(), DispatchError>> {
        panic!("the seeded session needs no registration")
    }
}

impl PreparationOwner for ReplayPorts {
    fn select<'a>(
        &'a self,
        _: &'a HookEvent,
        _: EpochScope,
        _: Selection<'a>,
    ) -> BoxFut<'a, Result<SelectedSession, DispatchError>> {
        panic!("the scoped Sessions owner selects rows")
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

impl TerminalChecks for ReplayPorts {
    fn recorded_process_is_alive<'a>(&'a self, _: &'a BindingRow) -> BoxFut<'a, bool> {
        panic!("this is a tool delivery")
    }

    fn sender_belongs_to_seat<'a>(
        &'a self,
        _: &'a HookEvent,
        _: &'a BindingRow,
    ) -> BoxFut<'a, bool> {
        panic!("this is a tool delivery")
    }
}

impl ResponseObservers for ReplayPorts {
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

impl Webhooks for ReplayPorts {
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

async fn seed(pool: &Pool, row: &Value) -> Result<()> {
    let user = Uuid::from_u128(306);
    let external = row["payload"]["session_id"]
        .as_str()
        .context("recorded session")?;
    let client = pool.get().await?;
    client.execute(
        "INSERT INTO users (id, email, name, password_hash) VALUES ($1, 'replay@example.invalid', 'Replay', 'unused')",
        &[&user],
    ).await?;
    client
        .execute(
            "INSERT INTO machines (id, owner_user_id) VALUES ($1, $3), ($2, $3)",
            &[&HUB, &FOREIGN_MACHINE, &user],
        )
        .await?;
    client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1, 'recorded-hook')",
            &[&PROJECT],
        )
        .await?;
    // Seed the session state produced by the two recorded setup deliveries.
    for (id, machine, external) in [
        (LOCAL_SESSION, HUB, external),
        (FOREIGN_SESSION, FOREIGN_MACHINE, FOREIGN_EXTERNAL),
    ] {
        client.execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status) VALUES ($1, $2, $3, 'claude', $4, 'active')",
            &[&id, &external, &machine, &PROJECT],
        ).await?;
    }
    let mut body = row["rules"][0]
        .as_object()
        .context("recorded rule")?
        .clone();
    let name = body.remove("name").context("recorded rule name")?;
    let priority: i32 =
        serde_json::from_value(body.remove("priority").context("recorded rule priority")?)?;
    client.execute(
        "INSERT INTO rule_definitions (id, name, priority, definition_json, enabled, tags, project_id)
         VALUES ($1, $2, $3, $4, true, '[\"default\"]'::jsonb, $5)",
        &[&Uuid::from_u128(307), &name.as_str().context("rule name text")?, &priority, &Value::Object(body), &PROJECT],
    ).await?;
    Ok(())
}

fn normalized_event(
    row: &Value,
    mut payload: Value,
    session: Uuid,
    checkout_root: &Path,
) -> Result<HookEvent> {
    let root = checkout_root.to_str().context("UTF-8 temporary checkout")?;
    let transcript = payload["transcript_path"]
        .as_str()
        .context("recorded transcript path")?;
    payload["transcript_path"] = json!(transcript.replace("<project>", root));
    payload["cwd"] = json!(root);
    payload["machine_id"] = json!(HUB);
    let local = LocalCheckout::default();
    let mut backend = ScriptedCheckout::default();
    let mut checkout = CheckoutReads::new(EpochScope::Local, root, &local, &mut backend);
    let hook = row["hook_type"].as_str().context("recorded hook type")?;
    ClaudeAdapter::new(hook, EpochScope::Local, &mut checkout)
        .translate_to_hook_event(&AdapterDelivery {
            source: "claude",
            hook_type: hook,
            key: None,
            platform_session_id: Some(session.to_string()),
            enqueued_at: None,
            input_data: payload,
        })
        .map_err(|error| anyhow::anyhow!("normalize recorded Claude delivery: {error}"))?
        .context("the recorded hook translates to an event")
}

async fn dispatch(
    composition: &HookDispatchComposition<'_>,
    manager: &mut HookManager,
    event: &mut HookEvent,
) -> Result<HookResponse, DispatchError> {
    composition
        .dispatch(
            manager,
            AdmittedDelivery {
                event,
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
fn dormant_dispatch_replays_the_recorded_rule_block() -> Result<()> {
    let corpus: Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/contracts/pipeline/cases/edge.json"
    )))?;
    let row = corpus["cases"]
        .as_array()
        .context("pipeline cases")?
        .iter()
        .find(|row| row["id"] == "claude-rule-block-short-circuits-handler")
        .context("recorded rule-block case")?;
    assert_eq!(row["rules"].as_array().context("recorded rules")?.len(), 1);
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|key| std::env::var(key).ok(), None)?;
    anyhow::ensure!(
        guard.mode == GuardMode::TestHub,
        "use the isolated test hub"
    );
    let schema = schema_identity();
    let database = start_migrated_run_database(
        &guard,
        schema.runner_protocol_version,
        &schema.root_hash,
        |url| {
            let mut client = connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut client, "public")?.apply()?;
            Ok(())
        },
    )?;
    let checkout = tempfile::tempdir()?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Arc::new(Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-recorded-hook-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?);
            seed(&pool, row).await?;
            let fixture = Arc::new(ReplayPorts::default());
            let driver = NativeRuleDriver::new(
                HubRuleSource::new(Arc::clone(&pool)),
                OwnedHubDriverStore::new(Arc::clone(&pool), HUB),
                hook_definition_reads(Arc::clone(&pool)),
                fixture.clone(),
            );
            let status: StatusSink = Arc::new(|_| {});
            let rows = HookRows::new(&pool, &status, None, HUB);
            let coordinator = SessionCoordinator::default();
            let (_sender, receiver) = tokio::sync::watch::channel(None);
            let worker: WorkerOps = WorkerOps::new(receiver);
            let composition = HookDispatchComposition {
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
            let mut blocked =
                normalized_event(row, row["payload"].clone(), LOCAL_SESSION, checkout.path())?;
            let response = dispatch(&composition, &mut manager, &mut blocked).await?;
            assert_eq!(
                json!({"decision": response.decision.as_str(), "reason": response.reason}),
                row["expect"]["response"]
            );
            assert_eq!(fixture.passes.load(Ordering::Relaxed), 1);
            assert_eq!(fixture.handlers.load(Ordering::Relaxed), 0);

            let mut allowed_payload = row["payload"].clone();
            allowed_payload["tool_input"]["command"] = json!("pwd");
            allowed_payload["tool_use_id"] = json!("toolu_control_allow");
            let mut allowed =
                normalized_event(row, allowed_payload, LOCAL_SESSION, checkout.path())?;
            assert_eq!(
                dispatch(&composition, &mut manager, &mut allowed)
                    .await?
                    .decision,
                HookDecision::Allow
            );
            assert_eq!(fixture.passes.load(Ordering::Relaxed), 2);
            assert_eq!(fixture.handlers.load(Ordering::Relaxed), 1);

            let mut foreign_payload = row["payload"].clone();
            foreign_payload["session_id"] = json!(FOREIGN_EXTERNAL);
            foreign_payload["tool_use_id"] = json!("toolu_control_foreign");
            let mut foreign =
                normalized_event(row, foreign_payload, FOREIGN_SESSION, checkout.path())?;
            assert!(matches!(
                dispatch(&composition, &mut manager, &mut foreign).await,
                Err(DispatchError::CallerScopeRefused)
            ));
            assert_eq!(fixture.passes.load(Ordering::Relaxed), 2);
            assert_eq!(fixture.handlers.load(Ordering::Relaxed), 1);
            Ok(())
        })
}
