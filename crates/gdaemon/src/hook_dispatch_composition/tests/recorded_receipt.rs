use anyhow::{Context, Result};
use gobby_core::family::{
    ConfigEpoch, ContextParts, DegradedServices, Extensions, FamilyContext, config_channel,
};
use gobby_ingress::{
    adapter_execution::{AdapterExecution, AdmittedDelivery as AdapterAdmission},
    envelope::Envelope,
    receipt_store::HubReceiptPreparation,
};
use gobby_workflows::engine::receipt_effects::StagedEffects;
use serde_json::Value;

use super::*;
use crate::{
    front_door::{
        hook_execution::{HookExecution, ReceiptStore, RulePass},
        hook_runtime::policy::UnboundActivation,
    },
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

async fn seed_recorded_rule(pool: &Pool, recorded: &Value) -> Result<()> {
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
    let client = pool.get().await?;
    client
        .execute(
            "INSERT INTO session_variables (session_id, variables) VALUES ($1, $2)",
            &[&LOCAL_SESSION, &variables],
        )
        .await?;
    client
        .execute(
            "INSERT INTO rule_definitions (id, name, priority, definition_json, enabled, tags, project_id)
             VALUES ($1, $2, 100, $3, true, '[\"default\"]'::jsonb, $4)",
            &[&Uuid::new_v4(), &name, &rule["definition"], &PROJECT],
        )
        .await?;
    Ok(())
}

async fn execute_recorded_after_tool(
    pool: &Arc<Pool>,
    home: &Path,
    recorded: &Value,
) -> Result<Value> {
    let mut extensions = Extensions::new();
    extensions.insert(RulePass {
        driver: Arc::new(NativeRuleDriver::new(
            HubRuleSource::new(Arc::clone(pool)),
            OwnedHubDriverStore::new(Arc::clone(pool), HUB),
            hook_definition_reads(Arc::clone(pool)),
            Arc::new(RecordedAfterTool),
        )),
        tool_classes: ToolClassPolicy::default(),
        activation: Arc::new(UnboundActivation),
    });
    extensions.insert(ReceiptStore(Arc::new(HubReceiptPreparation::new(
        Arc::clone(pool),
        Arc::new(chrono::Utc::now),
    ))));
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
            scope: EpochScope::Local,
            deadline: Instant::now() + Duration::from_secs(5),
            admission: Box::new(Release),
        })
        .await
        .map_err(|error| anyhow::anyhow!("recorded AfterTool execution failed: {error}"))?;
    Ok(Value::Object(outcome.response))
}

fn before_tool(session: Uuid) -> HookEvent {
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
            seed_recorded_rule(&pool, &recorded).await?;
            let mut response = execute_recorded_after_tool(&pool, home.path(), &recorded).await?;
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
            assert!(before.get(RECEIPT_VARIABLE).is_none());
            let prepared = receipt_state(&pool, receipt_id).await?;
            assert_eq!(prepared.0, "prepared");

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
            assert!(
                fixture.seen.lock().unwrap()[observed..]
                    .contains(&Seen::ReceiptVariable(Some(json!("committed"))))
            );
            assert_eq!(
                variables(&pool, LOCAL_SESSION).await?[RECEIPT_VARIABLE],
                "committed"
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
            Ok(())
        })
}
