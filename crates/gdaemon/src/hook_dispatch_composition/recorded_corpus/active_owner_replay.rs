mod webhook;

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use gobby_core::family::{ConfigEpoch, config_channel};
use gobby_ingress::adapters::codex::CodexAdapter;
use gobby_ingress::handlers::enrichment::ResponseEnricher;
use gobby_ingress::pipeline::project::resolve_project;
use gobby_ingress::pipeline::rules::HookDiscovery;
use gobby_ingress::sessions::startup_deferral::{
    record_deferred_startup, session_start_should_defer,
};
use gobby_sessions::activity_pulse::ActivityPulse;
use gobby_sessions::transcripts::paths::TranscriptFolders;
use gobby_workflows::engine::{
    driver::OutcomeSnapshot, lifecycle::StepVerdict, observers::NativeObservers,
};
use tokio::sync::Semaphore;

use self::{target_witnesses::ProjectResolverFault, webhook::NativeReplayWebhook};
use super::*;
use crate::{
    agent_workspaces::AgentWorkspaceBinding,
    front_door::hook_runtime::{
        observer_host::{ComposedObserverReads, ObserverHost},
        policy::UnboundActivation,
    },
    hook_deferred_activation::{
        HubDeferredMaterialization, HubMaterializedActivation, HubTranscriptRederive, UnboundStep,
        agent_instructions::HubAgentInstructions,
    },
    hook_dispatch_composition::DormantHookOwners,
    hook_preparation_composition::test_processor,
    hook_startup_registration::HookStartupRegistration,
    mcp::registry_hook::NativeToolsSlot,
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

mod collaborator_faults;
mod composer_replay;
mod target_witnesses;

const RETIRED: [&str; 2] = ["codex-pre-model-request", "codex-post-model-request"];

mod collaborator_trace;
mod collaborator_trace_lifecycle;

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
    let mut harness_errors = 0;
    let mut trace_cases = 0;
    let mut trace_calls = 0;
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
            let result = match std::panic::catch_unwind(|| {
                replay_inner(row, &manifest, false, collaborator_trace::tracks(row), None)
            }) {
                Ok(result) => result,
                Err(_) => Err(anyhow::anyhow!("dispatch panicked")),
            };
            match result {
                Ok(ReplayResult {
                    summary: (owner, verdict, details),
                    collaborator_trace,
                }) => {
                    if let Some(receipt) = collaborator_trace {
                        trace_cases += 1;
                        trace_calls += receipt.expected.len();
                    }
                    counts[verdict as usize] += 1;
                    println!("{id}\t{owner}\t{}\t{details}", verdict.label());
                }
                Err(error) => {
                    harness_errors += 1;
                    println!("{id}\treplay harness\tharness error\t{error:#}");
                }
            }
        }
    }
    anyhow::ensure!(retired == RETIRED.map(String::from).into_iter().collect());
    anyhow::ensure!(
        ids.len() == 66 && setup_count == 123,
        "corpus inventory drift"
    );
    println!(
        "active replay: {} match, {} mismatch, {} no native owner; {setup_count} recorded setup deliveries",
        counts[0], counts[1], counts[2]
    );
    anyhow::ensure!(
        harness_errors == 0,
        "active replay: {harness_errors} harness errors"
    );
    anyhow::ensure!(
        (trace_cases, trace_calls) == (20, 243),
        "collaborator trace inventory drift: {trace_cases} cases, {trace_calls} calls"
    );
    println!("collaborator trace: {trace_cases} cases, {trace_calls} recorded calls");
    Ok(())
}

#[test]
fn replay_accounts_for_consumed_fixture_startup_mark() -> Result<()> {
    let details = replay_first_prompt(true)?;
    assert!(
        details.contains("native mark indices=[], fixture mark indices=[0]"),
        "{details}"
    );
    Ok(())
}

#[test]
fn replay_accounts_for_consumed_native_startup_mark() -> Result<()> {
    let details = replay_first_prompt(false)?;
    assert!(
        details.contains("native mark indices=[0], fixture mark indices=[]"),
        "{details}"
    );
    Ok(())
}

fn replay_first_prompt(seed_fixture_startup_mark: bool) -> Result<String> {
    let manifest: Value = serde_json::from_str(corpus_file!("manifest.json"))?;
    let corpus: Value = serde_json::from_str(corpus_file!("cases/edge.json"))?;
    let case = corpus["cases"]
        .as_array()
        .context("recorded session start cases")?
        .iter()
        .find(|case| case["id"] == "claude-first-prompt-activates-deferred-session")
        .context("recorded first prompt case")?;
    let (_, _, details) = replay(case, &manifest, seed_fixture_startup_mark)?;
    assert!(
        !details.contains("first stop for full proof: native session binding missing"),
        "the target consumed the startup mark and bound the session: {details}"
    );
    assert!(
        details.contains("1 deferred setup"),
        "account for the deferred setup separately from bound deliveries: {details}"
    );
    Ok(details)
}

#[test]
fn hook_3_blocking_webhook_reaches_native_owner_and_renders_block() -> Result<()> {
    let manifest: Value = serde_json::from_str(corpus_file!("manifest.json"))?;
    let corpus: Value = serde_json::from_str(corpus_file!("cases/edge.json"))?;
    let case = super::recorded_case(&corpus, "claude-blocking-webhook-denies-tool")?;
    let (_, _, details) = replay(case, &manifest, false)?;
    assert!(
        details.contains("rendered dispatch output (fixture boundaries may contribute) = agree"),
        "the provider must receive the recorded block response: {details}"
    );
    assert!(
        details.contains("native blocking webhook requests=1"),
        "a real webhook endpoint must receive the blocking delivery: {details}"
    );
    assert!(details.contains("BlockingWebhook(BeforeTool)"));
    assert!(details.contains("WebhookDispatch(Block"));
    assert!(!details.contains("EventHandler(BeforeTool)"));
    Ok(())
}

#[test]
fn hook_3_recorded_worktree_create_renders_detached_block() -> Result<()> {
    let manifest: Value = serde_json::from_str(corpus_file!("manifest.json"))?;
    let corpus: Value = serde_json::from_str(corpus_file!("cases/handlers.json"))?;
    let case = super::recorded_case(&corpus, "claude-worktree-create")?;
    let (owner, _, details) = replay(case, &manifest, false)?;
    assert_eq!(owner, "native worktree create preflight");
    assert!(
        details.contains("rendered dispatch output (fixture boundaries may contribute) = agree"),
        "the provider must receive the recorded block response: {details}"
    );
    Ok(())
}

#[test]
fn hook_3_recorded_resolver_failure_propagates_from_the_native_resolver() -> Result<()> {
    let manifest: Value = serde_json::from_str(corpus_file!("manifest.json"))?;
    let corpus: Value = serde_json::from_str(corpus_file!("cases/failures.json"))?;
    let case = super::recorded_case(&corpus, "failing-resolve-project-id")?;
    let (owner, verdict, details) = replay(case, &manifest, false)?;
    assert_eq!(owner, "native project resolver", "{details}");
    assert!(matches!(verdict, Verdict::Match), "{details}");
    assert!(
        details.starts_with(
            "first stop for full proof: none: native resolve_project_id fault propagated \
             before dispatch;"
        ),
        "{details}"
    );
    assert!(
        details.contains("synthetic resolve_project_id outage"),
        "{details}"
    );
    assert!(
        details.contains("observed dispatch order (includes native and fixture boundaries)=[];"),
        "nothing dispatches after the resolver fault: {details}"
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

fn replay(
    row: &Value,
    manifest: &Value,
    seed_fixture_startup_mark: bool,
) -> Result<(&'static str, Verdict, String)> {
    Ok(replay_inner(row, manifest, seed_fixture_startup_mark, false, None)?.summary)
}

struct ReplayResult {
    summary: (&'static str, Verdict, String),
    collaborator_trace: Option<collaborator_trace::TraceReceipt>,
}

fn replay_with_trace(
    row: &Value,
    manifest: &Value,
    seed_fixture_startup_mark: bool,
) -> Result<ReplayResult> {
    replay_inner(row, manifest, seed_fixture_startup_mark, true, None)
}

fn replay_inner(
    row: &Value,
    manifest: &Value,
    seed_fixture_startup_mark: bool,
    capture_trace: bool,
    composer: Option<&composer_replay::ObservedComposer>,
) -> Result<ReplayResult> {
    if row["scenario"] == "node_session_missing_row" {
        return Ok(ReplayResult {
            summary: (
                "none",
                Verdict::NoNativeOwner,
                "node front-door session lookup precedes this admitted composition; owner \
                 witnessed at the door by \
                 a_claude_node_tool_with_no_session_row_is_refused_before_the_pass in \
                 crates/gdaemon/tests/hook_execution.rs"
                    .into(),
            ),
            collaborator_trace: None,
        });
    }
    let target_key = identity(row)?;
    let strict = composer.is_some_and(|composer| composer.strict);
    let (_, external) = target_key;
    let setup = row["setup"].as_array().context("recorded setup")?;
    let fault = if composer.is_some_and(composer_replay::ObservedComposer::replays_faults) {
        composer_replay::ReplayFault::from_row(row)?
    } else {
        None
    };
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
            if composer.is_some() {
                pool.get()
                    .await?
                    .execute(
                        "UPDATE projects SET name = 'synthetic-app' WHERE id = $1",
                        &[&PROJECT],
                    )
                    .await?;
            }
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
                        config: config.clone(),
                        native_failures: Default::default(),
                    },
                )),
                pulse: ActivityPulse::default(),
                seed_fixture_startup_mark,
                composer,
                fault: fault.as_ref(),
                pool: Arc::clone(pool),
            };
            let ports = Arc::new(UnboundRulePorts);
            let lifecycle = NativeLifecycle::new(
                Arc::new(NativeObservers::new(owners.bindings.clone())),
                ports.clone(),
                ports.clone(),
                ports,
            );
            let driver: Arc<dyn RuleDriver> = Arc::new(NativeRuleDriver::new(
                HubRuleSource::new(Arc::clone(pool)),
                OwnedHubDriverStore::new(Arc::clone(pool), HUB),
                hook_definition_reads(Arc::clone(pool)),
                Arc::new(lifecycle),
            ));
            let activation_ports = Arc::new(ReplayPorts::default());
            let recorder = Arc::new(collaborator_trace::Recorder::default());
            let deferred_webhooks: Arc<dyn Webhooks> = if capture_trace || strict {
                Arc::new(collaborator_trace::ObservedWebhooks {
                    inner: crate::hook_webhooks::HookWebhooks::new(config),
                    trace: capture_trace.then(|| recorder.clone()),
                })
            } else {
                activation_ports.clone()
            };
            let observed_fixture = collaborator_trace::ObservedFixture {
                inner: fixture,
                trace: &recorder,
                native_broadcaster: None,
            };
            let deferred = HubDeferredMaterialization {
                pool: Arc::clone(pool),
                status: Arc::new(|_| {}),
                hub_machine: HUB,
                rules: Arc::clone(&driver),
                tools: Arc::new(NativeToolsSlot::default()),
                webhooks: deferred_webhooks.clone(),
                help: activation_ports.clone(),
                body: Arc::new(HubMaterializedActivation::new(
                    Arc::clone(pool),
                    AgentWorkspaceBinding::new(checkout.join("agent-workspaces")),
                    HUB,
                    Arc::new(|_| {}),
                )),
                transcript: Arc::new(HubTranscriptRederive::new(
                    Arc::clone(pool),
                    Arc::new(|_| {}),
                    HUB,
                    TranscriptFolders::new(&checkout, None),
                )),
                agent_instructions: Arc::new(HubAgentInstructions::new(Arc::clone(pool))),
                startup_claim: Arc::new(UnboundStep),
            };
            let rules = ObservedRulePass {
                driver: driver.as_ref(),
                trace: &fixture.steps,
                decisions: Mutex::new(Vec::new()),
            };
            let handlers = ObservedHandlerBoundary(&fixture.steps);
            let session_refs = composer_replay::ReplaySessionRefs(composition.rows);
            let response_enricher = ResponseEnricher::new(&session_refs);
            let endpoint_steps = Mutex::new(Vec::new());
            let native_webhook = match row.get("webhook") {
                Some(spec) => Some(collaborator_trace::ObservedWebhooks {
                    inner: NativeReplayWebhook::start(
                        spec,
                        if strict {
                            &endpoint_steps
                        } else {
                            &fixture.steps
                        },
                    )
                    .await?,
                    trace: capture_trace.then(|| recorder.clone()),
                }),
                None => None,
            };
            let webhooks: &dyn Webhooks = match &native_webhook {
                Some(webhook) => webhook,
                None => deferred_webhooks.as_ref(),
            };
            let detached_checkout = row["checkout_head"] == "detached";
            if detached_checkout {
                super::decision_parity::prepare_checkout(&checkout, true)?;
                super::decision_parity::register_checkout(pool, &checkout).await?;
            }
            let composition = HookDispatchComposition {
                handlers: &handlers,
                rules: &rules,
                deferred: &deferred,
                // The Python corpus manager has no tool proxy getter.
                mcp_registry: composition.mcp_registry.filter(|_| composer.is_none()),
                observers: if composer.is_some() {
                    &response_enricher
                } else if capture_trace {
                    &observed_fixture
                } else {
                    composition.observers
                },
                webhooks,
                ..*composition
            };
            let mut manager = HookManager::default().with_receipt_preparation(Arc::new(
                HubReceiptPreparation::new(Arc::clone(pool), Arc::new(chrono::Utc::now)),
            ));
            let mut setup_bound = 0;
            let mut setup_errors = Vec::new();
            let mut deferrals = SetupDeferrals::default();
            for (index, step) in setup.iter().enumerate() {
                let delivery =
                    setup_delivery(row, step).with_context(|| format!("setup delivery {index}"))?;
                let key = identity(&delivery)?;
                let receipt_id = format!("active-corpus-setup-{index}");
                let mut observed = deliver(
                    &composition,
                    fixture,
                    &owners,
                    &mut manager,
                    &checkout,
                    &delivery,
                    &receipt_id,
                )
                .await
                .with_context(|| format!("setup delivery {index}"))?;
                if seed_fixture_startup_mark && index == 0 && observed.after.mark.is_none() {
                    anyhow::ensure!(observed.event_type == HookEventType::SessionStart);
                    anyhow::ensure!(observed.error.is_none());
                    anyhow::ensure!(observed.before.session.is_none());
                    anyhow::ensure!(observed.after.session.is_none());
                    let (source, external) = key;
                    let mark = pool
                        .get()
                        .await?
                        .query_one(
                            "INSERT INTO session_startup_marks (machine_id, source, external_id)
                             VALUES ($1, $2, $3) RETURNING created_at",
                            &[&HUB.to_string(), &source, &external],
                        )
                        .await?;
                    observed.after.mark = Some(mark.try_get(0)?);
                    observed.fixture_mark = true;
                }
                deferrals.observe(key, &observed, Some(index));
                if let Some(error) = observed.error {
                    setup_errors.push(format!("{index}: {error}"));
                } else {
                    setup_bound += usize::from(observed.session_bound);
                }
                // Setup is delivered in order, outside the target's trace.
                fixture.steps.lock().unwrap().clear();
                rules.decisions.lock().unwrap().clear();
                recorder.clear();
            }

            if strict && row["event_type"] == "before_tool" {
                anyhow::ensure!(
                    setup.len() == 2
                        && setup[0]["hook_type"] == "session-start"
                        && setup[1]["hook_type"] == "user-prompt-submit"
                        && setup_errors.is_empty()
                        && deferrals.native == [0]
                        && deferrals.fixture.is_empty()
                        && deferrals.pending.is_empty()
                        && setup_bound == 1,
                    "SessionStart must write the native mark and UserPromptSubmit must consume it: \
                     bound={setup_bound}, native={:?}, fixture={:?}, errors={setup_errors:?}",
                    deferrals.native,
                    deferrals.fixture
                );
            }

            // Only the selected target observes native broadcast returns. The isolated
            // broker has no recipients, so this does not witness frame delivery.
            let broker = crate::websocket::broker::BroadcastBroker::default();
            let publisher = broker.hook_event_publisher(EpochScope::Local, HUB, None);
            if let Some(composer) = composer
                && row["id"] == "failing-get-machine-id"
            {
                collaborator_faults::recorded_machine_identity_failure_refuses_before_admission()?;
                composer.check_empty_target()?;
                return Ok(ReplayResult {
                    summary: (
                        "none",
                        Verdict::NoNativeOwner,
                        "native machine identity refused before admission".into(),
                    ),
                    collaborator_trace: None,
                });
            }
            let broadcast_settings =
                crate::hook_response_observers::HookBroadcastSettings::default();
            let enricher: &dyn ResponseObservers = if composer.is_some() {
                &response_enricher
            } else {
                fixture
            };
            use crate::hook_response_observers::NativeResponseObservers;
            let broadcaster = match fault
                .as_ref()
                .and_then(composer_replay::ReplayFault::publisher)
            {
                Some(failing_publisher) => NativeResponseObservers::with_test_publisher(
                    enricher,
                    failing_publisher,
                    &broadcast_settings,
                ),
                None => {
                    NativeResponseObservers::new(enricher, &publisher, Some(&broadcast_settings))
                }
            };
            let lifecycle_observers = collaborator_trace::ObservedFixture {
                inner: fixture,
                trace: &recorder,
                native_broadcaster: Some(&broadcaster),
            };
            let strict_effects = StrictDispatchEffects {
                observers: &broadcaster,
                webhooks,
                steps: &fixture.steps,
            };
            let target_composition = HookDispatchComposition {
                observers: if strict {
                    &strict_effects
                } else if composer.is_some() {
                    &broadcaster
                } else if capture_trace && collaborator_trace_lifecycle::tracks(row) {
                    &lifecycle_observers
                } else {
                    composition.observers
                },
                webhooks: if strict { &strict_effects } else { webhooks },
                ..composition
            };
            let observed = deliver(
                &target_composition,
                fixture,
                &owners,
                &mut manager,
                &checkout,
                row,
                "active-corpus-target",
            )
            .await?;
            if let Some(fault) = &fault {
                fault.verify()?;
            }
            if let Some(composer) = composer {
                composer.compare_target(row, &observed)?;
            }
            deferrals.observe(target_key, &observed, None);
            if seed_fixture_startup_mark {
                anyhow::ensure!(
                    observed.error.is_none() && observed.session_bound,
                    "fixture target must bind the session"
                );
                anyhow::ensure!(
                    observed.before.mark.is_some() && observed.after.mark.is_none(),
                    "fixture target must consume the startup mark"
                );
            }
            let trace = std::mem::take(&mut *fixture.steps.lock().unwrap());
            // A start of an already bound session completes its rule pass; a refused binding does not.
            anyhow::ensure!(
                observed.event_type != HookEventType::SessionStart
                    || observed.before.session.is_none()
                    || trace.contains(&ReplayStep::Pass(HookEventType::SessionStart)),
                "the bound start must complete its rule pass: {trace:?}"
            );
            let native_webhook_requests = native_webhook
                .as_ref()
                .map_or(0, |webhook| webhook.inner.blocking_requests());
            let rule_decision = rules
                .decisions
                .lock()
                .unwrap()
                .iter()
                .rev()
                .find_map(|&(kind, decision)| (kind == observed.event_type).then_some(decision));
            if strict {
                check_strict_effects(
                    row,
                    &observed,
                    &trace,
                    rule_decision,
                    native_webhook_requests,
                )?;
                if observed.event_type == HookEventType::BeforeTool {
                    let session = observed.after.session.context("bound denial session")?;
                    let tool_starts: i64 = pool
                        .get()
                        .await?
                        .query_one(
                            "SELECT COUNT(*) FROM loop_progress
                             WHERE session_id = $1 AND progress_type = 'tool_started'",
                            &[&session],
                        )
                        .await?
                        .get(0);
                    assert_eq!(
                        tool_starts, 0,
                        "a denied delivery must record no tool start"
                    );
                }
            }
            let handler_ran = trace.iter().any(|step| {
                matches!(
                    step,
                    ReplayStep::EventHandler(_) | ReplayStep::EndHandler(_)
                )
            });
            let expected = row.get("correct").unwrap_or(&row["expect"]);
            let native_fault = injects_resolver_fault(row) && observed.error.is_some();
            let owner = if native_fault {
                "native project resolver"
            } else if native_webhook_requests != 0 {
                "native blocking webhook"
            } else if detached_checkout && observed.event_type == HookEventType::WorktreeCreate {
                "native worktree create preflight"
            } else if rule_decision.is_some() {
                "native rule driver"
            } else if observed.activity_pulse {
                "native activity pulse"
            } else if observed.session_bound {
                "native session preparation"
            } else {
                "native adapter or direct dispatch"
            };
            let failure = if row["kind"] == "collaborator_failure" {
                Some(
                    row["failing_collaborator"]
                        .as_str()
                        .context("recorded failing collaborator")?,
                )
            } else {
                None
            };
            let unread =
                failure.is_some_and(|name| manifest["unread_collaborators"].get(name).is_some());
            let expected_trace = expected["collaborator_calls"]
                .as_array()
                .context("recorded trace")?;
            let collaborator_trace = if capture_trace {
                Some(collaborator_trace::TraceReceipt::compare(
                    expected_trace,
                    recorder.take(),
                )?)
            } else {
                None
            };
            let trace_len = expected_trace.len();
            let required_collaborators: BTreeSet<&str> = expected_trace
                .iter()
                .filter_map(|call| call["collaborator"].as_str())
                .collect();
            let trace_proved = expected_trace.is_empty()
                && trace.iter().all(|step| matches!(step, ReplayStep::Pass(_)));
            let wrong_event = expected["event_type"] != observed.event_type.as_str();
            let wrong_response = expected["response"] != observed.response;
            let response_fields = differing_fields(&expected["response"], &observed.response);
            let metadata_fields = differing_fields(
                &expected["response"]["metadata"],
                &observed.response["metadata"],
            );
            let wrong_error = expected["raised"].is_string() != observed.error.is_some();
            let expected_decision = expected["response"]["decision"].as_str().unwrap_or("allow");
            let rule_agrees = rule_decision
                .filter(|_| {
                    native_webhook.is_none() && observed.event_type != HookEventType::WorktreeCreate
                })
                .map(|decision| decision.as_str() == expected_decision);
            let output_agrees = rule_decision
                .filter(|_| row.get("event").is_none())
                .map(|_| expected["native_output"] == observed.output);
            let rule_block_case = row["scenario"] == "rule_block_short_circuit";
            let native_rule_block = rule_block_case && rule_decision.is_some();
            let wrong_handler_order = native_rule_block && handler_ran;
            let setup_deferred = deferrals.native.len() + deferrals.fixture.len();
            let setup_proved =
                setup_bound + setup_deferred == setup.len() && setup_errors.is_empty();
            let verdict = if wrong_event
                || wrong_handler_order
                || rule_agrees == Some(false)
                || output_agrees == Some(false)
                || (native_rule_block && (wrong_response || wrong_error))
            {
                Verdict::Mismatch
            } else if trace_proved && setup_proved && native_rule_block && observed.error.is_none()
            {
                Verdict::Match
            } else if native_fault
                && trace.is_empty()
                && setup_proved
                && !wrong_response
                && !wrong_error
            {
                // The resolver fault is the whole recorded trace: nothing dispatches after it.
                Verdict::Match
            } else {
                Verdict::NoNativeOwner
            };
            let gap = match failure {
                Some(name) if unread => {
                    format!("{name} is unreachable in Python; healthy native trace still required")
                }
                Some(name) if native_fault => {
                    format!("none: native {name} fault propagated before dispatch")
                }
                Some(name) => format!("fault owner {name} lacks an isolated native injection"),
                None if native_webhook_requests != 0 => {
                    "native webhook dispatched; full collaborator trace remains unproved".into()
                }
                None if detached_checkout => {
                    "native worktree decision evaluated; full collaborator trace remains unproved"
                        .into()
                }
                None if rule_decision.is_some() => {
                    "native rule answered; full collaborator trace remains unproved".into()
                }
                None => "handler, observer or webhook coverage remains unproved".into(),
            };
            let first_stop = if let Some(error) = setup_errors.first() {
                format!("setup delivery {error}")
            } else if let Some(error) = observed.error.as_ref().filter(|_| !native_fault) {
                format!("target delivery: {error}")
            } else if !setup_proved {
                "native session binding missing from setup evidence".into()
            } else {
                gap.clone()
            };
            let mut details = format!(
                "first stop for full proof: {first_stop}; owner gap: {gap}; {setup_bound}/{} setup deliveries bound to native session; {setup_deferred} deferred setup deliveries followed by native materialization (native mark indices={:?}, fixture mark indices={:?}); setup errors={setup_errors:?}; native activity pulse={}; native blocking webhook requests={native_webhook_requests}; expected trace steps={trace_len} from {required_collaborators:?}; observed dispatch order (includes native and fixture boundaries)={trace:?}; partial agreement: native rule decision {:?} vs recorded final decision {expected_decision} = {}; rendered dispatch output (fixture boundaries may contribute) = {}; differences event={wrong_event}, response fields={response_fields:?}, metadata fields={metadata_fields:?}, raised={wrong_error}, handler_order={wrong_handler_order}; dispatch error={:?}",
                setup.len(),
                deferrals.native,
                deferrals.fixture,
                observed.activity_pulse,
                rule_decision.map(HookDecision::as_str),
                agreement(rule_agrees),
                agreement(output_agrees),
                observed.error
            );
            if let Some(receipt) = collaborator_trace.as_ref() {
                use std::fmt::Write as _;
                write!(details, "; collaborator trace: {receipt}")?;
            }
            Ok(ReplayResult {
                summary: (owner, verdict, details),
                collaborator_trace,
            })
        },
    )
}

struct StrictDispatchEffects<'a> {
    observers: &'a dyn ResponseObservers,
    webhooks: &'a dyn Webhooks,
    steps: &'a Mutex<Vec<ReplayStep>>,
}

impl ResponseObservers for StrictDispatchEffects<'_> {
    fn enrich<'a>(
        &'a self,
        event: &'a HookEvent,
        response: &'a mut HookResponse,
        workflow_context: &'a [ContextPart],
    ) -> BoxFut<'a, Result<(), DispatchError>> {
        self.observers.enrich(event, response, workflow_context)
    }

    fn broadcast<'a>(
        &'a self,
        event: &'a HookEvent,
        response: &'a HookResponse,
    ) -> BoxFut<'a, Result<(), DispatchError>> {
        Box::pin(async move {
            self.observers.broadcast(event, response).await?;
            self.steps
                .lock()
                .unwrap()
                .push(ReplayStep::Broadcast(event.event_type));
            Ok(())
        })
    }
}

fn check_strict_effects(
    row: &Value,
    observed: &Observation,
    trace: &[ReplayStep],
    rule_decision: Option<HookDecision>,
    webhook_requests: usize,
) -> Result<()> {
    use HookEventType::{BeforeTool, SessionStart};
    use ReplayStep::{BlockingWebhook, Broadcast, EventHandler, Pass};

    if observed.event_type == SessionStart {
        anyhow::ensure!(
            observed.before.session.is_none()
                && observed.before.mark.is_none()
                && observed.after.session.is_none()
                && observed.after.mark.is_some()
                && !observed.session_bound,
            "local startup must write a native deferred mark without creating a session"
        );
        anyhow::ensure!(rule_decision.is_none() && webhook_requests == 0);
        assert_eq!(trace, [EventHandler(SessionStart), Broadcast(SessionStart)]);
        return Ok(());
    }

    anyhow::ensure!(
        observed.before.session.is_some()
            && observed.before.session == observed.after.session
            && observed.before.mark.is_none()
            && observed.after.mark.is_none()
            && observed.session_bound,
        "denial must keep the same session bound without creating a new startup mark"
    );
    if row.get("webhook").is_some() {
        anyhow::ensure!(rule_decision == Some(HookDecision::Allow) && webhook_requests == 1);
        assert_eq!(
            trace,
            [
                ReplayStep::ReceiptSettlement,
                Pass(BeforeTool),
                BlockingWebhook(BeforeTool),
                Broadcast(BeforeTool),
                block_dispatch(row)?,
            ],
        );
    } else {
        anyhow::ensure!(rule_decision == Some(HookDecision::Block) && webhook_requests == 0);
        assert_eq!(
            trace,
            [
                ReplayStep::ReceiptSettlement,
                Pass(BeforeTool),
                Broadcast(BeforeTool),
                block_dispatch(row)?
            ],
        );
    }
    Ok(())
}

fn block_dispatch(row: &Value) -> Result<ReplayStep> {
    let reason = row["expect"]["response"]["reason"]
        .as_str()
        .context("recorded block reason")?;
    Ok(ReplayStep::WebhookDispatch(
        HookDecision::Block,
        Some(reason.to_owned()),
    ))
}

impl Webhooks for StrictDispatchEffects<'_> {
    fn blocking<'a>(
        &'a self,
        event: &'a HookEvent,
        deadline: Instant,
    ) -> BoxFut<'a, Result<Option<HookResponse>, DispatchError>> {
        Box::pin(async move {
            let response = self.webhooks.blocking(event, deadline).await?;
            self.steps
                .lock()
                .unwrap()
                .push(ReplayStep::BlockingWebhook(event.event_type));
            Ok(response)
        })
    }

    fn dispatch<'a>(
        &'a self,
        event: &'a HookEvent,
        response: &'a HookResponse,
    ) -> BoxFut<'a, Result<(), DispatchError>> {
        Box::pin(async move {
            self.webhooks.dispatch(event, response).await?;
            self.steps.lock().unwrap().push(ReplayStep::WebhookDispatch(
                response.decision,
                response.reason.clone(),
            ));
            Ok(())
        })
    }

    fn close(&self, timeout: Duration) -> BoxFut<'_, Result<(), DispatchError>> {
        self.webhooks.close(timeout)
    }
}

fn agreement(result: Option<bool>) -> &'static str {
    match result {
        Some(true) => "agree",
        Some(false) => "differ",
        None => "uncompared",
    }
}

fn differing_fields<'a>(expected: &'a Value, observed: &'a Value) -> BTreeSet<&'a str> {
    [expected, observed]
        .into_iter()
        .filter_map(Value::as_object)
        .flat_map(Map::keys)
        .map(String::as_str)
        .filter(|key| expected.get(*key) != observed.get(*key))
        .collect()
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

#[derive(Default)]
struct DeliveryState {
    session: Option<Uuid>,
    mark: Option<DateTime<Utc>>,
}

async fn delivery_state(
    composition: &HookDispatchComposition<'_>,
    source: &str,
    external: &str,
) -> Result<DeliveryState> {
    let session = bound_session(composition, source, external).await?;
    let mark = composition
        .pool
        .get()
        .await?
        .query_opt(
            "SELECT created_at FROM session_startup_marks
             WHERE machine_id = $1 AND source = $2 AND external_id = $3",
            &[&HUB.to_string(), &source, &external],
        )
        .await?
        .map(|row| row.try_get(0))
        .transpose()?;
    Ok(DeliveryState { session, mark })
}

struct Observation {
    event_type: HookEventType,
    response: Value,
    output: Value,
    error: Option<String>,
    activity_pulse: bool,
    session_bound: bool,
    before: DeliveryState,
    after: DeliveryState,
    fixture_mark: bool,
}

struct PendingDeferral {
    setup_index: usize,
    mark: DateTime<Utc>,
    fixture_mark: bool,
}

#[derive(Default)]
struct SetupDeferrals {
    pending: BTreeMap<(String, String), PendingDeferral>,
    native: Vec<usize>,
    fixture: Vec<usize>,
}

impl SetupDeferrals {
    fn observe(&mut self, key: (&str, &str), delivery: &Observation, setup_index: Option<usize>) {
        let key = (key.0.to_owned(), key.1.to_owned());
        let Observation { before, after, .. } = delivery;
        if let Some(pending) = self.pending.remove(&key) {
            let same_mark = before.mark == Some(pending.mark);
            if delivery.error.is_none() && same_mark && before.session.is_none() {
                if after.mark.is_none() && delivery.session_bound {
                    if pending.fixture_mark {
                        self.fixture.push(pending.setup_index);
                    } else {
                        self.native.push(pending.setup_index);
                    }
                } else if after.session.is_none() && after.mark == before.mark {
                    self.pending.insert(key, pending);
                    return;
                }
            }
        }
        if let (Some(setup_index), Some(mark)) = (setup_index, after.mark)
            && delivery.event_type == HookEventType::SessionStart
            && delivery.error.is_none()
            && before.session.is_none()
            && before.mark.is_none()
            && after.session.is_none()
        {
            self.pending.insert(
                key,
                PendingDeferral {
                    setup_index,
                    mark,
                    fixture_mark: delivery.fixture_mark,
                },
            );
        }
    }
}

#[test]
fn replay_requires_matching_startup_mark_consumption() {
    let key = ("claude", "recorded-session");
    let mark = DateTime::from_timestamp(1, 0).unwrap();
    let mut startup = Observation {
        event_type: HookEventType::SessionStart,
        response: Value::Null,
        output: Value::Null,
        error: None,
        activity_pulse: false,
        session_bound: false,
        before: DeliveryState::default(),
        after: DeliveryState {
            session: None,
            mark: Some(mark),
        },
        fixture_mark: false,
    };
    let mut prompt = Observation {
        event_type: HookEventType::BeforeAgent,
        response: Value::Null,
        output: Value::Null,
        error: None,
        activity_pulse: false,
        session_bound: true,
        before: DeliveryState {
            session: None,
            mark: Some(mark),
        },
        after: DeliveryState {
            session: Some(LOCAL_SESSION),
            mark: None,
        },
        fixture_mark: false,
    };
    let account = |start: &Observation, target_key, target: &Observation| {
        let mut deferrals = SetupDeferrals::default();
        deferrals.observe(key, start, Some(0));
        deferrals.observe(target_key, target, None);
        deferrals.native
    };
    assert_eq!(account(&startup, key, &prompt), vec![0]);
    assert!(account(&startup, ("claude", "another-session"), &prompt).is_empty());
    assert!(account(&startup, ("codex", key.1), &prompt).is_empty());

    startup.after.mark = None;
    assert!(account(&startup, key, &prompt).is_empty());
    startup.after.mark = Some(mark);

    prompt.before.mark = DateTime::from_timestamp(2, 0);
    assert!(account(&startup, key, &prompt).is_empty());
    prompt.before.mark = Some(mark);
    prompt.after.mark = Some(mark);
    assert!(account(&startup, key, &prompt).is_empty());
    prompt.after.mark = None;
    prompt.error = Some("materialization failed".into());
    assert!(account(&startup, key, &prompt).is_empty());
    prompt.error = None;
    prompt.session_bound = false;
    assert!(account(&startup, key, &prompt).is_empty());
}

struct ReplayOwners<'a> {
    bindings: Arc<ComposedObserverReads>,
    pulse: ActivityPulse,
    seed_fixture_startup_mark: bool,
    composer: Option<&'a composer_replay::ObservedComposer>,
    fault: Option<&'a composer_replay::ReplayFault>,
    pool: Arc<Pool>,
}

async fn deliver(
    composition: &HookDispatchComposition<'_>,
    fixture: &ReplayPorts,
    owners: &ReplayOwners<'_>,
    manager: &mut HookManager,
    checkout: &Path,
    row: &Value,
    receipt_id: &str,
) -> Result<Observation> {
    let (source, external) = identity(row)?;
    let before = delivery_state(composition, source, external).await?;
    let platform_id = before.session;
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

    let event_type = event.event_type;
    if injects_resolver_fault(row) {
        let reason = row["failure"]["error"]
            .as_str()
            .context("recorded resolver failure")?;
        let fault = ProjectResolverFault {
            cwd: root,
            calls: AtomicUsize::new(0),
            error: DispatchError::ProjectUnavailable {
                reason: reason.to_owned(),
            },
        };
        let resolved =
            resolve_project(&mut event, EpochScope::Local, &HUB.to_string(), &fault).await;
        anyhow::ensure!(
            fault.calls.load(Ordering::Relaxed) == 1,
            "the native resolver was not consulted"
        );
        if let Err(error) = resolved {
            let after = delivery_state(composition, source, external).await?;
            return Ok(Observation {
                event_type,
                response: json!({}),
                output: Value::Null,
                error: Some(error.to_string()),
                activity_pulse: false,
                session_bound: false,
                before,
                after,
                fixture_mark: false,
            });
        }
    }
    let compaction_root = checkout.to_path_buf();
    let compaction_roots = TranscriptRoots {
        transcript_roots: std::slice::from_ref(&compaction_root),
        archive_dir: checkout,
    };
    let compaction_session = if event_type == HookEventType::PreCompact {
        let id = platform_id.context("PreCompact fixture has no bound native session")?;
        let transcript = checkout.join("pre-compact.jsonl");
        let path = transcript.to_str().context("temporary transcript path")?;
        fs::write(
            &transcript,
            b"{\"subtype\":\"compact_boundary\",\"uuid\":\"baseline\",\"timestamp\":\"1970-01-01T00:00:00Z\"}\n",
        )?;
        event.data.insert("transcript_path".into(), json!(path));
        Some(
            composition
                .rows
                .update(
                    id,
                    HookSessionPatch {
                        transcript_path: Some(Some(path)),
                        ..HookSessionPatch::default()
                    },
                )
                .await?
                .context("bound PreCompact fixture session disappeared")?,
        )
    } else {
        None
    };
    let compaction_reader = compaction_session
        .as_ref()
        .map(|row| SessionTranscriptReader::new(row, HUB, &compaction_roots));
    let session = platform_id.map(|id| id.to_string());
    let previous_pulse = session.as_deref().and_then(|id| owners.pulse.last(id));
    let processor = Arc::new(test_processor(
        checkout.to_path_buf(),
        HUB,
        platform_id.into_iter().collect(),
    ));
    let deadline = Instant::now() + REPLAY_DEADLINE;
    let scope = EpochScope::Local;
    let caller = HookCallerScope::Project {
        caller_project: PROJECT,
        admitted_project: Some(PROJECT),
    };
    let native = composer_replay::ReplayNative {
        composition,
        pool: &owners.pool,
        checkout,
        processor: &processor,
        deadline,
        scope,
        caller: &caller,
        receipt_id,
        fault: owners
            .fault
            .filter(|_| receipt_id == "active-corpus-target"),
    };
    let delivery = owners
        .composer
        .map(|trace| composer_replay::ObservedDelivery {
            trace,
            inner: &native,
            setup: receipt_id != "active-corpus-target",
            steps: trace.strict.then_some(&fixture.steps),
        });
    let replay_composition = HookDispatchComposition {
        transcript: compaction_reader
            .as_ref()
            .map_or(composition.transcript, |reader| reader),
        handlers: delivery
            .as_ref()
            .map_or(composition.handlers, |delivery| delivery),
        ..*composition
    };
    let transcript_folders = TranscriptFolders::new(checkout, None);
    let response = replay_composition
        .dispatch_with_owners(
            manager,
            AdmittedDelivery {
                event: &mut event,
                receipt_delivery_id: Some(receipt_id),
                scope,
                caller: Some(caller),
                received_at: OffsetDateTime::UNIX_EPOCH,
                deadline,
                admission: &mut Release,
            },
            DormantHookOwners {
                processor: &processor,
                activity_pulse: &owners.pulse,
                native_bindings: owners.bindings.as_ref(),
                activation: &UnboundActivation,
                transcript_folders: &transcript_folders,
                test_discovery: owners
                    .composer
                    .map(|_| &composer_replay::NoProxyDiscovery as &dyn HookDiscovery),
            },
        )
        .await;
    let activity_pulse = session.as_deref().and_then(|id| owners.pulse.last(id)) != previous_pulse;
    let mut after = delivery_state(composition, source, external).await?;
    let reported_source = event.data.get("source").and_then(Value::as_str);
    // Bind the dormant writer only after the admitted startup succeeded without a row.
    if owners.composer.is_none()
        && !owners.seed_fixture_startup_mark
        && event_type == HookEventType::SessionStart
        && after.session.is_none()
        && response
            .as_ref()
            .is_ok_and(|reply| reply.decision == HookDecision::Allow)
        && session_start_should_defer(
            &event,
            EpochScope::Local,
            before.session.is_some(),
            reported_source,
            reported_source,
        )
        .await
    {
        let writer = HookStartupRegistration::new(composition.pool, composition.rows);
        record_deferred_startup(
            &writer,
            &event,
            EpochScope::Local,
            &HUB.to_string(),
            reported_source,
        )
        .await;
        after = delivery_state(composition, source, external).await?;
    }
    let session_bound = event
        .metadata
        .get("_platform_session_id")
        .and_then(Value::as_str)
        .and_then(|id| Uuid::parse_str(id).ok())
        .zip(after.session)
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
                before,
                after,
                fixture_mark: false,
            });
        }
    };
    let projected = project_response(&response);
    let mut output = if direct.is_some() {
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
    if owners.composer.is_some() {
        composer_replay::canonicalize_output(&mut output);
    }
    Ok(Observation {
        event_type,
        response: projected,
        output,
        error: None,
        activity_pulse,
        session_bound,
        before,
        after,
        fixture_mark: false,
    })
}

/// The recorded resolver outage replays through the native resolver, ahead of dispatch.
fn injects_resolver_fault(row: &Value) -> bool {
    row["failing_collaborator"] == "resolve_project_id"
}

fn project_response(response: &HookResponse) -> Value {
    let mut fields = Map::new();
    if response.decision != HookDecision::Allow {
        fields.insert("decision".into(), json!(response.decision.as_str()));
    }
    // The corpus masks UUIDs embedded in text, such as the session banner's `(<uuid>)`.
    for (key, value) in [
        ("reason", &response.reason),
        ("system_message", &response.system_message),
        ("context", &response.context),
    ] {
        if let Some(value) = value {
            let value = if key == "system_message" {
                composer_replay::redact_uuids(value)
            } else {
                value.clone()
            };
            fields.insert(key.into(), json!(value));
        }
    }
    let mut metadata = response.metadata.clone();
    metadata.remove("_gobby_delivery_receipt");
    if let Some(cwd) = metadata.get_mut("terminal_cwd")
        && cwd.is_string()
    {
        *cwd = json!("<path>");
    }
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
    decisions: Mutex<Vec<(HookEventType, HookDecision)>>,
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
                Ok(outcome) => {
                    self.decisions
                        .lock()
                        .unwrap()
                        .push((event_type, outcome.response.decision));
                    ReplayStep::Pass(event_type)
                }
                Err(error) => ReplayStep::RuleError(event_type, error.clone()),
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
        use gobby_ingress::handlers::responses::{
            SessionStartResponseInput, compose_session_response,
        };
        self.0
            .lock()
            .unwrap()
            .push(ReplayStep::EventHandler(event.event_type));
        // Render through the native session-start producer from the event's identity.
        // Row-derived inputs (reference, parent, task, terminal) stay unbound here.
        let response = compose_session_response(SessionStartResponseInput {
            session_id: event
                .metadata
                .get("_platform_session_id")
                .and_then(Value::as_str),
            session_ref: None,
            external_id: &event.session_id,
            parent_session_id: None,
            machine_id: event.machine_id.as_deref().unwrap_or_default(),
            project_id: event.project_id.as_deref(),
            task_id: None,
            additional_context: &[],
            is_pre_created: false,
            terminal_context: None,
        });
        Box::pin(async { Ok(response) })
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
