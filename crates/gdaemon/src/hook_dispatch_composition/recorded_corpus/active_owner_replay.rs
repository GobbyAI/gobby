use std::collections::BTreeSet;

use gobby_core::family::{ConfigEpoch, config_channel};
use gobby_ingress::adapters::codex::CodexAdapter;
use gobby_sessions::activity_pulse::ActivityPulse;
use gobby_workflows::engine::{
    driver::OutcomeSnapshot, lifecycle::StepVerdict, observers::NativeObservers,
};
use tokio::sync::Semaphore;

use super::*;
use crate::{
    front_door::hook_runtime::{
        observer_host::{ComposedObserverReads, ObserverHost},
        policy::UnboundActivation,
    },
    hook_dispatch_composition::DormantHookOwners,
    hook_preparation_composition::test_processor,
    nodes::hooks::codex_observations::SessionCodexObservations,
};

macro_rules! corpus_file {
    ($path:literal) => {
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/contracts/pipeline/",
            $path
        ))
    };
}

const RETIRED: [&str; 2] = ["codex-pre-model-request", "codex-post-model-request"];

#[test]
fn dormant_dispatch_replays_all_active_pipeline_cases() -> Result<()> {
    let manifest: Value = serde_json::from_str(corpus_file!("manifest.json"))?;
    let files = [
        corpus_file!("cases/edge.json"),
        corpus_file!("cases/failures.json"),
        corpus_file!("cases/handlers.json"),
        corpus_file!("cases/session_start.json"),
    ];
    let mut ids = BTreeSet::new();
    let mut retired = BTreeSet::new();
    let mut counts = [0; 3];
    let mut setup_count = 0;
    for file in files {
        let corpus: Value = serde_json::from_str(file)?;
        for row in corpus["cases"].as_array().context("recorded cases")? {
            let id = row["id"].as_str().context("case ID")?;
            if RETIRED.contains(&id) {
                anyhow::ensure!(retired.insert(id.to_owned()), "duplicate retired ID {id}");
                continue;
            }
            anyhow::ensure!(ids.insert(id.to_owned()), "duplicate active ID {id}");
            setup_count += row["setup"].as_array().context("ordered setup")?.len();
            // An assertion in a reused witness must not hide subsequent cases.
            let (owner, verdict, details) =
                match std::panic::catch_unwind(|| replay(row, &manifest)) {
                    Ok(Ok(receipt)) => receipt,
                    Ok(Err(error)) => ("replay harness", Verdict::Mismatch, format!("{error:#}")),
                    Err(_) => (
                        "replay harness",
                        Verdict::Mismatch,
                        "dispatch panicked".into(),
                    ),
                };
            counts[verdict as usize] += 1;
            println!("{id}\t{owner}\t{}\t{details}", verdict.label());
        }
    }
    anyhow::ensure!(retired == RETIRED.map(String::from).into_iter().collect());
    anyhow::ensure!(
        ids.len() == 66 && setup_count == 123,
        "corpus inventory drift"
    );
    anyhow::ensure!(
        counts[0] == ids.len(),
        "active replay: {} match, {} mismatch, {} no native owner; {setup_count} recorded setup deliveries",
        counts[0],
        counts[1],
        counts[2]
    );
    Ok(())
}

#[derive(Clone, Copy)]
enum Verdict {
    Match,
    Mismatch,
    NoNativeOwner,
}

impl Verdict {
    fn label(self) -> &'static str {
        match self {
            Self::Match => "match",
            Self::Mismatch => "mismatch",
            Self::NoNativeOwner => "no native owner",
        }
    }
}

fn setup_delivery(case: &Value, step: &Value) -> Result<Value> {
    let mut inherited = case.as_object().context("recorded case")?.clone();
    inherited.remove("event");
    inherited.remove("payload");
    inherited.extend(step.as_object().context("recorded setup delivery")?.clone());
    Ok(Value::Object(inherited))
}

fn identity(row: &Value) -> Result<(&str, &str)> {
    let (source, external) = match row.get("event") {
        Some(event) => (&event["source"], &event["session_id"]),
        None => {
            let source = &row["source"];
            let key = match source.as_str() {
                Some("grok") => "sessionId",
                Some("agy") => "conversationId",
                _ => "session_id",
            };
            (source, &row["payload"][key])
        }
    };
    Ok((
        source.as_str().context("recorded source")?,
        external.as_str().context("recorded external session")?,
    ))
}

fn replay(row: &Value, manifest: &Value) -> Result<(&'static str, Verdict, String)> {
    if row["scenario"] == "node_session_missing_row" {
        return Ok((
            "none",
            Verdict::NoNativeOwner,
            "node front-door session lookup precedes this admitted composition".into(),
        ));
    }
    let (_, external) = identity(row)?;
    let setup = row["setup"].as_array().context("recorded setup")?;
    let mut seed_row = row.clone();
    // Reuse the isolated project, machine and rule seed. Startup owns the local session.
    seed_row["source"] = json!("claude");
    seed_row["payload"] = json!({"session_id": external});
    with_replay_lifecycle(
        &seed_row,
        |ports| ports,
        async |composition, fixture, checkout, pool| {
            pool.get()
                .await?
                .execute("DELETE FROM sessions WHERE id = $1", &[&LOCAL_SESSION])
                .await?;
            let checkout = checkout.canonicalize()?;
            let (_publisher, config) = config_channel(ConfigEpoch::unpublished());
            let owners = ReplayOwners {
                bindings: Arc::new(ComposedObserverReads::new(
                    Arc::clone(pool),
                    HUB,
                    ObserverHost {
                        user_home: checkout.clone(),
                        archive_dir: checkout.join("archives"),
                        transcript_permits: Arc::new(Semaphore::new(1)),
                        config,
                    },
                )),
                pulse: ActivityPulse::default(),
            };
            let ports = Arc::new(UnboundRulePorts);
            let lifecycle = NativeLifecycle::new(
                Arc::new(NativeObservers::new(owners.bindings.clone())),
                ports.clone(),
                ports.clone(),
                ports,
            );
            let rules = NativeRuleDriver::new(
                HubRuleSource::new(Arc::clone(pool)),
                OwnedHubDriverStore::new(Arc::clone(pool), HUB),
                hook_definition_reads(Arc::clone(pool)),
                Arc::new(lifecycle),
            );
            let rules = ObservedRulePass {
                driver: &rules,
                trace: &fixture.steps,
            };
            let handlers = ObservedHandlerBoundary(&fixture.steps);
            let composition = HookDispatchComposition {
                handlers: &handlers,
                rules: &rules,
                ..*composition
            };
            let mut manager = HookManager::default().with_receipt_preparation(Arc::new(
                HubReceiptPreparation::new(Arc::clone(pool), Arc::new(chrono::Utc::now)),
            ));
            let mut setup_bound = 0;
            let mut setup_errors = Vec::new();
            for (index, step) in setup.iter().enumerate() {
                let delivery = setup_delivery(row, step)?;
                let receipt_id = format!("active-corpus-setup-{index}");
                match deliver(
                    &composition,
                    fixture,
                    &owners,
                    &mut manager,
                    &checkout,
                    &delivery,
                    &receipt_id,
                )
                .await
                {
                    Ok(observed) if observed.error.is_none() => {
                        setup_bound += usize::from(observed.session_bound);
                    }
                    Ok(observed) => setup_errors
                        .push(format!("{index}: {}", observed.error.unwrap_or_default())),
                    Err(error) => setup_errors.push(format!("{index}: {error}")),
                }
                // Setup is delivered in order, outside the target's trace.
                fixture.steps.lock().unwrap().clear();
            }

            let observed = deliver(
                &composition,
                fixture,
                &owners,
                &mut manager,
                &checkout,
                row,
                "active-corpus-target",
            )
            .await?;
            let trace = std::mem::take(&mut *fixture.steps.lock().unwrap());
            let rule_ran = trace.iter().any(|step| matches!(step, ReplayStep::Pass(_)));
            let handler_ran = trace.iter().any(|step| {
                matches!(
                    step,
                    ReplayStep::EventHandler(_) | ReplayStep::EndHandler(_)
                )
            });
            let expected = row.get("correct").unwrap_or(&row["expect"]);
            let owner = if rule_ran {
                "native rule driver"
            } else if observed.activity_pulse {
                "native activity pulse"
            } else if observed.session_bound {
                "native session preparation"
            } else {
                "native adapter or direct dispatch"
            };
            let failure = row["failure_target"].as_str();
            let unread =
                failure.is_some_and(|name| manifest["unread_collaborators"].get(name).is_some());
            let expected_trace = expected["collaborator_calls"]
                .as_array()
                .context("recorded trace")?;
            let trace_len = expected_trace.len();
            let required_collaborators: BTreeSet<&str> = expected_trace
                .iter()
                .filter_map(|call| call["collaborator"].as_str())
                .collect();
            let trace_proved = expected_trace.is_empty()
                && trace.iter().all(|step| matches!(step, ReplayStep::Pass(_)));
            let wrong_event = expected["event_type"] != observed.event_type;
            let wrong_response = expected["response"] != observed.response;
            let wrong_output = expected["native_output"] != observed.output;
            let wrong_error = expected["raised"].is_string() != observed.error.is_some();
            let rule_block_case = row["scenario"] == "rule_block_short_circuit";
            let native_rule_answer = rule_block_case && rule_ran;
            let wrong_handler_order = native_rule_answer && handler_ran;
            let setup_proved = setup_bound == setup.len() && setup_errors.is_empty();
            let verdict = if wrong_event
                || wrong_handler_order
                || (native_rule_answer && (wrong_response || wrong_output || wrong_error))
            {
                Verdict::Mismatch
            } else if trace_proved && setup_proved && native_rule_answer && observed.error.is_none()
            {
                Verdict::Match
            } else {
                Verdict::NoNativeOwner
            };
            let gap = match failure {
                Some(name) if unread => {
                    format!("{name} is unreachable in Python; healthy native trace still required")
                }
                Some(name) => format!("fault owner {name} lacks an isolated native injection"),
                None if native_rule_answer => {
                    "native rule answered; full collaborator trace remains unproved".into()
                }
                None => "handler, observer or webhook coverage remains unproved".into(),
            };
            Ok((
                owner,
                verdict,
                format!(
                    "{gap}; {setup_bound}/{} setup deliveries bound to native session; setup errors={setup_errors:?}; native activity pulse={}; expected trace steps={trace_len} from {required_collaborators:?}; observed dispatch order (Pass and RuleError native, other entries fixture)={trace:?}; differences event={wrong_event}, response={wrong_response}, native_output={wrong_output}, raised={wrong_error}, handler_order={wrong_handler_order}; dispatch error={:?}",
                    setup.len(),
                    observed.activity_pulse,
                    observed.error
                ),
            ))
        },
    )
}

async fn bound_session(
    composition: &HookDispatchComposition<'_>,
    source: &str,
    external: &str,
) -> Result<Option<Uuid>> {
    let local = composition
        .rows
        .find_by_external_id(HookExternalSession {
            external_id: external,
            source,
            project_id: Some(PROJECT),
            session_type: None,
        })
        .await?;
    Ok(local
        .filter(|row| row.machine_id == HUB && row.project_id == PROJECT)
        .map(|row| row.id))
}

struct Observation {
    event_type: Value,
    response: Value,
    output: Value,
    error: Option<String>,
    activity_pulse: bool,
    session_bound: bool,
}

struct ReplayOwners {
    bindings: Arc<ComposedObserverReads>,
    pulse: ActivityPulse,
}

async fn deliver(
    composition: &HookDispatchComposition<'_>,
    fixture: &ReplayPorts,
    owners: &ReplayOwners,
    manager: &mut HookManager,
    checkout: &Path,
    row: &Value,
    receipt_id: &str,
) -> Result<Observation> {
    let (source, external) = identity(row)?;
    let platform_id = bound_session(composition, source, external).await?;
    let root = checkout.to_str().context("temporary checkout path")?;
    let hook = row["hook_type"].as_str().unwrap_or_default();
    let local = LocalCheckout::default();
    let mut backend = ScriptedCheckout::default();
    let mut reads = CheckoutReads::new(EpochScope::Local, root, &local, &mut backend);
    let roots = TranscriptRoots {
        transcript_roots: &[],
        archive_dir: checkout,
    };
    let codex_observations =
        SessionCodexObservations::from_session(EpochScope::Local, HUB, None, &roots);
    let direct = row.get("event");
    let mut event = if let Some(event) = direct {
        let mut data = event["data"]
            .as_object()
            .context("direct event data")?
            .clone();
        data.insert("cwd".into(), json!(root));
        HookEvent {
            event_type: HookEventType::from_wire(
                event["type"].as_str().context("direct event type")?,
            )
            .context("native direct event type")?,
            source: SessionSource::from_wire(source).context("native direct event source")?,
            session_id: external.to_owned(),
            timestamp: OffsetDateTime::UNIX_EPOCH,
            data,
            machine_id: Some(HUB.to_string()),
            cwd: Some(root.to_owned()),
            user_id: None,
            project_id: None,
            task_id: None,
            workflow_id: None,
            metadata: platform_id.map_or_else(Map::new, |id| {
                Map::from_iter([("_platform_session_id".into(), json!(id))])
            }),
            lifecycle: Default::default(),
        }
    } else {
        let mut payload = row["payload"].clone();
        for field in ["transcript_path", "workspaceRoot"] {
            if let Some(path) = payload[field].as_str() {
                payload[field] = json!(path.replace("<project>", root));
            }
        }
        payload["machine_id"] = json!(HUB);
        if source == "agy" {
            set_agy_checkout(&mut payload, root)?;
        } else {
            payload["cwd"] = json!(root);
        }
        let delivery = AdapterDelivery {
            source,
            hook_type: hook,
            key: None,
            platform_session_id: platform_id.map(|id| id.to_string()),
            enqueued_at: None,
            input_data: payload,
        };
        let translated = match source {
            "claude" => ClaudeAdapter::new(hook, EpochScope::Local, &mut reads)
                .translate_to_hook_event(&delivery)
                .map_err(|error| anyhow::anyhow!("{error}"))?,
            "codex" => CodexAdapter::new(hook, EpochScope::Local, &mut reads, &codex_observations)
                .translate_to_hook_event(&delivery)
                .map_err(|error| anyhow::anyhow!("{error}"))?,
            "grok" => {
                GrokAdapter::new(EpochScope::Local).translate_event(&delivery, &mut reads, None)?
            }
            "agy" => AgyAdapter::new(EpochScope::Local, Default::default(), fixture)
                .translate_event::<_, Cursor<&[u8]>>(&delivery, &mut reads, None)?,
            other => anyhow::bail!("no native recording adapter for {other}"),
        };
        translated.context("adapter delivered no native event")?
    };

    let event_type = json!(event.event_type.as_str());
    let session = platform_id.map(|id| id.to_string());
    let previous_pulse = session.as_deref().and_then(|id| owners.pulse.last(id));
    let processor = test_processor(
        checkout.to_path_buf(),
        HUB,
        platform_id.into_iter().collect(),
    );
    let response = composition
        .dispatch_with_owners(
            manager,
            AdmittedDelivery {
                event: &mut event,
                receipt_delivery_id: Some(receipt_id),
                scope: EpochScope::Local,
                caller: Some(HookCallerScope::Project {
                    caller_project: PROJECT,
                    admitted_project: Some(PROJECT),
                }),
                received_at: OffsetDateTime::UNIX_EPOCH,
                deadline: Instant::now() + Duration::from_secs(5),
                admission: &mut Release,
            },
            DormantHookOwners {
                processor: &processor,
                activity_pulse: &owners.pulse,
                native_bindings: owners.bindings.as_ref(),
                activation: &UnboundActivation,
            },
        )
        .await;
    let activity_pulse = session.as_deref().and_then(|id| owners.pulse.last(id)) != previous_pulse;
    let session_bound = event
        .metadata
        .get("_platform_session_id")
        .and_then(Value::as_str)
        .and_then(|id| Uuid::parse_str(id).ok())
        .zip(bound_session(composition, source, external).await?)
        .is_some_and(|(observed, persisted)| observed == persisted);
    let response = match response {
        Ok(response) => response,
        Err(error) => {
            return Ok(Observation {
                event_type,
                response: json!({}),
                output: Value::Null,
                error: Some(error.to_string()),
                activity_pulse,
                session_bound,
            });
        }
    };
    let projected = project_response(&response);
    let output = if direct.is_some() {
        Value::Null
    } else {
        Value::Object(match source {
            "claude" => ClaudeAdapter::new(hook, EpochScope::Local, &mut reads)
                .translate_from_hook_response(response)
                .map_err(|error| anyhow::anyhow!("{error}"))?,
            "codex" => CodexAdapter::new(hook, EpochScope::Local, &mut reads, &codex_observations)
                .translate_from_hook_response(response)
                .map_err(|error| anyhow::anyhow!("{error}"))?,
            "grok" => GrokAdapter::new(EpochScope::Local).translate_response(hook, response)?,
            "agy" => AgyAdapter::new(EpochScope::Local, Default::default(), fixture)
                .translate_response(hook, response)?,
            other => anyhow::bail!("no native output renderer for {other}"),
        })
    };
    Ok(Observation {
        event_type,
        response: projected,
        output,
        error: None,
        activity_pulse,
        session_bound,
    })
}

fn project_response(response: &HookResponse) -> Value {
    let mut fields = Map::new();
    if response.decision != HookDecision::Allow {
        fields.insert("decision".into(), json!(response.decision.as_str()));
    }
    for (key, value) in [
        ("reason", &response.reason),
        ("system_message", &response.system_message),
        ("context", &response.context),
    ] {
        if let Some(value) = value {
            fields.insert(key.into(), json!(value));
        }
    }
    let mut metadata = response.metadata.clone();
    metadata.remove("_gobby_delivery_receipt");
    for key in ["external_id", "machine_id", "project_id", "session_id"] {
        if let Some(value) = metadata.get_mut(key)
            && value
                .as_str()
                .and_then(|text| Uuid::parse_str(text).ok())
                .is_some()
        {
            *value = json!("<uuid>");
        }
    }
    if !metadata.is_empty() {
        fields.insert("metadata".into(), Value::Object(metadata));
    }
    Value::Object(fields)
}

struct ObservedRulePass<'a> {
    driver: &'a dyn RuleDriver,
    trace: &'a Mutex<Vec<ReplayStep>>,
}

impl RuleDriver for ObservedRulePass<'_> {
    fn evaluate<'a>(
        &'a self,
        input: DriverInput<'a>,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        Box::pin(async move {
            let event_type = input.event.event_type;
            let result = self.driver.evaluate(input).await;
            let step = match &result {
                Ok(_) => ReplayStep::Pass(event_type),
                Err(error) => ReplayStep::RuleError(event_type, *error),
            };
            self.trace.lock().unwrap().push(step);
            result
        })
    }

    fn outcome_snapshot(&self) -> OutcomeSnapshot {
        self.driver.outcome_snapshot()
    }
}

struct ObservedHandlerBoundary<'a>(&'a Mutex<Vec<ReplayStep>>);

impl HookHandlers for ObservedHandlerBoundary<'_> {
    fn has_handler(&self, _: HookEventType) -> bool {
        true
    }

    fn handle_session_start<'a>(
        &'a self,
        event: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<HookResponse, HandlerError>> {
        self.handle_event(event)
    }

    fn handle_session_end<'a>(
        &'a self,
        event: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<HookResponse, HandlerError>> {
        self.0
            .lock()
            .unwrap()
            .push(ReplayStep::EndHandler(event.event_type));
        Box::pin(async { Ok(HookResponse::default()) })
    }

    fn handle_event<'a>(
        &'a self,
        event: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<HookResponse, HandlerError>> {
        self.0
            .lock()
            .unwrap()
            .push(ReplayStep::EventHandler(event.event_type));
        Box::pin(async { Ok(HookResponse::default()) })
    }
}

// These supply inputs to the native rule lifecycle. Their fixture answers
// never count as native collaborator receipts.
struct UnboundRulePorts;

impl ToolEnforcement for UnboundRulePorts {
    fn agent<'a>(
        &'a self,
        _: EnforcementInput<'a>,
        _: bool,
    ) -> BoxFut<'a, Result<Option<EnforcementDenial>, DriverError>> {
        Box::pin(async { Ok(None) })
    }

    fn step<'a>(
        &'a self,
        _: EnforcementInput<'a>,
        _: Option<&'a mut dyn CheckoutHelpers>,
    ) -> BoxFut<'a, Result<StepVerdict, DriverError>> {
        Box::pin(async { Ok(StepVerdict::default()) })
    }
}

impl ProxyHooks for UnboundRulePorts {
    fn run<'a>(
        &'a self,
        _: &'a [DeferredProxyHook],
        _: &'a Map<String, Value>,
        _: ProxyContext<'a>,
    ) -> BoxFut<'a, Result<ProxyResult, DriverError>> {
        Box::pin(async { Err(DriverError::SeamUnavailable) })
    }
}

impl ProcessIdentity for UnboundRulePorts {
    fn token(&self) -> String {
        "recorded-native-corpus".into()
    }
}
