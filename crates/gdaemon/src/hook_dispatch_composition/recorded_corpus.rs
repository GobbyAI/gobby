mod active_owner_replay;
mod decision_parity;

use std::{
    collections::HashSet,
    fs::{self, OpenOptions},
    future::pending,
    io::{Cursor, Write},
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use gobby_core::{
    hook_ledger::EpochScope,
    mcp::{ToolFamily, ToolRegistry, ToolServer},
    postgres::connect_readwrite_without_grant,
    postgres_pool::{Pool, PoolSettings},
    project::GLOBAL_PROJECT_ID,
    route_family::BoxFut,
    schema::{SchemaRunner, schema_identity},
    write_fence::WriteFence,
};
use gobby_ingress::{
    adapters::{
        Adapter,
        agy::AgyAdapter,
        claude::ClaudeAdapter,
        grok::GrokAdapter,
        help_routing::{HelpRouting, SkillExpansion},
    },
    envelope::AdapterDelivery,
    pipeline::{
        DispatchError,
        compaction::{HookRoute, SessionTranscriptReader, UnboundCompactionReader},
        health::{HealthMonitor, HealthStatus},
        ordering::{AdmittedDelivery, HookCallerScope, HookManager, ResponseObservers, Webhooks},
        project::{ProjectCheckout, ProjectReads, ProjectSession},
        rules::{CapturedResult, DiscoveryResults, process_dispatch_results},
    },
    receipt_store::HubReceiptPreparation,
    seams::{HandlerError, HookHandlers, PendingContextError},
    sessions::{
        activation::{DeferredMaterialization, UnboundDeferredMaterialization},
        coordinator::{SessionCoordinator, StartupKey, StartupMark, StartupRegistration},
        lookup::{BindingRow, BoundSession, TerminalChecks},
        preparation::{PreparationEffect, PreparationOwner, SelectedSession, Selection},
    },
};
use gobby_sessions::{
    hook_rows::{HookExternalSession, HookRows, HookSessionPatch},
    mutate::StatusSink,
    transcripts::raw_read::TranscriptRoots,
};
use gobby_test_support::{
    database::start_migrated_run_database,
    hub_guard::{GuardMode, check_test_hub, database_url_for_tests},
};
use gobby_workflows::{
    definitions::RuleTriggerEvent,
    engine::{
        compiled::HubRuleSource,
        driver::{
            AdmissionRelease, DriverError, DriverInput, DriverOutcome, OutcomeCounts, PassProject,
            RuleDriver, SessionBinding,
        },
        lifecycle::{
            EnforcementDenial, EnforcementInput, NativeLifecycle, ProcessIdentity, ProxyContext,
            ProxyHooks, ProxyResult, StepVerdict, ToolEnforcement,
        },
        native_driver::{
            DriverLifecycle, LifecycleContext, NativeRuleDriver, OwnedHubDriverStore, PassMode,
            PassRunner,
        },
        observers::{ObservationKind, ObserverResult, Observers},
        pass::{CheckoutHelpers, DeferredProxyHook},
        tool_class::ToolClassPolicy,
    },
    event::{ContextPart, HookDecision, HookEvent, HookEventType, HookResponse, SessionSource},
    seams::{CheckoutReads, LocalCheckout, memory::ScriptedCheckout},
};
use serde_json::{Map, Value, json};
use time::OffsetDateTime;
use uuid::Uuid;

use super::{
    ComposedPreparationOwner, CoordinatedPreparation, DispatchPorts, GrokPendingOwner,
    HookDispatchComposition, HookPreparationOwner, HubRuns, ManagedResumeOwner,
};
use crate::{hook_definition_reads::hook_definition_reads, lifecycle::worker_ops::WorkerOps};

const HUB: Uuid = Uuid::from_u128(301);
/// The delivery deadline of a replay that asserts its outcome. A replay dispatches against
/// the isolated hub on a shared host, so the bound tolerates host load; the deadline
/// tests set their own.
const REPLAY_DEADLINE: Duration = Duration::from_secs(60);
const REPLAY_DEPLOYMENT: &str = "recorded-hook-replay";
const FOREIGN_MACHINE: Uuid = Uuid::from_u128(302);
const PROJECT: Uuid = Uuid::from_u128(303);
const LOCAL_SESSION: Uuid = Uuid::from_u128(304);
const FOREIGN_SESSION: Uuid = Uuid::from_u128(305);
const FOREIGN_EXTERNAL: &str = "4f2b1c0d-9e8f-4a7b-8c6d-5e4f3a2b1c0d";
const COMPACTION_CONTEXT: &str = "Context restored after the fresh compaction boundary.";
const GROK_STARTUP_CONTEXT: &str = "Startup context from the synthetic SessionStart.";

#[derive(Default)]
struct ReplayPorts {
    handlers: AtomicUsize,
    passes: AtomicUsize,
    trace_compaction: AtomicBool,
    stall_receipt_settlement: AtomicBool,
    captured_discovery: Mutex<Option<CapturedResult>>,
    known_suggestions: Mutex<HashSet<String>>,
    staged_suggestions: Mutex<Vec<(String, Vec<String>)>>,
    rule_error: Mutex<Option<DriverError>>,
    webhook_response: Mutex<Option<HookResponse>>,
    grok_compaction_rule_context: Mutex<Vec<ContextPart>>,
    steps: Mutex<Vec<ReplayStep>>,
}

#[derive(Debug, PartialEq, Eq)]
enum ReplayStep {
    ReceiptSettlement,
    Pass(HookEventType),
    RuleError(HookEventType, DriverError),
    LifecycleObservation(HookEventType, ObservationKind),
    BlockingWebhook(HookEventType),
    EventHandler(HookEventType),
    EndHandler(HookEventType),
    Broadcast(HookEventType),
    WebhookDispatch(HookDecision, Option<String>),
}

impl DriverLifecycle for ReplayPorts {
    fn run<'a>(
        &'a self,
        context: LifecycleContext<'a>,
        pass: &'a mut dyn PassRunner,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        Box::pin(async move {
            if context.event.source == SessionSource::Grok {
                let session = context
                    .session_id
                    .expect("the Grok replay has a bound session");
                assert_eq!(
                    context.event.metadata["_platform_session_id"],
                    json!(session)
                );
            } else {
                assert_eq!(context.session_id, Some(LOCAL_SESSION));
            }
            assert_eq!(context.project, PassProject::Project(PROJECT));
            self.passes.fetch_add(1, Ordering::Relaxed);
            let kind = context.event.event_type;
            if let Some(error) = self.rule_error.lock().unwrap().clone() {
                self.steps
                    .lock()
                    .unwrap()
                    .push(ReplayStep::RuleError(kind, error.clone()));
                return Err(error);
            }
            let triggers: &[RuleTriggerEvent] = match kind {
                HookEventType::BeforeTool => &[RuleTriggerEvent::BeforeTool],
                HookEventType::PreCompact => &[RuleTriggerEvent::PreCompact],
                HookEventType::SessionStart => &[RuleTriggerEvent::SessionStart],
                HookEventType::Stop => &[RuleTriggerEvent::TurnEnd, RuleTriggerEvent::Stop],
                HookEventType::SessionEnd => &[RuleTriggerEvent::SessionEnd],
                HookEventType::WorktreeCreate => &[RuleTriggerEvent::WorktreeCreate],
                HookEventType::AfterAgent => &[RuleTriggerEvent::AfterAgent],
                HookEventType::PostCompact => &[
                    RuleTriggerEvent::PostCompact,
                    RuleTriggerEvent::SessionStart,
                ],
                other => panic!("unexpected recorded event: {other:?}"),
            };
            let outcome = pass
                .evaluate(
                    triggers,
                    &context.event.data,
                    context.variables,
                    &Default::default(),
                    PassMode::Full,
                )
                .await?;
            if kind != HookEventType::BeforeTool
                || self.trace_compaction.load(Ordering::Relaxed)
                || self.webhook_response.lock().unwrap().is_some()
            {
                self.steps.lock().unwrap().push(ReplayStep::Pass(kind));
            }
            let mut response = outcome.response;
            if context
                .event
                .metadata
                .get("_synthetic_session_start")
                .and_then(Value::as_bool)
                == Some(true)
            {
                assert_eq!(kind, HookEventType::SessionStart);
                response.add_context([("startup".into(), GROK_STARTUP_CONTEXT.into())], false);
            }
            let captured = self.captured_discovery.lock().unwrap().take();
            if let Some(mut captured) = captured {
                let session = context.session_id.map(|id| id.to_string());
                let mut extra_context = Vec::new();
                if let Some(intercepted) = process_dispatch_results(
                    session.as_deref(),
                    std::slice::from_mut(&mut captured),
                    &mut extra_context,
                    self,
                )
                .expect("the fixture processes the captured discovery result")
                {
                    response = intercepted;
                } else {
                    response.add_context(extra_context, false);
                }
            }
            Ok(DriverOutcome {
                response,
                eager_changes: outcome.eager_changes,
                staged_effects: Default::default(),
                outcome: outcome.outcome,
                audit_records: Vec::new(),
                observed_claim_task_id: None,
            })
        })
    }
}

impl DiscoveryResults for ReplayPorts {
    fn format(&self, captured: &CapturedResult) -> Result<String, DispatchError> {
        Ok(captured.result.to_string())
    }

    fn suggested_names(&self, session_id: &str) -> Result<HashSet<String>, DispatchError> {
        assert_eq!(session_id, LOCAL_SESSION.to_string());
        Ok(self.known_suggestions.lock().unwrap().clone())
    }

    fn stage_suggested_names(
        &self,
        session_id: &str,
        names: &[String],
    ) -> Result<(), DispatchError> {
        self.staged_suggestions
            .lock()
            .unwrap()
            .push((session_id.to_owned(), names.to_vec()));
        Ok(())
    }
}

impl HookHandlers for ReplayPorts {
    fn has_handler(&self, kind: HookEventType) -> bool {
        matches!(
            kind,
            HookEventType::BeforeTool
                | HookEventType::BeforeAgent
                | HookEventType::Stop
                | HookEventType::StopFailure
                | HookEventType::SessionEnd
                | HookEventType::AfterAgent
                | HookEventType::PostCompact
        ) || (self.trace_compaction.load(Ordering::Relaxed)
            && matches!(
                kind,
                HookEventType::PreCompact | HookEventType::SessionStart
            ))
    }

    fn handle_session_start<'a>(
        &'a self,
        event: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<HookResponse, HandlerError>> {
        assert!(self.trace_compaction.load(Ordering::Relaxed));
        assert_eq!(
            event.metadata.get("_compaction_settled"),
            Some(&json!(true))
        );
        self.steps
            .lock()
            .unwrap()
            .push(ReplayStep::EventHandler(HookEventType::SessionStart));
        Box::pin(async {
            Ok(HookResponse {
                context: Some(COMPACTION_CONTEXT.into()),
                ..Default::default()
            })
        })
    }

    fn handle_session_end<'a>(
        &'a self,
        event: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<HookResponse, HandlerError>> {
        self.steps
            .lock()
            .unwrap()
            .push(ReplayStep::EndHandler(event.event_type));
        Box::pin(async { Ok(HookResponse::default()) })
    }

    fn handle_event<'a>(
        &'a self,
        event: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<HookResponse, HandlerError>> {
        if event.event_type == HookEventType::BeforeTool {
            self.handlers.fetch_add(1, Ordering::Relaxed);
        }
        if event.event_type != HookEventType::BeforeTool
            || self.trace_compaction.load(Ordering::Relaxed)
        {
            self.steps
                .lock()
                .unwrap()
                .push(ReplayStep::EventHandler(event.event_type));
        }
        Box::pin(async { Ok(HookResponse::default()) })
    }
}

impl HelpRouting for ReplayPorts {
    fn help_prefix(&self, _: &str) -> Option<String> {
        None
    }

    fn rewrite_skill_expansion(&self, _: &SkillExpansion<'_>) -> Option<String> {
        None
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
        event: &'a mut HookEvent,
        _: EpochScope,
        _: Option<&'a BoundSession>,
        effect: PreparationEffect,
    ) -> BoxFut<'a, Result<Option<HookResponse>, DispatchError>> {
        Box::pin(async move {
            if event.event_type == HookEventType::BeforeTool
                && effect == PreparationEffect::SettleReceipts
            {
                self.steps
                    .lock()
                    .unwrap()
                    .push(ReplayStep::ReceiptSettlement);
                if self.stall_receipt_settlement.load(Ordering::Relaxed) {
                    return pending().await;
                }
            }
            Ok(None)
        })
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
        Box::pin(async { false })
    }

    fn sender_belongs_to_seat<'a>(
        &'a self,
        _: &'a HookEvent,
        _: &'a BindingRow,
    ) -> BoxFut<'a, bool> {
        panic!("the seeded session has no live process")
    }
}

impl ResponseObservers for ReplayPorts {
    fn enrich<'a>(
        &'a self,
        event: &'a HookEvent,
        _: &'a mut HookResponse,
        workflow_context: &'a [ContextPart],
    ) -> BoxFut<'a, Result<(), DispatchError>> {
        if event.source == SessionSource::Grok && event.event_type == HookEventType::PostCompact {
            self.grok_compaction_rule_context
                .lock()
                .unwrap()
                .extend_from_slice(workflow_context);
        }
        Box::pin(async { Ok(()) })
    }

    fn broadcast<'a>(
        &'a self,
        event: &'a HookEvent,
        _: &'a HookResponse,
    ) -> BoxFut<'a, Result<(), DispatchError>> {
        self.steps
            .lock()
            .unwrap()
            .push(ReplayStep::Broadcast(event.event_type));
        Box::pin(async { Ok(()) })
    }
}

impl Webhooks for ReplayPorts {
    fn blocking<'a>(
        &'a self,
        event: &'a HookEvent,
        _: Instant,
    ) -> BoxFut<'a, Result<Option<HookResponse>, DispatchError>> {
        let response = self.webhook_response.lock().unwrap().clone();
        if response.is_some() || self.rule_error.lock().unwrap().is_some() {
            self.steps
                .lock()
                .unwrap()
                .push(ReplayStep::BlockingWebhook(event.event_type));
        }
        Box::pin(async move { Ok(response) })
    }

    fn dispatch<'a>(
        &'a self,
        _: &'a HookEvent,
        response: &'a HookResponse,
    ) -> BoxFut<'a, Result<(), DispatchError>> {
        if self.webhook_response.lock().unwrap().is_some() {
            self.steps.lock().unwrap().push(ReplayStep::WebhookDispatch(
                response.decision,
                response.reason.clone(),
            ));
        }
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
    let source = row["source"].as_str().context("recorded source")?;
    let session_key = match source {
        "claude" => "session_id",
        "agy" => "conversationId",
        "grok" => "sessionId",
        other => anyhow::bail!("unexpected recorded source: {other}"),
    };
    let external = row["payload"][session_key]
        .as_str()
        .context("recorded session")?;
    pool.transaction(None, async |txn| -> Result<()> {
        txn.execute(
            "INSERT INTO users (id, email, name, password_hash) VALUES ($1, 'replay@example.invalid', 'Replay', 'unused')",
            &[&user],
        ).await?;
        txn.execute(
            "INSERT INTO machines (id, owner_user_id) VALUES ($1, $3), ($2, $3)",
            &[&HUB, &FOREIGN_MACHINE, &user],
        )
        .await?;
        txn.execute(
            "INSERT INTO projects (id, name) VALUES ($1, 'recorded-hook')",
            &[&PROJECT],
        )
        .await?;
        // Seed the session state produced by the two recorded setup deliveries.
        for (id, machine, external) in [
            (LOCAL_SESSION, HUB, external),
            (FOREIGN_SESSION, FOREIGN_MACHINE, FOREIGN_EXTERNAL),
        ] {
            txn.execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status) VALUES ($1, $2, $3, $4, $5, 'active')",
                &[&id, &external, &machine, &source, &PROJECT],
            ).await?;
        }
        let Some(rules) = row.get("rules") else {
            return Ok(());
        };
        let mut body = rules[0].as_object().context("recorded rule")?.clone();
        let name = body.remove("name").context("recorded rule name")?;
        let priority: i32 =
            serde_json::from_value(body.remove("priority").context("recorded rule priority")?)?;
        txn.execute(
            "INSERT INTO rule_definitions (id, name, priority, definition_json, enabled, tags, project_id)
             VALUES ($1, $2, $3, $4, true, '[\"default\"]'::jsonb, $5)",
            &[&Uuid::from_u128(307), &name.as_str().context("rule name text")?, &priority, &Value::Object(body), &PROJECT],
        ).await?;
        Ok(())
    }).await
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
    dispatch_with_deadline(
        composition,
        manager,
        event,
        Instant::now() + REPLAY_DEADLINE,
    )
    .await
}

async fn dispatch_with_deadline(
    composition: &HookDispatchComposition<'_>,
    manager: &mut HookManager,
    event: &mut HookEvent,
    deadline: Instant,
) -> Result<HookResponse, DispatchError> {
    dispatch_delivery(composition, manager, event, deadline, None).await
}

async fn dispatch_delivery(
    composition: &HookDispatchComposition<'_>,
    manager: &mut HookManager,
    event: &mut HookEvent,
    deadline: Instant,
    receipt_delivery_id: Option<&str>,
) -> Result<HookResponse, DispatchError> {
    composition
        .dispatch(
            manager,
            AdmittedDelivery {
                event,
                receipt_delivery_id,
                scope: EpochScope::Local,
                caller: Some(HookCallerScope::Project {
                    caller_project: PROJECT,
                    admitted_project: Some(PROJECT),
                }),
                received_at: OffsetDateTime::UNIX_EPOCH,
                deadline,
                admission: &mut Release,
            },
        )
        .await
}

fn with_replay<T>(
    row: &Value,
    replay: impl AsyncFnOnce(&HookDispatchComposition<'_>, &ReplayPorts, &Path) -> Result<T>,
) -> Result<T> {
    with_replay_lifecycle(
        row,
        |fixture| fixture,
        async move |composition, fixture, checkout, _| replay(composition, fixture, checkout).await,
    )
}

fn with_replay_lifecycle<T>(
    row: &Value,
    lifecycle: impl FnOnce(Arc<ReplayPorts>) -> Arc<dyn DriverLifecycle>,
    replay: impl AsyncFnOnce(&HookDispatchComposition<'_>, &ReplayPorts, &Path, &Arc<Pool>) -> Result<T>,
) -> Result<T> {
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
            let pool = Arc::new(
                Pool::build(
                    database.url(),
                    PoolSettings {
                        max_size: 2,
                        application_name: "gobby-gdaemon-recorded-hook-test".into(),
                        acquire_timeout: Duration::from_secs(5),
                    },
                )?
                // Startup-mark writes hold the write fence, as on the serve pool.
                .with_fence(WriteFence::new(REPLAY_DEPLOYMENT, 1)),
            );
            pool.get()
                .await?
                .execute(
                    "INSERT INTO deployment_runtime
                        (deployment_token, fencing_epoch, grant_signing_secret)
                     VALUES ($1, 1, 'synthetic')",
                    &[&REPLAY_DEPLOYMENT],
                )
                .await?;
            seed(&pool, row).await?;
            let fixture = Arc::new(ReplayPorts::default());
            let driver = NativeRuleDriver::new(
                HubRuleSource::new(Arc::clone(&pool)),
                OwnedHubDriverStore::new(Arc::clone(&pool), HUB),
                hook_definition_reads(Arc::clone(&pool)),
                lifecycle(Arc::clone(&fixture)),
            );
            let status: StatusSink = Arc::new(|_| {});
            let rows = HookRows::new(&pool, &status, None, HUB);
            let coordinator = SessionCoordinator::default();
            let (_sender, receiver) = tokio::sync::watch::channel(None);
            let worker: WorkerOps = WorkerOps::new(receiver);
            let registry = ToolRegistry::new(vec![Box::new(ReplayInventoryFamily)])?;
            let composition = HookDispatchComposition {
                mcp_registry: Some(&registry),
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
            replay(&composition, fixture.as_ref(), checkout.path(), &pool).await
        })
}

struct ReplayInventoryFamily;

impl ToolFamily for ReplayInventoryFamily {
    fn server(&self) -> ToolServer {
        ToolServer::new(
            "gobby-native-replay",
            "Recorded replay inventory",
            Vec::new(),
        )
    }
}

fn recorded_case<'a>(corpus: &'a Value, id: &str) -> Result<&'a Value> {
    corpus["cases"]
        .as_array()
        .context("pipeline cases")?
        .iter()
        .find(|row| row["id"] == id)
        .with_context(|| format!("recorded case {id}"))
}

#[test]
fn dormant_dispatch_replays_claude_compaction_on_fresh_boundary() -> Result<()> {
    use HookEventType::{BeforeTool, PreCompact, SessionStart};
    use ReplayStep::{Broadcast, EventHandler, Pass, ReceiptSettlement};

    let corpus: Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/contracts/pipeline/cases/handlers.json"
    )))?;
    let pre = recorded_case(&corpus, "claude-pre-compact")?;
    let tool = recorded_case(&corpus, "claude-pre-tool-use")?;
    with_replay(pre, async |composition, fixture, checkout| {
        fixture.trace_compaction.store(true, Ordering::Relaxed);
        let mut manual = normalized_event(pre, pre["payload"].clone(), LOCAL_SESSION, checkout)?;
        let transcript = Path::new(
            manual.data["transcript_path"]
                .as_str()
                .context("normalized compaction transcript path")?,
        )
        .to_owned();
        fs::create_dir_all(
            transcript
                .parent()
                .context("temporary transcript directory")?,
        )?;
        fs::write(
            &transcript,
            b"{\"subtype\":\"compact_boundary\",\"uuid\":\"old\",\"timestamp\":\"1970-01-01T00:00:00Z\"}\n",
        )?;
        let row = composition
            .rows
            .update(
                LOCAL_SESSION,
                HookSessionPatch {
                    transcript_path: Some(Some(transcript.to_str().context("UTF-8 transcript")?)),
                    ..HookSessionPatch::default()
                },
            )
            .await?
            .context("the seeded local session")?;
        let transcript_root = checkout.to_owned();
        let roots = TranscriptRoots {
            transcript_roots: std::slice::from_ref(&transcript_root),
            archive_dir: &checkout.join("archive"),
        };
        let reader = SessionTranscriptReader::new(&row, HUB, &roots);
        let composition = &HookDispatchComposition {
            transcript: &reader,
            ..*composition
        };
        let take_steps = || std::mem::take(&mut *fixture.steps.lock().unwrap());

        // The corpus's manual PreCompact runs immediately. Use a fresh manager
        // for the automatic cycle because a manual hook suppresses its own auto replay.
        let manual_reply = dispatch(composition, &mut HookManager::default(), &mut manual)
            .await
            .expect("the local manual PreCompact dispatch succeeds with its transcript");
        let local = LocalCheckout::default();
        let mut backend = ScriptedCheckout::default();
        let mut reads = CheckoutReads::new(
            EpochScope::Local,
            checkout.to_str().context("UTF-8 temporary checkout")?,
            &local,
            &mut backend,
        );
        let rendered = ClaudeAdapter::new("pre-compact", EpochScope::Local, &mut reads)
            .translate_from_hook_response(manual_reply)
            .map_err(|error| anyhow::anyhow!("render manual PreCompact: {error}"))?;
        assert_eq!(Value::Object(rendered), pre["expect"]["native_output"]);
        assert_eq!(
            take_steps(),
            [
                Pass(PreCompact),
                EventHandler(PreCompact),
                Broadcast(PreCompact)
            ]
        );

        let mut manager = HookManager::default();
        // These two variations are synthetic: auto trigger and compact startup.
        let mut auto_payload = pre["payload"].clone();
        auto_payload["trigger"] = json!("auto");
        let mut auto = normalized_event(pre, auto_payload, LOCAL_SESSION, checkout)?;
        let mut start = pre["setup"][0].clone();
        start["payload"]["source"] = json!("compact");
        let mut compact_start =
            normalized_event(&start, start["payload"].clone(), LOCAL_SESSION, checkout)?;
        for event in [&mut auto, &mut compact_start] {
            let held = dispatch(composition, &mut manager, event).await?;
            assert_eq!(held.decision, HookDecision::Allow);
            assert_eq!(held.context, None);
        }
        assert_eq!(take_steps(), []);

        let make_tool =
            |session| normalized_event(tool, tool["payload"].clone(), session, checkout);
        let tool_steps = [
            ReceiptSettlement,
            Pass(BeforeTool),
            EventHandler(BeforeTool),
            Broadcast(BeforeTool),
        ];
        let mut before_boundary = make_tool(LOCAL_SESSION)?;
        let waiting = dispatch(composition, &mut manager, &mut before_boundary).await?;
        assert_eq!(waiting.context, None);
        assert_eq!(
            before_boundary.metadata.get("_compaction_hold_open"),
            Some(&json!(true))
        );
        assert_eq!(take_steps(), tool_steps);

        OpenOptions::new().append(true).open(&transcript)?.write_all(
            b"{\"subtype\":\"compact_boundary\",\"uuid\":\"new\",\"timestamp\":\"1970-01-01T00:00:01Z\"}\n",
        )?;
        // The same readable path on a foreign row cannot consume the local cycle.
        let mut foreign = make_tool(FOREIGN_SESSION)?;
        assert!(matches!(
            dispatch(composition, &mut manager, &mut foreign).await,
            Err(DispatchError::CallerScopeRefused)
        ));
        assert_eq!(take_steps(), []);

        let mut settling = make_tool(LOCAL_SESSION)?;
        let settled = dispatch(composition, &mut manager, &mut settling).await?;
        assert_eq!(settled.decision, HookDecision::Allow);
        assert_eq!(settled.context.as_deref(), Some(COMPACTION_CONTEXT));
        assert_eq!(
            take_steps(),
            [
                Pass(PreCompact),
                EventHandler(PreCompact),
                Broadcast(PreCompact),
                EventHandler(SessionStart),
                Pass(SessionStart),
                Broadcast(SessionStart),
                ReceiptSettlement,
                Pass(BeforeTool),
                EventHandler(BeforeTool),
                Broadcast(BeforeTool),
            ]
        );

        let duplicate = dispatch(composition, &mut manager, &mut make_tool(LOCAL_SESSION)?).await?;
        assert_eq!(duplicate.decision, HookDecision::Allow);
        assert_eq!(duplicate.context, None);
        assert_eq!(take_steps(), tool_steps);
        Ok(())
    })
}

#[test]
fn dormant_dispatch_replays_the_recorded_rule_block() -> Result<()> {
    let corpus: Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/contracts/pipeline/cases/edge.json"
    )))?;
    let row = recorded_case(&corpus, "claude-rule-block-short-circuits-handler")?;
    assert_eq!(row["rules"].as_array().context("recorded rules")?.len(), 1);
    with_replay(row, async |composition, fixture, checkout| {
        let mut manager = HookManager::default();
        let mut blocked = normalized_event(row, row["payload"].clone(), LOCAL_SESSION, checkout)?;
        let response = dispatch(composition, &mut manager, &mut blocked).await?;
        assert_eq!(
            json!({"decision": response.decision.as_str(), "reason": response.reason}),
            row["expect"]["response"]
        );
        assert_eq!(fixture.passes.load(Ordering::Relaxed), 1);
        assert_eq!(fixture.handlers.load(Ordering::Relaxed), 0);

        let mut allowed_payload = row["payload"].clone();
        allowed_payload["tool_input"]["command"] = json!("pwd");
        allowed_payload["tool_use_id"] = json!("toolu_control_allow");
        let mut allowed = normalized_event(row, allowed_payload, LOCAL_SESSION, checkout)?;
        assert_eq!(
            dispatch(composition, &mut manager, &mut allowed)
                .await?
                .decision,
            HookDecision::Allow
        );
        assert_eq!(fixture.passes.load(Ordering::Relaxed), 2);
        assert_eq!(fixture.handlers.load(Ordering::Relaxed), 1);

        let mut foreign_payload = row["payload"].clone();
        foreign_payload["session_id"] = json!(FOREIGN_EXTERNAL);
        foreign_payload["tool_use_id"] = json!("toolu_control_foreign");
        let mut foreign = normalized_event(row, foreign_payload, FOREIGN_SESSION, checkout)?;
        assert!(matches!(
            dispatch(composition, &mut manager, &mut foreign).await,
            Err(DispatchError::CallerScopeRefused)
        ));
        assert_eq!(fixture.passes.load(Ordering::Relaxed), 2);
        assert_eq!(fixture.handlers.load(Ordering::Relaxed), 1);
        Ok(())
    })
}

#[test]
fn dormant_dispatch_applies_captured_discovery_before_handler() -> Result<()> {
    let corpus: Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/contracts/pipeline/cases/handlers.json"
    )))?;
    let row = recorded_case(&corpus, "claude-pre-tool-use")?;
    with_replay(row, async |composition, fixture, checkout| {
        // The captured result and names are synthetic collaborator inputs.
        fixture
            .known_suggestions
            .lock()
            .unwrap()
            .insert("already-known".into());
        *fixture.captured_discovery.lock().unwrap() = Some(CapturedResult {
            server: "fixture-discovery".into(),
            tool: "search_skills".into(),
            result: json!({
                "results": [
                    {"skill_name": "already-known", "score": 0.9},
                    {"skill_name": "below-threshold", "score": 0.64},
                    {"skill_name": "fresh-match", "score": 0.65}
                ],
                "count": 3,
            }),
            success: true,
            inject_result: true,
            block_on_failure: false,
            block_on_success: true,
        });
        let mut manager = HookManager::default();

        let mut foreign_payload = row["payload"].clone();
        foreign_payload["session_id"] = json!(FOREIGN_EXTERNAL);
        let mut foreign = normalized_event(row, foreign_payload, FOREIGN_SESSION, checkout)?;
        assert!(matches!(
            dispatch(composition, &mut manager, &mut foreign).await,
            Err(DispatchError::CallerScopeRefused)
        ));
        assert_eq!(fixture.passes.load(Ordering::Relaxed), 0);
        assert_eq!(fixture.handlers.load(Ordering::Relaxed), 0);
        assert!(fixture.staged_suggestions.lock().unwrap().is_empty());
        assert!(fixture.captured_discovery.lock().unwrap().is_some());

        let mut local = normalized_event(row, row["payload"].clone(), LOCAL_SESSION, checkout)?;
        let intercepted = dispatch(composition, &mut manager, &mut local).await?;
        assert_eq!(
            intercepted.decision,
            HookDecision::Block,
            "the admitted capture intercepts BeforeTool before the handler"
        );
        assert_eq!(
            intercepted.reason.as_deref(),
            Some("Intercepted by fixture-discovery/search_skills — see context below.")
        );
        assert_eq!(
            intercepted.context_contributors(),
            [(
                "mcp:fixture-discovery/search_skills".into(),
                json!({
                    "results": [{"skill_name": "fresh-match", "score": 0.65}],
                    "count": 1,
                })
                .to_string(),
            )]
        );
        assert_eq!(fixture.passes.load(Ordering::Relaxed), 1);
        assert_eq!(fixture.handlers.load(Ordering::Relaxed), 0);
        assert_eq!(
            std::mem::take(&mut *fixture.staged_suggestions.lock().unwrap()),
            [(LOCAL_SESSION.to_string(), vec!["fresh-match".into()])]
        );
        assert!(fixture.captured_discovery.lock().unwrap().is_none());

        let mut allowed_payload = row["payload"].clone();
        allowed_payload["tool_use_id"] = json!("toolu_discovery_allow_control");
        let mut allowed = normalized_event(row, allowed_payload, LOCAL_SESSION, checkout)?;
        let allowed = dispatch(composition, &mut manager, &mut allowed).await?;
        assert_eq!(allowed.decision, HookDecision::Allow);
        assert_eq!(allowed.context, None);
        assert_eq!(fixture.passes.load(Ordering::Relaxed), 2);
        assert_eq!(fixture.handlers.load(Ordering::Relaxed), 1);
        assert!(fixture.staged_suggestions.lock().unwrap().is_empty());
        Ok(())
    })
}

#[test]
fn dormant_dispatch_captures_native_first_turn_discovery() -> Result<()> {
    let corpus = handler_corpus()?;
    let row = recorded_case(&corpus, "claude-user-prompt-submit")?;
    with_replay_lifecycle(
        row,
        |ports| {
            Arc::new(NativeLifecycle::new(
                ports.clone(),
                ports.clone(),
                ports.clone(),
                ports,
            ))
        },
        async |composition, fixture, checkout, pool| {
            let foreign_project = Uuid::from_u128(309);
            let global_project: Uuid = GLOBAL_PROJECT_ID.parse()?;
            let connection = pool.get().await?;
            connection
                .execute(
                    "INSERT INTO projects (id, name) VALUES ($1, 'foreign-discovery'),
                        ($2, 'global-discovery') ON CONFLICT (id) DO NOTHING",
                    &[&foreign_project, &global_project],
                )
                .await?;
            connection
                .execute(
                    "INSERT INTO mcp_servers (id, name, project_id, transport)
                     VALUES ($1, 'gobby-hook-replay', $2, 'stdio'),
                        ($3, 'gobby-hook-foreign', $4, 'stdio'),
                        ($5, 'gobby-hook-global', $6, 'stdio'),
                        ($7, 'unmatched-hook-replay', $2, 'stdio'),
                        ($8, 'gobby-hook-replay', $6, 'stdio')",
                    &[
                        &Uuid::from_u128(308),
                        &PROJECT,
                        &Uuid::from_u128(310),
                        &foreign_project,
                        &Uuid::from_u128(311),
                        &global_project,
                        &Uuid::from_u128(312),
                        &Uuid::from_u128(313),
                    ],
                )
                .await?;
            drop(connection);
            let mut manager = HookManager::default().with_receipt_preparation(Arc::new(
                HubReceiptPreparation::new(Arc::clone(pool), Arc::new(chrono::Utc::now)),
            ));

            let mut foreign_payload = row["payload"].clone();
            foreign_payload["session_id"] = json!(FOREIGN_EXTERNAL);
            let mut foreign = normalized_event(row, foreign_payload, FOREIGN_SESSION, checkout)?;
            assert!(matches!(
                dispatch_delivery(
                    composition,
                    &mut manager,
                    &mut foreign,
                    Instant::now() + REPLAY_DEADLINE,
                    Some("recorded-claude-first-turn-foreign"),
                )
                .await,
                Err(DispatchError::CallerScopeRefused)
            ));
            assert!(composition.rules.outcome_snapshot().is_empty());
            assert!(fixture.steps.lock().unwrap().is_empty());

            let mut local = normalized_event(row, row["payload"].clone(), LOCAL_SESSION, checkout)?;
            assert_eq!(local.event_type, HookEventType::BeforeAgent);
            let response = dispatch_delivery(
                composition,
                &mut manager,
                &mut local,
                Instant::now() + REPLAY_DEADLINE,
                Some("recorded-claude-first-turn-local"),
            )
            .await?;
            assert_eq!(response.decision, HookDecision::Allow);
            let steps = std::mem::take(&mut *fixture.steps.lock().unwrap());
            assert!(steps.contains(&ReplayStep::LifecycleObservation(
                HookEventType::BeforeAgent,
                ObservationKind::Interrupt,
            )));
            assert!(steps.contains(&ReplayStep::EventHandler(HookEventType::BeforeAgent)));
            let context = response.context_contributors();
            assert!(
                context.iter().any(|(source, text)| {
                    source == "mcp:_proxy/list_mcp_servers" && text.contains("gobby-hook-replay")
                }),
                "the admitted native first-turn descriptor contributes its scoped server inventory"
            );
            let (_, inventory) = context
                .iter()
                .find(|(source, _)| source == "mcp:_proxy/list_mcp_servers")
                .context("the discovery contributor exists")?;
            assert!(inventory.contains("gobby-native-replay (connected)"));
            assert!(inventory.contains("gobby-hook-global (unknown)"));
            assert!(!inventory.contains("gobby-hook-foreign"));
            assert!(!inventory.contains("unmatched-hook-replay"));
            assert_eq!(inventory.matches("gobby-hook-replay (unknown)").count(), 2);

            let receipt_id: Uuid = serde_json::from_value(
                response.metadata["_gobby_delivery_receipt"]["receipt_id"].clone(),
            )?;
            let row = pool
                .get()
                .await?
                .query_one(
                    "SELECT staged_payload, variables
                     FROM hook_receipt_effects
                     JOIN session_variables USING (session_id)
                     WHERE receipt_id = $1 AND session_id = $2",
                    &[&receipt_id, &LOCAL_SESSION],
                )
                .await?;
            let staged: Value = row.try_get("staged_payload")?;
            let variables: Value = row.try_get("variables")?;
            assert_eq!(staged["session_variables"]["servers_listed"], json!(true));
            assert!(variables.get("servers_listed").is_none());
            Ok(())
        },
    )
}

#[test]
fn dormant_dispatch_replays_the_recorded_blocking_webhook_deny() -> Result<()> {
    let corpus: Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/contracts/pipeline/cases/edge.json"
    )))?;
    let row = recorded_case(&corpus, "claude-blocking-webhook-denies-tool")?;
    let reply = &row["webhook"]["reply"]["json"];
    let decision = reply["decision"]
        .as_str()
        .and_then(HookDecision::from_wire)
        .context("recorded webhook decision")?;
    let reason = reply["reason"]
        .as_str()
        .context("recorded webhook reason")?;
    with_replay(row, async |composition, fixture, checkout| {
        let mut manager = HookManager::default();
        let kind = HookEventType::BeforeTool;
        *fixture.webhook_response.lock().unwrap() = Some(HookResponse {
            decision,
            reason: Some(reason.to_owned()),
            ..Default::default()
        });
        let mut blocked = normalized_event(row, row["payload"].clone(), LOCAL_SESSION, checkout)?;
        let response = dispatch(composition, &mut manager, &mut blocked).await?;
        assert_eq!(response.decision, HookDecision::Block);
        assert_eq!(response.reason.as_deref(), Some(reason));
        assert_eq!(fixture.handlers.load(Ordering::Relaxed), 0);
        assert_eq!(
            std::mem::take(&mut *fixture.steps.lock().unwrap()),
            [
                ReplayStep::ReceiptSettlement,
                ReplayStep::Pass(kind),
                ReplayStep::BlockingWebhook(kind),
                ReplayStep::Broadcast(kind),
                ReplayStep::WebhookDispatch(HookDecision::Block, Some(reason.to_owned())),
            ],
        );

        let root = checkout.to_str().context("UTF-8 temporary checkout")?;
        let local = LocalCheckout::default();
        let mut backend = ScriptedCheckout::default();
        let mut reads = CheckoutReads::new(EpochScope::Local, root, &local, &mut backend);
        let hook = row["hook_type"].as_str().context("recorded hook type")?;
        let output = ClaudeAdapter::new(hook, EpochScope::Local, &mut reads)
            .translate_from_hook_response(response)
            .map_err(|error| anyhow::anyhow!("render recorded webhook denial: {error}"))?;
        assert_eq!(Value::Object(output), row["expect"]["native_output"]);

        *fixture.webhook_response.lock().unwrap() = None;
        let mut payload = row["payload"].clone();
        payload["tool_use_id"] = json!("toolu_webhook_allow_control");
        let mut allowed = normalized_event(row, payload, LOCAL_SESSION, checkout)?;
        assert_eq!(
            dispatch(composition, &mut manager, &mut allowed)
                .await?
                .decision,
            HookDecision::Allow
        );
        assert_eq!(fixture.passes.load(Ordering::Relaxed), 2);
        assert_eq!(fixture.handlers.load(Ordering::Relaxed), 1);
        assert_eq!(
            *fixture.steps.lock().unwrap(),
            [ReplayStep::ReceiptSettlement, ReplayStep::Broadcast(kind)],
        );
        Ok(())
    })
}

#[test]
fn dormant_before_tool_deadline_covers_session_preparation() -> Result<()> {
    let corpus: Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/contracts/pipeline/cases/edge.json"
    )))?;
    let row = recorded_case(&corpus, "claude-rule-block-short-circuits-handler")?;
    with_replay(row, async |composition, fixture, checkout| {
        let mut manager = HookManager::default();
        let mut payload = row["payload"].clone();
        payload["tool_input"]["command"] = json!("pwd");
        payload["tool_use_id"] = json!("toolu_deadline_healthy");
        let mut healthy = normalized_event(row, payload.clone(), LOCAL_SESSION, checkout)?;
        assert_eq!(
            dispatch(composition, &mut manager, &mut healthy)
                .await?
                .decision,
            HookDecision::Allow
        );
        assert_eq!(fixture.passes.load(Ordering::Relaxed), 1);
        assert_eq!(fixture.handlers.load(Ordering::Relaxed), 1);
        assert_eq!(
            std::mem::take(&mut *fixture.steps.lock().unwrap()),
            [
                ReplayStep::ReceiptSettlement,
                ReplayStep::Broadcast(HookEventType::BeforeTool),
            ]
        );

        fixture
            .stall_receipt_settlement
            .store(true, Ordering::Relaxed);
        payload["tool_use_id"] = json!("toolu_deadline_stalled");
        let mut stalled = normalized_event(row, payload, LOCAL_SESSION, checkout)?;
        let result = tokio::time::timeout(
            Duration::from_secs(8),
            dispatch_with_deadline(
                composition,
                &mut manager,
                &mut stalled,
                Instant::now() + Duration::from_secs(2),
            ),
        )
        .await;
        assert_eq!(
            fixture.steps.lock().unwrap().as_slice(),
            &[ReplayStep::ReceiptSettlement]
        );
        assert_eq!(fixture.passes.load(Ordering::Relaxed), 1);
        assert_eq!(fixture.handlers.load(Ordering::Relaxed), 1);
        assert!(
            matches!(
                result,
                Ok(Err(DispatchError::Rule(DriverError::DeadlineExceeded)))
            ),
            "delivery deadline must expire during session preparation: {result:?}"
        );
        Ok(())
    })
}

#[test]
fn dormant_claude_before_tool_propagates_rule_deadline() -> Result<()> {
    let corpus: Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/contracts/pipeline/cases/edge.json"
    )))?;
    let row = recorded_case(&corpus, "claude-rule-block-short-circuits-handler")?;
    with_replay(row, async |composition, fixture, checkout| {
        let mut manager = HookManager::default();
        let mut payload = row["payload"].clone();
        payload["tool_input"]["command"] = json!("pwd");
        payload["tool_use_id"] = json!("toolu_rule_deadline");
        let mut event = normalized_event(row, payload, LOCAL_SESSION, checkout)?;
        let error = DriverError::DeadlineExceeded;
        *fixture.rule_error.lock().unwrap() = Some(error.clone());
        assert!(matches!(
            dispatch(composition, &mut manager, &mut event).await,
            Err(DispatchError::Rule(DriverError::DeadlineExceeded))
        ));
        assert_eq!(fixture.handlers.load(Ordering::Relaxed), 0);
        assert_eq!(
            *fixture.steps.lock().unwrap(),
            [
                ReplayStep::ReceiptSettlement,
                ReplayStep::RuleError(HookEventType::BeforeTool, error),
            ],
        );
        Ok(())
    })
}

fn handler_corpus() -> Result<Value> {
    Ok(serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/contracts/pipeline/cases/handlers.json"
    )))?)
}

fn replay_claude_stop_rule_deadline(row: &Value, kind: HookEventType) -> Result<Value> {
    with_replay(row, async |composition, fixture, checkout| {
        let mut manager = HookManager::default();
        let mut event = normalized_event(row, row["payload"].clone(), LOCAL_SESSION, checkout)?;
        assert_eq!(event.event_type, kind);
        *fixture.rule_error.lock().unwrap() = Some(DriverError::DeadlineExceeded);
        let response = dispatch(composition, &mut manager, &mut event)
            .await
            .unwrap_or_else(|error| {
                panic!("{kind:?} must continue after a rule deadline: {error:?}")
            });
        assert_eq!(
            *fixture.steps.lock().unwrap(),
            [
                ReplayStep::RuleError(kind, DriverError::DeadlineExceeded),
                ReplayStep::BlockingWebhook(kind),
                ReplayStep::EventHandler(kind),
                ReplayStep::Broadcast(kind),
            ],
        );

        let root = checkout.to_str().context("UTF-8 temporary checkout")?;
        let local = LocalCheckout::default();
        let mut backend = ScriptedCheckout::default();
        let mut reads = CheckoutReads::new(EpochScope::Local, root, &local, &mut backend);
        let hook = row["hook_type"].as_str().context("recorded hook type")?;
        let output = ClaudeAdapter::new(hook, EpochScope::Local, &mut reads)
            .translate_from_hook_response(response)
            .map_err(|error| anyhow::anyhow!("render {kind:?} Claude response: {error}"))?;
        Ok(Value::Object(output))
    })
}

#[test]
fn dormant_claude_stop_continues_after_rule_deadline() -> Result<()> {
    let corpus = handler_corpus()?;
    let row = recorded_case(&corpus, "claude-stop")?;
    let output = replay_claude_stop_rule_deadline(row, HookEventType::Stop)?;
    assert_eq!(output, row["expect"]["native_output"]);
    Ok(())
}

#[test]
fn dormant_claude_stop_failure_continues_after_rule_deadline() -> Result<()> {
    let corpus = handler_corpus()?;
    let row = recorded_case(&corpus, "claude-stop-failure")?;
    let output = replay_claude_stop_rule_deadline(row, HookEventType::StopFailure)?;
    assert_eq!(output, row["expect"]["native_output"]);
    Ok(())
}

#[test]
fn dormant_claude_stop_propagates_other_driver_errors() -> Result<()> {
    let corpus = handler_corpus()?;
    let row = recorded_case(&corpus, "claude-stop")?;
    with_replay(row, async |composition, fixture, checkout| {
        let mut manager = HookManager::default();
        let mut event = normalized_event(row, row["payload"].clone(), LOCAL_SESSION, checkout)?;
        let error = DriverError::DefinitionsUnavailable;
        *fixture.rule_error.lock().unwrap() = Some(error.clone());
        assert!(matches!(
            dispatch(composition, &mut manager, &mut event).await,
            Err(DispatchError::Rule(DriverError::DefinitionsUnavailable))
        ));
        assert_eq!(
            *fixture.steps.lock().unwrap(),
            [ReplayStep::RuleError(HookEventType::Stop, error)],
        );
        Ok(())
    })
}

#[test]
fn dormant_dispatch_replays_recorded_claude_stop_and_session_end() -> Result<()> {
    let corpus = handler_corpus()?;
    let stop = recorded_case(&corpus, "claude-stop")?;
    let end = recorded_case(&corpus, "claude-session-end")?;
    assert_eq!(stop["payload"]["session_id"], end["payload"]["session_id"]);
    with_replay(stop, async |composition, fixture, checkout| {
        let mut manager = HookManager::default();
        let cases = [
            (
                stop,
                HookEventType::Stop,
                ReplayStep::EventHandler(HookEventType::Stop),
            ),
            (
                end,
                HookEventType::SessionEnd,
                ReplayStep::EndHandler(HookEventType::SessionEnd),
            ),
        ];
        for (row, kind, handler) in cases {
            let mut admitted =
                normalized_event(row, row["payload"].clone(), LOCAL_SESSION, checkout)?;
            assert_eq!(admitted.event_type.as_str(), row["expect"]["event_type"]);
            let response = dispatch(composition, &mut manager, &mut admitted).await?;

            let root = checkout.to_str().context("UTF-8 temporary checkout")?;
            let local = LocalCheckout::default();
            let mut backend = ScriptedCheckout::default();
            let mut reads = CheckoutReads::new(EpochScope::Local, root, &local, &mut backend);
            let hook = row["hook_type"].as_str().context("recorded hook type")?;
            let output = ClaudeAdapter::new(hook, EpochScope::Local, &mut reads)
                .translate_from_hook_response(response)
                .map_err(|error| anyhow::anyhow!("render recorded Claude response: {error}"))?;
            assert_eq!(Value::Object(output), row["expect"]["native_output"]);
            assert_eq!(
                std::mem::take(&mut *fixture.steps.lock().unwrap()),
                [ReplayStep::Pass(kind), handler, ReplayStep::Broadcast(kind)],
            );

            let mut payload = row["payload"].clone();
            payload["session_id"] = json!(FOREIGN_EXTERNAL);
            let mut foreign = normalized_event(row, payload, FOREIGN_SESSION, checkout)?;
            assert!(matches!(
                dispatch(composition, &mut manager, &mut foreign).await,
                Err(DispatchError::CallerScopeRefused)
            ));
            assert!(fixture.steps.lock().unwrap().is_empty());
        }

        // Give the seeded session a current managed run and replay older envelopes.
        let run = Uuid::from_u128(0x56000000_0000_4000_8000_000000000001);
        let stale_run = Uuid::from_u128(0x56000000_0000_4000_8000_000000000002);
        composition
            .pool
            .transaction(None, async |txn| -> Result<()> {
                txn.execute(
                    "INSERT INTO agent_runs (id, machine_id, parent_session_id, provider, prompt)
                     VALUES ($1, $2, $3, 'claude', 'synthetic')",
                    &[&run, &HUB, &LOCAL_SESSION],
                )
                .await?;
                txn.execute(
                    "UPDATE sessions SET agent_run_id = $1 WHERE id = $2",
                    &[&run, &LOCAL_SESSION],
                )
                .await?;
                Ok(())
            })
            .await?;

        for row in [stop, end] {
            let mut payload = row["payload"].clone();
            payload["terminal_context"] = json!({"gobby_agent_run_id": stale_run});
            let mut stale = normalized_event(row, payload, LOCAL_SESSION, checkout)?;
            let response = dispatch(composition, &mut manager, &mut stale).await?;
            assert_eq!(response.decision, HookDecision::Allow);
            assert!(fixture.steps.lock().unwrap().is_empty());
        }
        Ok(())
    })
}

#[test]
fn dormant_dispatch_replays_recorded_agy_and_grok_phases() -> Result<()> {
    let corpus = handler_corpus()?;
    let cases = [
        (
            "agy-post-invocation",
            SessionSource::Agy,
            "conversationId",
            [
                ReplayStep::Pass(HookEventType::AfterAgent),
                ReplayStep::EventHandler(HookEventType::AfterAgent),
                ReplayStep::Broadcast(HookEventType::AfterAgent),
            ],
        ),
        (
            "grok-post-compact",
            SessionSource::Grok,
            "sessionId",
            [
                ReplayStep::EventHandler(HookEventType::PostCompact),
                ReplayStep::Pass(HookEventType::PostCompact),
                ReplayStep::Broadcast(HookEventType::PostCompact),
            ],
        ),
    ];
    for (id, source, session_key, expected_steps) in cases {
        let row = recorded_case(&corpus, id)?;
        with_replay(row, async |composition, fixture, checkout| {
            let root = checkout.to_str().context("UTF-8 temporary checkout")?;
            let hook = row["hook_type"].as_str().context("recorded hook type")?;
            let agy = AgyAdapter::new(EpochScope::Local, Default::default(), fixture);
            let grok = GrokAdapter::new(EpochScope::Local);
            let local = LocalCheckout::default();
            let mut backend = ScriptedCheckout::default();
            let mut reads = CheckoutReads::new(EpochScope::Local, root, &local, &mut backend);
            let mut normalize = |session: Uuid| -> Result<HookEvent> {
                let mut payload = row["payload"].clone();
                payload["machine_id"] = json!(HUB);
                if session == FOREIGN_SESSION {
                    payload[session_key] = json!(FOREIGN_EXTERNAL);
                }
                match source {
                    SessionSource::Agy => set_agy_checkout(&mut payload, root)?,
                    SessionSource::Grok => {
                        payload["cwd"] = json!(root);
                        payload["workspaceRoot"] = json!(root);
                    }
                    other => anyhow::bail!("unexpected replay source: {other:?}"),
                }
                let delivery = AdapterDelivery {
                    source: source.as_str(),
                    hook_type: hook,
                    key: None,
                    platform_session_id: Some(session.to_string()),
                    enqueued_at: None,
                    input_data: payload,
                };
                match source {
                    SessionSource::Agy => {
                        agy.translate_event::<_, Cursor<&[u8]>>(&delivery, &mut reads, None)?
                    }
                    SessionSource::Grok => grok.translate_event(&delivery, &mut reads, None)?,
                    other => anyhow::bail!("unexpected replay source: {other:?}"),
                }
                .context("the recorded hook translates to an event")
            };
            let mut manager = HookManager::default();
            let mut event = normalize(LOCAL_SESSION)?;
            assert_eq!(event.source, source);
            assert_eq!(event.event_type.as_str(), row["expect"]["event_type"]);
            let response = dispatch(composition, &mut manager, &mut event).await?;
            let output = match source {
                SessionSource::Agy => agy.translate_response(hook, response)?,
                SessionSource::Grok => grok.translate_response(hook, response)?,
                other => anyhow::bail!("unexpected replay source: {other:?}"),
            };
            assert_eq!(Value::Object(output), row["expect"]["native_output"]);
            assert_eq!(
                std::mem::take(&mut *fixture.steps.lock().unwrap()),
                expected_steps
            );

            let mut foreign = normalize(FOREIGN_SESSION)?;
            assert!(matches!(
                dispatch(composition, &mut manager, &mut foreign).await,
                Err(DispatchError::CallerScopeRefused)
            ));
            assert!(fixture.steps.lock().unwrap().is_empty());
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn dormant_grok_post_compact_queues_native_rule_context() -> Result<()> {
    use HookEventType::PostCompact;
    use ReplayStep::{Broadcast, EventHandler, Pass};

    const CONTEXT: &str = "Recover the fixture context after compaction.";
    let corpus = handler_corpus()?;
    let mut row = recorded_case(&corpus, "grok-post-compact")?.clone();
    row["rules"] = json!([{
        "name": "fixture-compaction-context",
        "priority": 10,
        "event": "post_compact",
        "effects": [{"type": "inject_context", "template": CONTEXT}]
    }]);
    with_replay_lifecycle(
        &row,
        |fixture| fixture,
        async |composition, fixture, checkout, pool| {
            let root = checkout.to_str().context("UTF-8 temporary checkout")?;
            let hook = row["hook_type"].as_str().context("recorded hook type")?;
            let external = row["payload"]["sessionId"]
                .as_str()
                .context("recorded Grok session")?;
            let adapter = GrokAdapter::new(EpochScope::Local);
            let local = LocalCheckout::default();
            let mut backend = ScriptedCheckout::default();
            let mut reads = CheckoutReads::new(EpochScope::Local, root, &local, &mut backend);
            let mut normalize =
                |record: &Value, session: Uuid, external: &str| -> Result<HookEvent> {
                    let hook = record["hook_type"].as_str().context("recorded hook type")?;
                    let mut payload = record["payload"].clone();
                    payload["cwd"] = json!(root);
                    payload["workspaceRoot"] = json!(root);
                    payload["machine_id"] = json!(HUB);
                    payload["sessionId"] = json!(external);
                    adapter
                        .translate_event(
                            &AdapterDelivery {
                                source: "grok",
                                hook_type: hook,
                                key: None,
                                platform_session_id: Some(session.to_string()),
                                enqueued_at: None,
                                input_data: payload,
                            },
                            &mut reads,
                            None,
                        )?
                        .context("the recorded Grok event translates")
                };
            let mut manager = HookManager::default();
            let mut foreign = normalize(&row, FOREIGN_SESSION, FOREIGN_EXTERNAL)?;
            assert!(matches!(
                dispatch(composition, &mut manager, &mut foreign).await,
                Err(DispatchError::CallerScopeRefused)
            ));
            assert!(fixture.steps.lock().unwrap().is_empty());

            let mut event = normalize(&row, LOCAL_SESSION, external)?;
            assert_eq!(event.event_type, PostCompact);
            let response = dispatch(composition, &mut manager, &mut event).await?;
            let output = adapter.translate_response(hook, response)?;
            assert_eq!(Value::Object(output), row["expect"]["native_output"]);
            assert_eq!(
                std::mem::take(&mut *fixture.steps.lock().unwrap()),
                [
                    EventHandler(PostCompact),
                    Pass(PostCompact),
                    Broadcast(PostCompact)
                ]
            );
            assert!(
                fixture
                    .grok_compaction_rule_context
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|(_, text)| text == CONTEXT),
                "the native pass produced the fixture context"
            );

            let queued: Option<String> = pool
                .get()
                .await?
                .query_one(
                    "SELECT (SELECT variables->'grok_pending_turn_context'->0->>'text'
                             FROM session_variables WHERE session_id = $1)",
                    &[&LOCAL_SESSION],
                )
                .await?
                .try_get(0)?;
            assert_eq!(
                queued.as_deref(),
                Some(CONTEXT),
                "the admitted Grok PostCompact response queues native rule context"
            );

            let adapter_corpus: Value = serde_json::from_str(include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../tests/contracts/adapters/cases/grok.json"
            )))?;
            let tool = recorded_case(&adapter_corpus, "grok-in-pre_tool_use")?;
            let mut next = normalize(tool, LOCAL_SESSION, external)?;
            let envelope = "grok-compaction-context-delivery";
            next.data.insert("source_event_id".into(), json!(envelope));
            let response = dispatch_delivery(
                composition,
                &mut manager,
                &mut next,
                Instant::now() + REPLAY_DEADLINE,
                Some(envelope),
            )
            .await?;
            let output = adapter.translate_response("pre_tool_use", response)?;
            assert_eq!(output["continue"], json!(true));
            assert_eq!(
                output["hookSpecificOutput"]["additionalContext"],
                json!(CONTEXT)
            );
            Ok(())
        },
    )
}

fn set_agy_checkout(payload: &mut Value, root: &str) -> Result<()> {
    for key in ["artifactDirectoryPath", "transcriptPath"] {
        let path = payload[key].as_str().context("recorded AGY path")?;
        payload[key] = json!(path.replace("<project>", root));
    }
    payload["workspacePaths"][0] = json!(root);
    Ok(())
}

impl Observers for ReplayPorts {
    fn observe<'a>(
        &'a self,
        kind: ObservationKind,
        event: &'a HookEvent,
        _variables: &'a Map<String, Value>,
        session_id: Option<Uuid>,
    ) -> BoxFut<'a, ObserverResult> {
        Box::pin(async move {
            assert_eq!(session_id, Some(LOCAL_SESSION));
            self.steps
                .lock()
                .unwrap()
                .push(ReplayStep::LifecycleObservation(event.event_type, kind));
            ObserverResult::Unchanged
        })
    }
}

impl ToolEnforcement for ReplayPorts {
    fn agent<'a>(
        &'a self,
        _input: EnforcementInput<'a>,
        _base_merge_write: bool,
    ) -> BoxFut<'a, Result<Option<EnforcementDenial>, DriverError>> {
        panic!("AfterAgent must not use agent tool enforcement")
    }

    fn step<'a>(
        &'a self,
        _input: EnforcementInput<'a>,
        _checkout: Option<&'a mut dyn CheckoutHelpers>,
    ) -> BoxFut<'a, Result<StepVerdict, DriverError>> {
        panic!("AfterAgent must not use step tool enforcement")
    }
}

impl ProxyHooks for ReplayPorts {
    fn run<'a>(
        &'a self,
        _hooks: &'a [DeferredProxyHook],
        _data: &'a Map<String, Value>,
        _context: ProxyContext<'a>,
    ) -> BoxFut<'a, Result<ProxyResult, DriverError>> {
        panic!("AfterAgent must not invoke tool proxy hooks")
    }
}

impl ProcessIdentity for ReplayPorts {
    fn token(&self) -> String {
        "agy-corpus-replay".into()
    }
}

#[test]
fn dormant_dispatch_replays_recorded_agy_with_native_lifecycle() -> Result<()> {
    let corpus = handler_corpus()?;
    let row = recorded_case(&corpus, "agy-post-invocation")?;
    with_replay_lifecycle(
        row,
        |ports| {
            Arc::new(NativeLifecycle::new(
                ports.clone(),
                ports.clone(),
                ports.clone(),
                ports,
            ))
        },
        async |composition, fixture, checkout, pool| {
            let root = checkout.to_str().context("UTF-8 temporary checkout")?;
            let hook = row["hook_type"]
                .as_str()
                .context("recorded AGY hook type")?;
            let adapter = AgyAdapter::new(EpochScope::Local, Default::default(), fixture);
            let local = LocalCheckout::default();
            let mut backend = ScriptedCheckout::default();
            let mut reads = CheckoutReads::new(EpochScope::Local, root, &local, &mut backend);
            let mut normalize = |session: Uuid| -> Result<HookEvent> {
                let mut payload = row["payload"].clone();
                payload["machine_id"] = json!(HUB);
                if session == FOREIGN_SESSION {
                    payload["conversationId"] = json!(FOREIGN_EXTERNAL);
                }
                set_agy_checkout(&mut payload, root)?;
                adapter
                    .translate_event::<_, Cursor<&[u8]>>(
                        &AdapterDelivery {
                            source: SessionSource::Agy.as_str(),
                            hook_type: hook,
                            key: None,
                            platform_session_id: Some(session.to_string()),
                            enqueued_at: None,
                            input_data: payload,
                        },
                        &mut reads,
                        None,
                    )?
                    .context("recorded AGY hook translates to an event")
            };
            let mut manager = HookManager::default().with_receipt_preparation(Arc::new(
                HubReceiptPreparation::new(Arc::clone(pool), Arc::new(chrono::Utc::now)),
            ));
            let mut admitted = normalize(LOCAL_SESSION)?;
            assert_eq!(admitted.source, SessionSource::Agy);
            assert_eq!(admitted.event_type.as_str(), row["expect"]["event_type"]);
            assert!(composition.rules.outcome_snapshot().is_empty());
            let response = dispatch_delivery(
                composition,
                &mut manager,
                &mut admitted,
                Instant::now() + REPLAY_DEADLINE,
                Some("recorded-agy-post-invocation-local"),
            )
            .await?;
            assert_eq!(
                Value::Object(adapter.translate_response(hook, response)?),
                row["expect"]["native_output"]
            );
            assert_eq!(
                std::mem::take(&mut *fixture.steps.lock().unwrap()),
                [
                    ReplayStep::LifecycleObservation(
                        HookEventType::AfterAgent,
                        ObservationKind::Interrupt,
                    ),
                    ReplayStep::LifecycleObservation(
                        HookEventType::AfterAgent,
                        ObservationKind::TaskBindings,
                    ),
                    ReplayStep::LifecycleObservation(
                        HookEventType::AfterAgent,
                        ObservationKind::Plan,
                    ),
                    ReplayStep::LifecycleObservation(
                        HookEventType::AfterAgent,
                        ObservationKind::ClaimedTasks,
                    ),
                    ReplayStep::EventHandler(HookEventType::AfterAgent),
                    ReplayStep::Broadcast(HookEventType::AfterAgent),
                ]
            );
            let outcomes = composition.rules.outcome_snapshot();
            assert_eq!(
                outcomes,
                [(
                    "after_agent".to_owned(),
                    OutcomeCounts {
                        zero_match: 1,
                        ..OutcomeCounts::default()
                    }
                )]
                .into()
            );

            let mut foreign = normalize(FOREIGN_SESSION)?;
            assert!(matches!(
                dispatch_delivery(
                    composition,
                    &mut manager,
                    &mut foreign,
                    Instant::now() + REPLAY_DEADLINE,
                    Some("recorded-agy-post-invocation-foreign"),
                )
                .await,
                Err(DispatchError::CallerScopeRefused)
            ));
            assert_eq!(composition.rules.outcome_snapshot(), outcomes);
            assert!(fixture.steps.lock().unwrap().is_empty());
            let persisted = pool
                .get()
                .await?
                .query(
                    "SELECT session_id, variables FROM session_variables WHERE session_id IN ($1, $2)",
                    &[&LOCAL_SESSION, &FOREIGN_SESSION],
                )
                .await?;
            assert_eq!(persisted.len(), 1);
            assert_eq!(persisted[0].try_get::<_, Uuid>(0)?, LOCAL_SESSION);
            let variables: Value = persisted[0].try_get(1)?;
            assert_eq!(variables["_gobby_feedback_survey_active"], json!(false));
            Ok(())
        },
    )
}

struct GrokReplayPreparation<'a>(ComposedPreparationOwner<'a>);

impl StartupRegistration for GrokReplayPreparation<'_> {
    fn read_mark<'a>(
        &'a self,
        key: StartupKey<'a>,
    ) -> BoxFut<'a, Result<Option<StartupMark>, DispatchError>> {
        self.0.read_mark(key)
    }

    fn register<'a>(
        &'a self,
        key: StartupKey<'a>,
        event: &'a HookEvent,
        mark: Option<StartupMark>,
    ) -> BoxFut<'a, Result<BindingRow, DispatchError>> {
        self.0.register(key, event, mark)
    }

    fn delete_mark<'a>(&'a self, key: StartupKey<'a>) -> BoxFut<'a, Result<(), DispatchError>> {
        self.0.delete_mark(key)
    }
}

impl PreparationOwner for GrokReplayPreparation<'_> {
    fn select<'a>(
        &'a self,
        event: &'a HookEvent,
        scope: EpochScope,
        how: Selection<'a>,
    ) -> BoxFut<'a, Result<SelectedSession, DispatchError>> {
        match how {
            // The isolated fixture has no cached mapping, child, or prior session to recover.
            Selection::ProjectCache(_)
            | Selection::Mapping
            | Selection::NativeGrokChild
            | Selection::Recover
            | Selection::Compact => Box::pin(async { Ok(SelectedSession::Miss) }),
            _ => self.0.select(event, scope, how),
        }
    }

    fn effect<'a>(
        &'a self,
        event: &'a mut HookEvent,
        scope: EpochScope,
        session: Option<&'a BoundSession>,
        effect: PreparationEffect,
    ) -> BoxFut<'a, Result<Option<HookResponse>, DispatchError>> {
        self.0.effect(event, scope, session, effect)
    }

    fn reconcile<'a>(&'a self, event: &'a mut HookEvent) -> BoxFut<'a, Result<(), DispatchError>> {
        self.0.reconcile(event)
    }

    fn tool_classes<'a>(
        &'a self,
        event: &'a HookEvent,
    ) -> BoxFut<'a, Result<ToolClassPolicy, DispatchError>> {
        self.0.tool_classes(event)
    }
}

struct GrokReplayActivation<'a> {
    rows: &'a HookRows<'a>,
    rules: &'a dyn RuleDriver,
}

impl DeferredMaterialization for GrokReplayActivation<'_> {
    fn has_deferred_help_activation<'a>(&'a self, _: &'a HookEvent) -> BoxFut<'a, bool> {
        Box::pin(async { false })
    }

    fn activate<'a>(
        &'a self,
        event: &'a mut HookEvent,
        binding: Option<&'a SessionBinding>,
        deadline: Instant,
    ) -> BoxFut<'a, Result<Option<HookResponse>, HandlerError>> {
        Box::pin(async move {
            assert_eq!(event.source, SessionSource::Grok);
            assert_eq!(event.event_type, HookEventType::BeforeTool);
            let row = self
                .rows
                .find_by_external_id(HookExternalSession {
                    external_id: &event.session_id,
                    source: event.source.as_str(),
                    project_id: Some(PROJECT),
                    session_type: None,
                })
                .await
                .expect("read the registered Grok session")
                .expect("activation follows session registration");
            assert_eq!(row.machine_id, HUB);
            assert_eq!(row.project_id, PROJECT);
            assert_eq!(event.metadata["_platform_session_id"], json!(row.id));

            let mut data = serde_json::Map::from_iter([("source".into(), json!("startup"))]);
            for key in ["cwd", "transcript_path", "terminal_context"] {
                if let Some(value) = event.data.get(key) {
                    data.insert(key.into(), value.clone());
                }
            }
            let mut startup = HookEvent {
                event_type: HookEventType::SessionStart,
                session_id: event.session_id.clone(),
                source: event.source,
                timestamp: event.timestamp,
                data,
                machine_id: Some(row.machine_id.to_string()),
                cwd: event.cwd.clone(),
                user_id: None,
                project_id: Some(row.project_id.to_string()),
                task_id: None,
                workflow_id: None,
                metadata: serde_json::Map::from_iter([
                    ("_platform_session_id".into(), json!(row.id)),
                    ("_synthetic_session_start".into(), json!(true)),
                ]),
                lifecycle: Default::default(),
            };
            let outcome = self
                .rules
                .evaluate(DriverInput {
                    event: &mut startup,
                    supports_model_context: false,
                    session_id: Some(row.id),
                    session_binding: binding.cloned(),
                    project: PassProject::Project(row.project_id),
                    checkout_origin: EpochScope::Local,
                    tool_classes: &ToolClassPolicy::default(),
                    deadline,
                    admission: &mut Release,
                    ownership: None,
                    session_queries: None,
                    task_queries: None,
                })
                .await
                .expect("evaluate the synthetic Grok SessionStart");
            event.metadata.insert(
                "_startup_context".into(),
                json!(outcome.response.context_contributors()),
            );
            Ok(None)
        })
    }

    fn report_activation_error(&self, error: &HandlerError) {
        panic!("unexpected Grok startup activation error: {error}");
    }

    fn report_flush_error(&self, error: &PendingContextError) {
        panic!("unexpected Grok startup context flush error: {error}");
    }
}

async fn dispatch_grok_startup_replay(
    composition: &HookDispatchComposition<'_>,
    manager: &mut HookManager,
    event: &mut HookEvent,
) -> Result<HookResponse, DispatchError> {
    let caller = Some(HookCallerScope::Project {
        caller_project: PROJECT,
        admitted_project: Some(PROJECT),
    });
    let scope = EpochScope::Local;
    let deadline = Instant::now() + REPLAY_DEADLINE;
    composition
        .check_explicit_session_scope(event, scope, caller)
        .await?;
    let hub_machine = composition.hub_machine.to_string();
    let owner = GrokReplayPreparation(
        ComposedPreparationOwner::new(
            HookPreparationOwner::new(
                composition.pool,
                composition.rows,
                composition.coordinator,
                composition.hub_machine,
                composition.project,
            ),
            composition.remaining_preparation,
        )
        .with_receipt_inbox(composition.receipt_inbox),
    );
    let managed = ManagedResumeOwner::new(composition.pool, &HubRuns, composition.worker);
    let sessions = CoordinatedPreparation {
        coordinator: composition.coordinator,
        hub_machine: &hub_machine,
        owner: &owner,
        terminal: composition.terminal,
        managed: &managed,
        refs: composition.refs,
    };
    let grok = GrokPendingOwner::new(composition.pool);
    let ports = DispatchPorts {
        route: HookRoute::Terminal,
        project_reads: composition.project_reads,
        hub_machine: &hub_machine,
        health: composition.health,
        transcript: composition.transcript,
        sessions: &sessions,
        deferred: composition.deferred,
        handlers: composition.handlers,
        grok: &grok,
        rules: composition.rules,
        discovery: None,
        observers: composition.observers,
        webhooks: composition.webhooks,
    };
    let delivery = AdmittedDelivery {
        event,
        receipt_delivery_id: None,
        scope,
        caller,
        received_at: OffsetDateTime::UNIX_EPOCH,
        deadline,
        admission: &mut Release,
    };
    tokio::time::timeout_at(deadline.into(), manager.dispatch(&ports, delivery))
        .await
        .unwrap_or(Err(DispatchError::Rule(DriverError::DeadlineExceeded)))
}

#[test]
fn dormant_dispatch_runs_grok_synthetic_start_once() -> Result<()> {
    use HookEventType::{BeforeTool, Notification, SessionStart};
    use ReplayStep::{Broadcast, EventHandler, Pass, ReceiptSettlement};

    let corpus: Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/contracts/adapters/cases/grok.json"
    )))?;
    let tool = recorded_case(&corpus, "grok-in-pre_tool_use")?;
    let notification = recorded_case(&corpus, "grok-in-notification")?;
    let external = Uuid::from_u128(308).to_string();
    let lookup = HookExternalSession {
        external_id: &external,
        source: SessionSource::Grok.as_str(),
        project_id: Some(PROJECT),
        session_type: None,
    };

    with_replay(tool, async |composition, fixture, checkout| {
        let activation = GrokReplayActivation {
            rows: composition.rows,
            rules: composition.rules,
        };
        let composition = &HookDispatchComposition {
            deferred: &activation,
            ..*composition
        };
        fixture.trace_compaction.store(true, Ordering::Relaxed);
        let root = checkout.to_str().context("UTF-8 temporary checkout")?;
        let adapter = GrokAdapter::new(EpochScope::Local);
        let local = LocalCheckout::default();
        let mut backend = ScriptedCheckout::default();
        let mut reads = CheckoutReads::new(EpochScope::Local, root, &local, &mut backend);
        let mut normalize = |row: &Value, external_id: &str, platform_id: Option<Uuid>| {
            let hook = row["hook_type"]
                .as_str()
                .context("recorded Grok hook type")?;
            let mut payload = row["payload"].clone();
            payload["sessionId"] = json!(external_id);
            payload["cwd"] = json!(root);
            payload["workspaceRoot"] = json!(root);
            payload["machine_id"] = json!(HUB);
            adapter
                .translate_event(
                    &AdapterDelivery {
                        source: "grok",
                        hook_type: hook,
                        key: None,
                        platform_session_id: platform_id.map(|id| id.to_string()),
                        enqueued_at: None,
                        input_data: payload,
                    },
                    &mut reads,
                    None,
                )?
                .context("the recorded Grok hook translates to an event")
        };
        let take_steps = || std::mem::take(&mut *fixture.steps.lock().unwrap());
        let mut manager = HookManager::default();
        assert!(
            composition
                .rows
                .find_by_external_id(lookup)
                .await?
                .is_none()
        );

        let mut passive = normalize(notification, &external, None)?;
        assert_eq!(passive.event_type, Notification);
        let response = dispatch_grok_startup_replay(composition, &mut manager, &mut passive)
            .await
            .context("dispatch passive Grok Notification before materialization")?;
        assert_eq!(response.context, None);
        assert!(
            composition
                .rows
                .find_by_external_id(lookup)
                .await?
                .is_none()
        );
        assert!(take_steps().is_empty());

        let mut foreign = normalize(tool, FOREIGN_EXTERNAL, Some(FOREIGN_SESSION))?;
        let refusal = dispatch_grok_startup_replay(composition, &mut manager, &mut foreign)
            .await
            .expect_err("dispatch Grok tool with an explicit foreign session must fail");
        assert_eq!(
            refusal,
            DispatchError::CallerScopeRefused,
            "foreign Grok tool refusal"
        );
        assert!(take_steps().is_empty());

        let mut first = normalize(tool, &external, None)?;
        assert_eq!(first.event_type, BeforeTool);
        assert!(!first.metadata.contains_key("_session_just_materialized"));
        first
            .data
            .insert("source_event_id".into(), json!("grok-first-tool"));
        let response = dispatch_grok_startup_replay(composition, &mut manager, &mut first)
            .await
            .expect("first admitted Grok tool runs deferred synthetic SessionStart");
        let row = composition
            .rows
            .find_by_external_id(lookup)
            .await?
            .context("first admitted tool registered the Grok session")?;
        assert_eq!(row.machine_id, HUB);
        assert_eq!(row.project_id, PROJECT);
        assert_eq!(first.metadata["_platform_session_id"], json!(row.id));
        assert_eq!(response.decision, HookDecision::Allow);
        let output = adapter.translate_response("pre_tool_use", response)?;
        assert_eq!(
            output["hookSpecificOutput"]["additionalContext"],
            json!(GROK_STARTUP_CONTEXT)
        );
        assert_eq!(
            take_steps(),
            [
                ReceiptSettlement,
                Pass(SessionStart),
                Pass(BeforeTool),
                EventHandler(BeforeTool),
                Broadcast(BeforeTool),
            ]
        );

        // A later direct hook has no envelope to redeliver unacknowledged context.
        let mut later = normalize(tool, &external, None)?;
        let response = dispatch_grok_startup_replay(composition, &mut manager, &mut later)
            .await
            .context("dispatch later Grok tool for the materialized session")?;
        assert_eq!(response.context, None);
        assert_eq!(later.metadata["_platform_session_id"], json!(row.id));
        assert_eq!(
            take_steps(),
            [
                ReceiptSettlement,
                Pass(BeforeTool),
                EventHandler(BeforeTool),
                Broadcast(BeforeTool),
            ]
        );
        Ok(())
    })
}
