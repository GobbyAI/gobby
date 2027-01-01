use anyhow::{Context, Result};
use gobby_core::family::{
    ConfigEpoch, ContextParts, DegradedServices, Extensions, FamilyContext, config_channel,
};
use gobby_ingress::{
    adapter_execution::{AdapterExecution, AdmittedDelivery as AdapterAdmission},
    adapters::help_routing::{HelpRouting, SkillExpansion},
    envelope::Envelope,
    pipeline::receipt::{PreparedReceipt, ReceiptPreparation, ReceiptRequest},
    receipt_store::HubReceiptPreparation,
};
use gobby_sessions::model::SessionRow;
use gobby_workflows::engine::{
    driver::{DriverInput, OutcomeSnapshot, RuleDriver},
    lifecycle::{
        EnforcementDenial, EnforcementInput, NativeLifecycle, ProcessIdentity, ProxyContext,
        ProxyHooks, ProxyResult, StepVerdict, ToolEnforcement,
    },
    observers::{ObservationKind, ObserverResult, Observers},
    pass::{CheckoutHelpers, DeferredProxyHook, Outcome},
    receipt_effects::StagedEffects,
};
use serde_json::{Map, Value};

use super::*;
use crate::{
    front_door::{
        hook_execution::{
            HookExecution, ReceiptStore, RulePass,
            lanes::{LaneHandles, fixture_handles},
        },
        hook_runtime::policy::UnboundActivation,
    },
    hook_deferred_activation::{
        HubDeferredMaterialization, MaterializedActivation, TranscriptRederive, UnboundStep,
    },
    mcp::registry_hook::NativeToolsSlot,
    websocket::broker::{BroadcastBroker, BroadcastBrokerPublisher},
};

struct RecordedAfterTool;

impl DriverLifecycle for RecordedAfterTool {
    fn run<'a>(
        &'a self,
        context: LifecycleContext<'a>,
        pass: &'a mut dyn PassRunner,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        Box::pin(async move {
            assert_eq!(context.event.event_type, HookEventType::AfterTool);
            assert_eq!(context.session_id, Some(LOCAL_SESSION));
            assert_eq!(context.project, PassProject::Project(PROJECT));
            let decision = pass
                .evaluate(
                    &[RuleTriggerEvent::AfterTool],
                    &context.event.data,
                    context.variables,
                    &Default::default(),
                    PassMode::Full,
                )
                .await?;
            Ok(DriverOutcome {
                response: decision.response,
                eager_changes: decision.eager_changes,
                // The native rule supplies eager changes. This distinct staged value
                // is fixture input to the real receipt preparation and settlement owners.
                staged_effects: StagedEffects {
                    session_variables: Some(json!({(RECEIPT_VARIABLE): "committed"})),
                    ..StagedEffects::default()
                },
                outcome: decision.outcome,
                audit_records: Vec::new(),
                observed_claim_task_id: None,
            })
        })
    }
}

struct ReceiptLifecyclePorts;

impl Observers for ReceiptLifecyclePorts {
    fn observe<'a>(
        &'a self,
        _kind: ObservationKind,
        _event: &'a HookEvent,
        _variables: &'a Map<String, Value>,
        _session_id: Option<Uuid>,
    ) -> BoxFut<'a, ObserverResult> {
        Box::pin(async { ObserverResult::Unchanged })
    }
}

impl ToolEnforcement for ReceiptLifecyclePorts {
    fn agent<'a>(
        &'a self,
        _input: EnforcementInput<'a>,
        _base_merge_write: bool,
    ) -> BoxFut<'a, Result<Option<EnforcementDenial>, DriverError>> {
        Box::pin(async { Ok(None) })
    }

    fn step<'a>(
        &'a self,
        _input: EnforcementInput<'a>,
        _checkout: Option<&'a mut dyn CheckoutHelpers>,
    ) -> BoxFut<'a, Result<StepVerdict, DriverError>> {
        Box::pin(async { Ok(StepVerdict::default()) })
    }
}

impl ProxyHooks for ReceiptLifecyclePorts {
    fn run<'a>(
        &'a self,
        _hooks: &'a [DeferredProxyHook],
        _data: &'a Map<String, Value>,
        _context: ProxyContext<'a>,
    ) -> BoxFut<'a, Result<ProxyResult, DriverError>> {
        panic!("recorded receipt rule must not invoke proxy hooks")
    }
}

impl ProcessIdentity for ReceiptLifecyclePorts {
    fn token(&self) -> String {
        "receipt-replay".into()
    }
}

pub(crate) fn native_receipt_lifecycle() -> Arc<dyn DriverLifecycle> {
    let ports = Arc::new(ReceiptLifecyclePorts);
    Arc::new(NativeLifecycle::new(
        ports.clone(),
        ports.clone(),
        ports.clone(),
        ports,
    ))
}

pub(super) fn recorded_staged_case() -> Result<Value> {
    let delivery: Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/contracts/rules/cases/delivery.json"
    )))?;
    delivery["cases"]
        .as_array()
        .and_then(|cases| {
            cases
                .iter()
                .find(|case| case["id"] == "synthetic-onreceipt-stage")
        })
        .cloned()
        .context("recorded native on_receipt case")
}

struct ReceiptProbe {
    store: Option<HubReceiptPreparation>,
    requests: Mutex<Vec<(EpochScope, String, String, StagedEffects)>>,
    prepared: Mutex<Vec<PreparedReceipt>>,
}

impl ReceiptPreparation for ReceiptProbe {
    fn prepare<'a>(
        &'a self,
        request: ReceiptRequest<'a>,
    ) -> BoxFut<'a, Result<Option<PreparedReceipt>, DispatchError>> {
        Box::pin(async move {
            self.requests.lock().unwrap().push((
                request.scope,
                request.session_id.to_owned(),
                request.envelope_id.to_owned(),
                request.staged_effects.clone(),
            ));
            let store = self.store.as_ref().ok_or(DispatchError::SeamUnavailable)?;
            let receipt = store.prepare(request).await?;
            if let Some(receipt) = &receipt {
                self.prepared.lock().unwrap().push(receipt.clone());
            }
            Ok(receipt)
        })
    }
}

const DORMANT_DELIVERY_ID: &str = "recorded-dormant-native-receipt";

struct DeferredStartupFailure;

impl HelpRouting for DeferredStartupFailure {
    fn help_prefix(&self, _: &str) -> Option<String> {
        None
    }

    fn rewrite_skill_expansion(&self, _: &SkillExpansion<'_>) -> Option<String> {
        None
    }
}

impl TranscriptRederive for DeferredStartupFailure {
    fn rederive<'a>(
        &'a self,
        _: &'a HookEvent,
        _: &'a SessionRow,
    ) -> BoxFut<'a, Result<Option<String>, HandlerError>> {
        Box::pin(async { Ok(None) })
    }
}

impl MaterializedActivation for DeferredStartupFailure {
    fn activate<'a>(
        &'a self,
        _: &'a mut HookEvent,
        _: &'a SessionRow,
        _: Option<&'a str>,
        _: Instant,
    ) -> BoxFut<'a, Result<Vec<ContextPart>, HandlerError>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

impl RuleDriver for DeferredStartupFailure {
    fn evaluate<'a>(
        &'a self,
        input: DriverInput<'a>,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        Box::pin(async move {
            assert_eq!(input.event.event_type, HookEventType::SessionStart);
            assert_eq!(input.session_id, Some(LOCAL_SESSION));
            input.admission.release();
            Ok(DriverOutcome {
                response: HookResponse::default(),
                eager_changes: Map::new(),
                staged_effects: StagedEffects {
                    session_id: Some(json!(LOCAL_SESSION)),
                    session_variables: Some(json!({"fixture_startup_effect": true})),
                    ..Default::default()
                },
                outcome: Outcome::MatchedAllow,
                audit_records: Vec::new(),
                observed_claim_task_id: None,
            })
        })
    }

    fn outcome_snapshot(&self) -> OutcomeSnapshot {
        Default::default()
    }
}

impl Webhooks for DeferredStartupFailure {
    fn blocking<'a>(
        &'a self,
        event: &'a HookEvent,
        _: Instant,
    ) -> BoxFut<'a, Result<Option<HookResponse>, DispatchError>> {
        Box::pin(async move {
            assert_eq!(event.event_type, HookEventType::SessionStart);
            Err(DispatchError::SeamUnavailable)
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

#[test]
fn deferred_activation_error_prepares_staged_startup_effects() -> Result<()> {
    let database = database()?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Arc::new(Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-deferred-activation-receipt-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?);
            seed(&pool).await?;
            pool.get()
                .await?
                .execute(
                    "INSERT INTO session_variables (session_id, variables) VALUES ($1, $2)",
                    &[&LOCAL_SESSION, &json!({"_help_deferred_activation": true})],
                )
                .await?;

            let fixture = Fixture::default();
            let status: StatusSink = Arc::new(|_| {});
            let rows = HookRows::new(&pool, &status, None, HUB);
            let coordinator = SessionCoordinator::default();
            let (_worker_tx, worker_rx) = tokio::sync::watch::channel(None);
            let worker = WorkerOps::new(worker_rx);
            let startup = Arc::new(DeferredStartupFailure);
            let deferred = HubDeferredMaterialization {
                pool: Arc::clone(&pool),
                status: Arc::clone(&status),
                hub_machine: HUB,
                rules: startup.clone(),
                tools: Arc::new(NativeToolsSlot::default()),
                webhooks: startup.clone(),
                help: startup.clone(),
                body: startup.clone(),
                transcript: startup,
                agent_instructions: Arc::new(UnboundStep),
                startup_claim: Arc::new(UnboundStep),
            };
            let composition = HookDispatchComposition {
                mcp_registry: None,
                pool: &pool,
                rows: &rows,
                coordinator: &coordinator,
                hub_machine: HUB,
                project: PassProject::Project(PROJECT),
                worker: &worker,
                remaining_preparation: &fixture,
                receipt_inbox: None,
                terminal: &fixture,
                refs: None,
                project_reads: &fixture,
                health: &fixture,
                transcript: &UnboundCompactionReader,
                deferred: &deferred,
                handlers: &fixture,
                rules: &DeferredStartupFailure,
                observers: &fixture,
                webhooks: &fixture,
            };
            let probe = Arc::new(ReceiptProbe {
                store: Some(HubReceiptPreparation::new(
                    Arc::clone(&pool),
                    Arc::new(chrono::Utc::now),
                )),
                requests: Mutex::default(),
                prepared: Mutex::default(),
            });
            let manager = HookManager::default().with_receipt_preparation(probe.clone());
            let mut delivery = event(LOCAL_SESSION);
            let response = composition
                .dispatch(
                    &manager,
                    AdmittedDelivery {
                        event: &mut delivery,
                        receipt_delivery_id: Some(DORMANT_DELIVERY_ID),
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
                .await?;
            assert!(
                response
                    .reason
                    .as_deref()
                    .is_some_and(|reason| reason.starts_with("Handler error:"))
            );
            let requests = probe.requests.lock().unwrap().clone();
            assert_eq!(requests.len(), 1, "activation error must prepare a receipt");
            let (scope, session, envelope, effects) = &requests[0];
            assert_eq!(*scope, EpochScope::Local);
            assert_eq!(session, &LOCAL_SESSION.to_string());
            assert_eq!(envelope, DORMANT_DELIVERY_ID);
            assert_eq!(
                serde_json::to_value(effects)?,
                json!({
                    "session_id": LOCAL_SESSION,
                    "session_variables": {"fixture_startup_effect": true}
                })
            );
            let receipt = response.metadata["_gobby_delivery_receipt"]["receipt_id"]
                .as_str()
                .context("activation error receipt id")?;
            assert_eq!(
                receipt_state(&pool, Uuid::parse_str(receipt)?).await?.0,
                "prepared"
            );
            assert!(
                variables(&pool, LOCAL_SESSION)
                    .await?
                    .get("fixture_startup_effect")
                    .is_none()
            );
            Ok(())
        })
}

#[test]
fn dormant_manager_returns_the_single_receipt_for_native_staged_effects() -> Result<()> {
    dormant_native_receipt(false, |result, probe| {
        let response =
            result.expect("dormant manager must return the prepared native staged receipt");
        assert_eq!(response.decision, HookDecision::Allow);
        let prepared = probe.prepared.lock().unwrap();
        assert_eq!(prepared.len(), 1);
        let receipt = &prepared[0];
        assert_eq!(
            response.metadata["_gobby_delivery_receipt"],
            json!({
                "receipt_id": receipt.receipt_id,
                "original_envelope_id": DORMANT_DELIVERY_ID,
                "delivery_generation": receipt.delivery_generation,
            })
        );
    })
}

#[test]
fn dormant_manager_attempts_receipt_preparation_and_refuses_unprepared_effects() -> Result<()> {
    dormant_native_receipt(true, |result, probe| {
        assert_eq!(
            probe.requests.lock().unwrap().len(),
            1,
            "dormant manager must attempt receipt preparation exactly once before reporting refusal"
        );
        assert_eq!(result.unwrap_err(), DispatchError::SeamUnavailable);
        assert!(probe.prepared.lock().unwrap().is_empty());
    })
}

fn dormant_native_receipt(
    refuse: bool,
    check: impl FnOnce(Result<HookResponse, DispatchError>, &ReceiptProbe),
) -> Result<()> {
    let case = recorded_staged_case()?;
    let mut definition = case["rules"][0].clone();
    let name = definition
        .as_object_mut()
        .and_then(|rule| rule.remove("name"))
        .context("recorded staged rule name")?;
    let name = name.as_str().context("recorded staged rule name string")?;
    let database = database()?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Arc::new(Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-dormant-native-receipt-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?);
            seed(&pool).await?;
            insert_recorded_rule(&pool, name, &definition).await?;
            let driver = NativeRuleDriver::new(
                HubRuleSource::new(Arc::clone(&pool)),
                OwnedHubDriverStore::new(Arc::clone(&pool), HUB),
                hook_definition_reads(Arc::clone(&pool)),
                native_receipt_lifecycle(),
            );
            let fixture = Fixture::default();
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
                remaining_preparation: &fixture,
                receipt_inbox: None,
                terminal: &fixture,
                refs: None,
                project_reads: &fixture,
                health: &fixture,
                transcript: &UnboundCompactionReader,
                deferred: &UnboundDeferredMaterialization,
                handlers: &fixture,
                rules: &driver,
                observers: &fixture,
                webhooks: &fixture,
            };
            let probe = Arc::new(ReceiptProbe {
                store: (!refuse).then(|| {
                    HubReceiptPreparation::new(Arc::clone(&pool), Arc::new(chrono::Utc::now))
                }),
                requests: Mutex::default(),
                prepared: Mutex::default(),
            });
            let manager = HookManager::default().with_receipt_preparation(probe.clone());
            let mut delivery = before_tool(LOCAL_SESSION);
            delivery.data = serde_json::from_value(case["event"]["data"].clone())?;
            delivery.data.insert(
                "source_event_id".into(),
                json!("untrusted-provider-delivery-id"),
            );
            let result = composition
                .dispatch(
                    &manager,
                    AdmittedDelivery {
                        event: &mut delivery,
                        receipt_delivery_id: Some(DORMANT_DELIVERY_ID),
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
                .await;
            check(result, &probe);
            let receipt_id = probe
                .prepared
                .lock()
                .unwrap()
                .first()
                .map(|receipt| Uuid::parse_str(&receipt.receipt_id))
                .transpose()?;
            if let Some(receipt_id) = receipt_id {
                assert_eq!(receipt_state(&pool, receipt_id).await?.0, "prepared");
            }
            let requests = probe.requests.lock().unwrap().clone();
            assert_eq!(requests.len(), 1);
            let (scope, session_id, envelope_id, effects) = &requests[0];
            assert_eq!(*scope, EpochScope::Local);
            assert_eq!(session_id, &LOCAL_SESSION.to_string());
            assert_eq!(envelope_id, DORMANT_DELIVERY_ID);
            let recorded = &case["expect"]["on_receipt_payload"]["session_variables"];
            assert_eq!(effects.session_variables.as_ref(), Some(recorded));
            let persisted = variables(&pool, LOCAL_SESSION).await?;
            assert!(persisted.get("synthetic_staged").is_none());
            Ok(())
        })
}

async fn seed_recorded_rule(pool: &Pool, recorded: &Value, native: bool) -> Result<()> {
    let manifest: Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/contracts/v3/manifest.json"
    )))?;
    let name = "synthetic-hook-set_variable";
    let rule = manifest["startup"]["hooks"]["definitions"]["rules"]
        .as_array()
        .and_then(|rules| rules.iter().find(|rule| rule["name"] == name))
        .context("recorded synthetic AfterTool rule")?;
    let variables = &recorded["seed"][1]["principal"]["variables"];
    assert_eq!(variables["synthetic_vector"], "set_variable");
    let mut definition = rule["definition"].clone();
    if native {
        let case = recorded_staged_case()?;
        definition["effects"]
            .as_array_mut()
            .context("recorded AfterTool effects")?
            .push(case["rules"][0]["effects"][0].clone());
    }
    let client = pool.get().await?;
    client
        .execute(
            "INSERT INTO session_variables (session_id, variables) VALUES ($1, $2)",
            &[&LOCAL_SESSION, &variables],
        )
        .await?;
    drop(client);
    insert_recorded_rule(pool, name, &definition).await?;
    Ok(())
}

pub(super) async fn insert_recorded_rule(
    pool: &Pool,
    name: &str,
    definition: &Value,
) -> Result<()> {
    pool.get()
        .await?
        .execute(
            "INSERT INTO rule_definitions (id, name, priority, definition_json, enabled, tags, project_id)
             VALUES ($1, $2, 100, $3, true, '[\"default\"]'::jsonb, $4)",
            &[&Uuid::new_v4(), &name, definition, &PROJECT],
        )
        .await?;
    Ok(())
}

async fn execute_recorded_after_tool(
    pool: &Arc<Pool>,
    home: &Path,
    recorded: &Value,
    lifecycle: Arc<dyn DriverLifecycle>,
) -> Result<Value> {
    let mut extensions = Extensions::new();
    extensions.insert(RulePass {
        driver: Arc::new(NativeRuleDriver::new(
            HubRuleSource::new(Arc::clone(pool)),
            OwnedHubDriverStore::new(Arc::clone(pool), HUB),
            hook_definition_reads(Arc::clone(pool)),
            lifecycle,
        )),
        tools: Arc::new(NativeToolsSlot::default()),
        activation: Arc::new(UnboundActivation),
        composer: None,
    });
    extensions.insert(ReceiptStore(Arc::new(HubReceiptPreparation::new(
        Arc::clone(pool),
        Arc::new(chrono::Utc::now),
    ))));
    let publisher = Arc::new(BroadcastBrokerPublisher::new(BroadcastBroker::default()));
    extensions.insert(LaneHandles {
        comms_mirror_read: None,
        attached_speech: None,
        hub: HUB,
        ..fixture_handles(Arc::clone(pool), publisher)
    });
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let execution = HookExecution::new(FamilyContext::new(ContextParts {
        publisher: Arc::new(BroadcastBrokerPublisher::new(BroadcastBroker::default())),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(Arc::clone(pool)),
        config,
        home: home.to_path_buf(),
        degraded: DegradedServices::default(),
        config_publisher,
        startup: None,
        extensions,
    }));

    let request = &recorded["request"];
    let body = &request["body"];
    let mut input = body["input_data"].clone();
    input["session_id"] = json!(LOCAL_SESSION);
    input["machine_id"] = json!(HUB);
    input["cwd"] = json!(home);
    input.as_object_mut().unwrap().remove("terminal_context");
    let outcome = execution
        .execute(AdapterAdmission {
            envelope: Envelope {
                hook_type: body["hook_type"]
                    .as_str()
                    .context("recorded hook type")?
                    .to_owned(),
                source: body["source"]
                    .as_str()
                    .context("recorded hook source")?
                    .to_owned(),
                input_data: input,
                critical: false,
                enqueued_at: None,
                response_capability: body["response_capability"].clone(),
            },
            admitted_header: Some(
                request["headers"]["X-Gobby-Envelope-Id"]
                    .as_str()
                    .context("recorded envelope id")?
                    .to_owned(),
            ),
            live_decision_id: None,
            platform_session_id: Some(LOCAL_SESSION.to_string()),
            verified_agent: None,
            key_machine: None,
            agent_run: false,
            replayed: false,
            interaction_authority: None,
            peer: None,
            scope: EpochScope::Local,
            hub: Some(HUB),
            deadline: Instant::now() + Duration::from_secs(5),
            admission: Box::new(Release),
        })
        .await
        .map_err(|error| anyhow::anyhow!("recorded AfterTool execution failed: {error}"))?;
    Ok(Value::Object(outcome.response))
}

pub(super) fn before_tool(session: Uuid) -> HookEvent {
    let mut event = event(session);
    event.event_type = HookEventType::BeforeTool;
    event.data.insert("tool_name".into(), json!("Read"));
    event
}

async fn variables(pool: &Pool, session: Uuid) -> Result<Value> {
    Ok(pool
        .get()
        .await?
        .query_one(
            "SELECT variables FROM session_variables WHERE session_id = $1",
            &[&session],
        )
        .await?
        .try_get(0)?)
}

#[test]
fn recorded_after_tool_receipt_settles_staged_fixture_value_before_rules() -> Result<()> {
    assert_eq!(recorded_after_tool_receipt_round_trip(false)?, "committed");
    Ok(())
}

#[test]
fn recorded_after_tool_receipt_settles_native_staged_value_before_rules() -> Result<()> {
    let case = recorded_staged_case()?;
    assert_eq!(
        recorded_after_tool_receipt_round_trip(true)?,
        case["expect"]["on_receipt_payload"]["session_variables"]["synthetic_staged"]
    );
    Ok(())
}

fn recorded_after_tool_receipt_round_trip(native: bool) -> Result<Value> {
    let recorded: Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/contracts/v3/hooks_set_variable_applied.json"
    )))?;
    let database = database()?;
    let home = tempfile::tempdir()?;
    std::fs::write(home.path().join("machine_id"), HUB.to_string())?;
    let inbox = tempfile::tempdir()?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Arc::new(Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-recorded-receipt-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?);
            seed(&pool).await?;
            seed_recorded_rule(&pool, &recorded, native).await?;
            let (lifecycle, variable): (Arc<dyn DriverLifecycle>, &str) = if native {
                let case = recorded_staged_case()?;
                let effect = &case["rules"][0]["effects"][0];
                assert_eq!(effect["variable"], "synthetic_staged");
                assert_eq!(effect["delivery"], "on_receipt");
                (native_receipt_lifecycle(), "synthetic_staged")
            } else {
                (Arc::new(RecordedAfterTool), RECEIPT_VARIABLE)
            };
            let mut response =
                execute_recorded_after_tool(&pool, home.path(), &recorded, lifecycle).await?;
            let receipt = response["_gobby_delivery_receipt"].clone();
            let receipt_id: Uuid = serde_json::from_value(receipt["receipt_id"].clone())?;
            let original = receipt["original_envelope_id"]
                .as_str()
                .context("original envelope id")?;
            response["_gobby_delivery_receipt"]["receipt_id"] = json!("@uuid:1@");
            assert_eq!(response, recorded["response"]["body"]);
            let before = variables(&pool, LOCAL_SESSION).await?;
            assert_eq!(
                before["synthetic_seen"], true,
                "the native rule writes eagerly"
            );
            assert!(before.get(variable).is_none());
            let prepared = receipt_state(&pool, receipt_id).await?;
            assert_eq!(prepared.0, "prepared");

            let fixture = Arc::new(Fixture {
                receipt_variable: Some(variable),
                ..Fixture::default()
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
            assert_eq!(
                deliver_event(&composition, &mut manager, &mut before_tool(LOCAL_SESSION))
                    .await?
                    .decision,
                HookDecision::Allow
            );
            assert!(
                fixture
                    .seen
                    .lock()
                    .unwrap()
                    .contains(&Seen::ReceiptVariable(None))
            );
            assert_eq!(receipt_state(&pool, receipt_id).await?, prepared);

            let carrier = inbox.path().join(format!("{original}.json"));
            let ack = serde_json::to_vec(&json!({
                "schema_version": 1,
                "kind": "delivery-receipt",
                "receipt_id": receipt_id,
                "original_envelope_id": original,
                "delivery_generation": receipt["delivery_generation"],
            }))?;
            std::fs::write(&carrier, &ack)?;
            assert!(
                variables(&pool, LOCAL_SESSION)
                    .await?
                    .get(variable)
                    .is_none()
            );
            let observed = fixture.seen.lock().unwrap().len();
            assert!(matches!(
                deliver_event(
                    &composition,
                    &mut manager,
                    &mut before_tool(FOREIGN_SESSION)
                )
                .await,
                Err(DispatchError::CallerScopeRefused)
            ));
            assert_eq!(fixture.seen.lock().unwrap().len(), observed);
            assert_eq!(receipt_state(&pool, receipt_id).await?, prepared);

            assert_eq!(
                deliver_event(&composition, &mut manager, &mut before_tool(LOCAL_SESSION))
                    .await?
                    .decision,
                HookDecision::Allow
            );
            let staged = variables(&pool, LOCAL_SESSION).await?[variable].clone();
            assert!(
                fixture.seen.lock().unwrap()[observed..]
                    .contains(&Seen::ReceiptVariable(Some(staged.clone())))
            );
            let settled = receipt_state(&pool, receipt_id).await?;
            assert_eq!(settled.0, "acknowledged");

            std::fs::write(&carrier, &ack)?;
            assert_eq!(
                deliver_event(&composition, &mut manager, &mut before_tool(LOCAL_SESSION))
                    .await?
                    .decision,
                HookDecision::Allow
            );
            assert_eq!(receipt_state(&pool, receipt_id).await?, settled);
            Ok(staged)
        })
}
