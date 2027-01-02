use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gobby_core::{
    hook_ledger::EpochScope,
    postgres_pool::{Pool, PoolSettings},
    project::GLOBAL_PROJECT_ID,
    route_family::BoxFut,
};
use gobby_workflows::{
    engine::{
        driver::{
            AdmissionRelease, DriverError, DriverInput, DriverOutcome, OutcomeSnapshot,
            PassProject, RuleDriver, SessionBinding,
        },
        pass::Outcome,
        receipt_effects::StagedEffects,
        tool_class::ToolClassPolicy,
    },
    event::{ContextPart, HookDecision, HookEvent, HookEventType, HookResponse, SessionSource},
};
use serde_json::{Value, json};
use time::OffsetDateTime;
use uuid::Uuid;

use super::ready;
use crate::{
    pipeline::{
        DispatchError,
        compaction::{BoundaryQuery, BoundaryScan, CompactionReader, HookRoute},
        health::{HealthMonitor, HealthStatus},
        ordering::{
            AdmittedDelivery, DispatchPorts, HookCallerScope, HookManager, ResponseObservers,
            SessionPreparation, Webhooks,
        },
        project::{ProjectCheckout, ProjectReads, ProjectSession},
        receipt::{PreparedReceipt, ReceiptPreparation, ReceiptRequest},
        rules::{CapturedResult, DiscoveryResults, HookDiscovery},
    },
    seams::{GrokPendingContext, HandlerError, HookHandlers, PendingContextError},
    sessions::{activation::DeferredMaterialization, preparation::CachedProjectSession},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Action {
    ProjectCached,
    ProjectActive,
    ProjectRecover,
    ProjectLocal,
    ScanNewest,
    ScanAfter,
    Health,
    Prepare,
    DeferredCheck,
    Activate,
    Flush,
    PostActivation,
    HandlerExists,
    Briefing,
    Handle,
    Reconcile,
    ToolClasses,
    Rule,
    Discovery,
    BlockingWebhook,
    Enrich,
    Process,
    Broadcast,
    Webhook,
    Close,
}

struct Script {
    calls: Mutex<VecDeque<Action>>,
    deadline: Instant,
    handler_response: Result<HookResponse, HandlerError>,
    rule_response: HookResponse,
    rule_error: Option<DriverError>,
    recorded_rule: Option<corpus::RecordedRule>,
    has_handler: bool,
    bind_session: bool,
    /// What the two admission steps and a start's reconcile hand back, in order.
    prepared_binding: Option<SessionBinding>,
    activated_binding: Option<SessionBinding>,
    reconciled_binding: Option<SessionBinding>,
    /// The provider session id the start handler writes over the delivery's.
    rewritten_session_id: Option<&'static str>,
    /// The binding the activation and the rule pass received, in order.
    bindings: Mutex<Vec<(Action, Option<SessionBinding>)>>,
    prepare_error: Option<DispatchError>,
    project_error: Option<DispatchError>,
    webhook_response: Option<HookResponse>,
    deferred_response: Option<HookResponse>,
    /// The deferred activation runs (and answers `deferred_response`).
    activate_deferred: bool,
    /// What the activation leaves as the startup pass's staged effects.
    startup_staged: Option<Value>,
    /// The delivery's own rule pass stages these.
    rule_staged: StagedEffects,
    grok_rendered_ids: Option<Value>,
    /// The rule driver runs the pass for no session, clearing the event's binding as the door's
    /// admission does for a session it does not admit.
    rule_unbinds: bool,
    /// What the activation leaves as the startup pass's staged effects on a non-prompt event.
    held_startup_staged: Option<Value>,
    /// The post-activation step answers this.
    post_activation_response: Option<HookResponse>,
    /// The activation of this event type fails with this error after it stages.
    activation_error: Option<(HookEventType, HandlerError)>,
    inventory: Option<&'static str>,
    replay_fixture: bool,
    routed: Mutex<Vec<HookEventType>>,

    observer: Mutex<Option<HookResponse>>,
    exported: Mutex<Vec<HookResponse>>,
    lifecycle: Mutex<Option<gobby_workflows::event::HookLifecycle>>,
}

impl Script {
    fn new(calls: impl IntoIterator<Item = Action>) -> Self {
        Self {
            calls: Mutex::new(calls.into_iter().collect()),
            deadline: Instant::now() + Duration::from_secs(20),
            handler_response: Ok(HookResponse::default()),
            rule_response: HookResponse::default(),
            rule_error: None,
            recorded_rule: None,
            has_handler: true,
            bind_session: true,
            prepared_binding: None,
            activated_binding: None,
            reconciled_binding: None,
            rewritten_session_id: None,
            bindings: Mutex::new(vec![]),
            prepare_error: None,
            project_error: None,
            webhook_response: None,
            deferred_response: None,
            activate_deferred: false,
            startup_staged: None,
            rule_staged: StagedEffects::default(),
            grok_rendered_ids: None,
            rule_unbinds: false,
            held_startup_staged: None,
            post_activation_response: None,
            activation_error: None,
            inventory: None,
            replay_fixture: false,
            routed: Mutex::new(vec![]),
            observer: Mutex::new(None),
            exported: Mutex::new(vec![]),
            lifecycle: Mutex::new(None),
        }
    }

    fn call(&self, action: Action) {
        let mut calls = self.calls.lock().unwrap();
        assert_eq!(
            calls.front(),
            Some(&action),
            "unplanned or out-of-order phase"
        );
        calls.pop_front();
    }

    fn finished(&self) {
        assert!(
            self.calls.lock().unwrap().is_empty(),
            "unconsumed dispatch calls"
        );
    }

    fn ports(&self) -> DispatchPorts<'_> {
        DispatchPorts {
            route: HookRoute::Terminal,
            project_reads: self,
            hub_machine: "48340b8a-c3d3-4ede-9df0-024537a50cc6",
            health: self,
            transcript: self,
            sessions: self,
            deferred: self,
            handlers: self,
            grok: self,
            rules: self,
            discovery: None,
            observers: self,
            webhooks: self,
        }
    }
}

impl HealthMonitor for Script {
    fn cached_status(&self) -> Result<HealthStatus, DispatchError> {
        self.call(Action::Health);
        Ok(HealthStatus {
            ready: true,
            status: "healthy".into(),
            reason: None,
        })
    }
    fn check_now(&self) -> BoxFut<'_, Result<bool, DispatchError>> {
        panic!("unexpected refresh")
    }
    fn sleep(&self, _duration: Duration) -> BoxFut<'_, ()> {
        panic!("unexpected delay")
    }
    fn restart_source(&self, _max_age: Duration) -> Result<Option<String>, DispatchError> {
        panic!("unexpected restart check")
    }
}

impl CompactionReader for Script {
    fn scan<'a>(
        &'a self,
        event: &'a HookEvent,
        query: BoundaryQuery,
    ) -> BoxFut<'a, Result<Option<BoundaryScan>, DispatchError>> {
        Box::pin(async move {
            assert!(self.replay_fixture, "unexpected transcript read");
            assert_eq!(event.session_id, "provider");
            assert_eq!(
                event.data["transcript_path"],
                json!("/synthetic/main.jsonl")
            );
            match query {
                BoundaryQuery::Newest => {
                    self.call(Action::ScanNewest);
                    Ok(Some(BoundaryScan {
                        newest: Some("old".into()),
                        fresh: false,
                    }))
                }
                BoundaryQuery::After(Some(id)) => {
                    assert_eq!(id, "old");
                    self.call(Action::ScanAfter);
                    Ok(Some(BoundaryScan {
                        newest: Some("new".into()),
                        fresh: true,
                    }))
                }
                other => panic!("unexpected query {other:?}"),
            }
        })
    }
}

impl SessionPreparation for Script {
    fn prepare<'a>(
        &'a self,
        event: &'a mut HookEvent,
        scope: EpochScope,
        _: Option<&'a CachedProjectSession>,
        deadline: Instant,
        binding: &'a mut Option<SessionBinding>,
    ) -> BoxFut<'a, Result<Option<HookResponse>, DispatchError>> {
        Box::pin(async move {
            self.call(Action::Prepare);
            self.routed.lock().unwrap().push(event.event_type);
            assert_eq!(scope, EpochScope::Local);
            assert_eq!(deadline, self.deadline);
            *self.lifecycle.lock().unwrap() = Some(event.lifecycle.clone());
            if let Some(error) = &self.prepare_error {
                return Err(error.clone());
            }
            if let Some(prepared) = &self.prepared_binding {
                *binding = Some(prepared.clone());
            }
            if self.bind_session && event.event_type != HookEventType::SessionStart {
                event.metadata.insert(
                    "_platform_session_id".into(),
                    json!("2851582c-2f9f-463c-852d-7f8bacb39aea"),
                );
            }
            Ok(None)
        })
    }
    fn post_activation<'a>(
        &'a self,
        _event: &'a mut HookEvent,
        _scope: EpochScope,
        binding: &'a mut Option<SessionBinding>,
    ) -> BoxFut<'a, Result<Option<HookResponse>, DispatchError>> {
        Box::pin(async move {
            self.call(Action::PostActivation);
            if let Some(activated) = &self.activated_binding {
                *binding = Some(activated.clone());
            }
            Ok(self.post_activation_response.clone())
        })
    }
    fn reconcile<'a>(
        &'a self,
        event: &'a mut HookEvent,
        _scope: EpochScope,
        binding: &'a mut Option<SessionBinding>,
    ) -> BoxFut<'a, Result<(), DispatchError>> {
        Box::pin(async move {
            self.call(Action::Reconcile);
            if event.event_type == HookEventType::SessionStart {
                binding.clone_from(&self.reconciled_binding);
            }
            Ok(())
        })
    }
    fn tool_classes<'a>(
        &'a self,
        _event: &'a HookEvent,
    ) -> BoxFut<'a, Result<ToolClassPolicy, DispatchError>> {
        Box::pin(async {
            self.call(Action::ToolClasses);
            Ok(ToolClassPolicy::new(["synthetic_operator_tool"]))
        })
    }
}

impl DeferredMaterialization for Script {
    fn has_deferred_help_activation<'a>(&'a self, _event: &'a HookEvent) -> BoxFut<'a, bool> {
        Box::pin(async {
            self.call(Action::DeferredCheck);
            self.deferred_response.is_some() || self.activate_deferred
        })
    }
    fn activate<'a>(
        &'a self,
        event: &'a mut HookEvent,
        binding: Option<&'a SessionBinding>,
        deadline: Instant,
    ) -> BoxFut<'a, Result<Option<HookResponse>, HandlerError>> {
        Box::pin(async move {
            self.call(Action::Activate);
            self.bindings
                .lock()
                .unwrap()
                .push((Action::Activate, binding.cloned()));
            assert_eq!(deadline, self.deadline);
            assert!(
                !event.metadata.contains_key(STARTUP_STAGED),
                "the activation never sees an inbound startup staged key"
            );
            let staged = if event.event_type == HookEventType::BeforeAgent {
                &self.startup_staged
            } else {
                &self.held_startup_staged
            };
            if let Some(staged) = staged {
                event.metadata.insert(STARTUP_STAGED.into(), staged.clone());
            }
            match &self.activation_error {
                Some((kind, error)) if *kind == event.event_type => Err(error.clone()),
                _ => Ok(self.deferred_response.clone()),
            }
        })
    }
    fn report_activation_error(&self, error: &HandlerError) {
        assert_eq!(
            self.activation_error.as_ref().map(|(_, scripted)| scripted),
            Some(error),
            "unexpected activation error"
        );
    }
    fn report_flush_error(&self, _error: &PendingContextError) {
        panic!("unexpected flush error")
    }
}

impl HookHandlers for Script {
    fn has_handler(&self, _event_type: HookEventType) -> bool {
        self.call(Action::HandlerExists);
        self.has_handler
    }
    fn handle_session_start<'a>(
        &'a self,
        event: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<HookResponse, HandlerError>> {
        Box::pin(async move {
            assert_eq!(event.event_type, HookEventType::SessionStart);
            self.call(Action::Handle);
            if let Some(rewritten) = self.rewritten_session_id {
                event.session_id = rewritten.into();
            }
            if self.bind_session {
                event.metadata.insert(
                    "_platform_session_id".into(),
                    json!("2851582c-2f9f-463c-852d-7f8bacb39aea"),
                );
            }
            // A settled replay answers; a releasing start answers the scripted response.
            if self.replay_fixture && event.metadata.contains_key("_compaction_settled") {
                Ok(HookResponse {
                    context: Some("start replay".into()),
                    ..Default::default()
                })
            } else {
                self.handler_response.clone()
            }
        })
    }
    fn handle_session_end<'a>(
        &'a self,
        event: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<HookResponse, HandlerError>> {
        assert_eq!(event.event_type, HookEventType::SessionEnd);
        self.handle_event(event)
    }
    fn handle_event<'a>(
        &'a self,
        event: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<HookResponse, HandlerError>> {
        Box::pin(async move {
            self.call(Action::Handle);
            if self.replay_fixture {
                match event.event_type {
                    HookEventType::PreCompact => Err(HandlerError::SeamUnavailable {
                        message: "failed replay".into(),
                    }),
                    HookEventType::PostCompact => Ok(HookResponse {
                        context: Some("post replay".into()),
                        ..Default::default()
                    }),
                    HookEventType::BeforeAgent => Ok(HookResponse {
                        context: Some("settling".into()),
                        ..Default::default()
                    }),
                    other => panic!("unexpected replay handler {other:?}"),
                }
            } else {
                self.handler_response.clone()
            }
        })
    }
}

impl GrokPendingContext for Script {
    fn mark_briefing_turn<'a>(
        &'a self,
        _event: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<(), PendingContextError>> {
        Box::pin(async {
            self.call(Action::Briefing);
            Ok(())
        })
    }
    fn process_response<'a>(
        &'a self,
        event: &'a mut HookEvent,
        response: &'a mut HookResponse,
    ) -> BoxFut<'a, Result<(), PendingContextError>> {
        Box::pin(async move {
            self.call(Action::Process);
            if let Some(ids) = &self.grok_rendered_ids {
                let effects = response
                    .metadata
                    .entry("_gobby_staged_effects")
                    .or_insert_with(|| json!({}));
                effects["session_id"] = event.metadata["_platform_session_id"].clone();
                effects["grok_context_ids"] = ids.clone();
            }
            Ok(())
        })
    }
    fn flush_response<'a>(
        &'a self,
        event: &'a mut HookEvent,
        response: &'a mut HookResponse,
    ) -> BoxFut<'a, Result<(), PendingContextError>> {
        Box::pin(async move {
            self.call(Action::Flush);
            assert_eq!(event.metadata["_session_just_materialized"], json!(true));
            response.context = Some("flushed Grok context".into());
            Ok(())
        })
    }
}

impl RuleDriver for Script {
    fn evaluate<'a>(
        &'a self,
        input: DriverInput<'a>,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        Box::pin(async move {
            self.call(Action::Rule);
            self.bindings
                .lock()
                .unwrap()
                .push((Action::Rule, input.session_binding.clone()));
            if let Some(error) = &self.rule_error {
                return Err(error.clone());
            }
            assert_eq!(input.deadline, self.deadline);
            assert_eq!(input.project, PassProject::GlobalOnly);
            assert!(!input.supports_model_context);
            assert_eq!(
                input.session_id.map(|v| v.to_string()).as_deref(),
                Some("2851582c-2f9f-463c-852d-7f8bacb39aea")
            );
            assert!(
                input
                    .tool_classes
                    .is_operator_tool(Some("synthetic_operator_tool"))
            );
            assert!(
                !input
                    .tool_classes
                    .is_operator_tool(Some("synthetic_other_tool"))
            );
            if self.rule_unbinds {
                input.event.metadata.remove("_platform_session_id");
            }
            if let Some(rule) = &self.recorded_rule {
                return Ok(rule.evaluate(input).await);
            }
            let outcome = if self.rule_response.decision == HookDecision::Block {
                Outcome::Block
            } else {
                Outcome::ZeroMatch
            };
            Ok(DriverOutcome {
                response: self.rule_response.clone(),
                eager_changes: Default::default(),
                staged_effects: self.rule_staged.clone(),
                outcome,
                audit_records: vec![],
                observed_claim_task_id: None,
            })
        })
    }
    fn outcome_snapshot(&self) -> OutcomeSnapshot {
        panic!("unexpected outcome snapshot")
    }
}

impl DiscoveryResults for Script {
    fn format(&self, result: &CapturedResult) -> Result<String, DispatchError> {
        Ok(result.result.as_str().unwrap().into())
    }

    fn suggested_names(&self, _: &str) -> Result<HashSet<String>, DispatchError> {
        panic!("server inventory does not read skill suggestions")
    }

    fn stage_suggested_names(&self, _: &str, _: &[String]) -> Result<(), DispatchError> {
        panic!("server inventory does not stage skill suggestions")
    }
}

impl HookDiscovery for Script {
    fn list_servers<'a>(
        &'a self,
        project: Uuid,
        name_filter: &'a str,
    ) -> BoxFut<'a, Option<Value>> {
        self.call(Action::Discovery);
        assert_eq!(project.to_string(), GLOBAL_PROJECT_ID);
        assert_eq!(name_filter, "fixture-*");
        Box::pin(async { self.inventory.map(Value::from) })
    }
}

#[derive(Default)]
struct InventoryReceipt(Mutex<Option<StagedEffects>>);

impl ReceiptPreparation for InventoryReceipt {
    fn prepare<'a>(
        &'a self,
        request: ReceiptRequest<'a>,
    ) -> BoxFut<'a, Result<Option<PreparedReceipt>, DispatchError>> {
        Box::pin(async move {
            assert!(
                self.0
                    .lock()
                    .unwrap()
                    .replace(request.staged_effects.clone())
                    .is_none()
            );
            Ok(Some(PreparedReceipt {
                receipt_id: "inventory-receipt".into(),
                original_envelope_id: request.envelope_id.into(),
                delivery_generation: 1,
                force_continue_count: None,
            }))
        })
    }
}

impl ResponseObservers for Script {
    fn enrich<'a>(
        &'a self,
        event: &'a HookEvent,
        response: &'a mut HookResponse,
        _workflow_context: &'a [ContextPart],
    ) -> BoxFut<'a, Result<(), DispatchError>> {
        Box::pin(async move {
            self.call(Action::Enrich);
            for field in [
                "_input_coerced",
                "_raw_tool_input",
                "_validated_apply_command",
            ] {
                assert!(!event.data.contains_key(field));
            }
            *self.observer.lock().unwrap() = Some(response.clone());
            response.display_content = Some("observer enrichment".into());
            Ok(())
        })
    }
    fn broadcast<'a>(
        &'a self,
        _event: &'a HookEvent,
        response: &'a HookResponse,
    ) -> BoxFut<'a, Result<(), DispatchError>> {
        Box::pin(async move {
            self.call(Action::Broadcast);
            self.exported.lock().unwrap().push(response.clone());
            Ok(())
        })
    }
}

impl Webhooks for Script {
    fn blocking<'a>(
        &'a self,
        _event: &'a HookEvent,
        deadline: Instant,
    ) -> BoxFut<'a, Result<Option<HookResponse>, DispatchError>> {
        Box::pin(async move {
            self.call(Action::BlockingWebhook);
            assert_eq!(deadline, self.deadline);
            Ok(self.webhook_response.clone())
        })
    }
    fn dispatch<'a>(
        &'a self,
        _event: &'a HookEvent,
        response: &'a HookResponse,
    ) -> BoxFut<'a, Result<(), DispatchError>> {
        Box::pin(async move {
            self.call(Action::Webhook);
            self.exported.lock().unwrap().push(response.clone());
            Ok(())
        })
    }
    fn close(&self, timeout: Duration) -> BoxFut<'_, Result<(), DispatchError>> {
        Box::pin(async move {
            self.call(Action::Close);
            assert_eq!(timeout, Duration::from_secs(5));
            Ok(())
        })
    }
}

struct Release;
impl AdmissionRelease for Release {
    fn release(&mut self) {}
}

fn event(kind: HookEventType) -> HookEvent {
    HookEvent {
        event_type: kind,
        session_id: "provider".into(),
        source: SessionSource::Claude,
        timestamp: OffsetDateTime::UNIX_EPOCH,
        data: Default::default(),
        machine_id: None,
        cwd: None,
        user_id: None,
        project_id: None,
        task_id: None,
        workflow_id: None,
        metadata: Default::default(),
        lifecycle: Default::default(),
    }
}

fn dispatch(script: &Script, event: &mut HookEvent) -> Result<HookResponse, DispatchError> {
    let manager = HookManager::default();
    let mut release = Release;
    ready(manager.dispatch(
        &script.ports(),
        AdmittedDelivery {
            event,
            receipt_delivery_id: None,
            scope: EpochScope::Local,
            caller: Some(HookCallerScope::Operator),
            received_at: OffsetDateTime::UNIX_EPOCH,
            deadline: script.deadline,
            admission: &mut release,
        },
    ))
}

#[test]
fn sessionless_start_skips_rules_and_webhooks() {
    use Action::*;
    let mut script = Script::new([
        Health,
        Prepare,
        ProjectCached,
        ProjectActive,
        ProjectRecover,
        ProjectLocal,
        PostActivation,
        HandlerExists,
        Briefing,
        Handle,
        Enrich,
        Process,
        Broadcast,
    ]);
    script.bind_session = false;
    script.handler_response = Ok(HookResponse {
        context: Some("registration failed".into()),
        ..Default::default()
    });
    let response = dispatch(&script, &mut event(HookEventType::SessionStart)).unwrap();
    assert_eq!(response.context.as_deref(), Some("registration failed"));
    assert_eq!(response.display_content, None);
    assert_eq!(
        script.exported.lock().unwrap()[0]
            .display_content
            .as_deref(),
        Some("observer enrichment")
    );
    script.finished();
}

#[test]
fn startup_context_precedes_observer_copy() {
    use Action::*;
    let mut script = Script::new([
        Health,
        Prepare,
        ProjectCached,
        ProjectActive,
        ProjectRecover,
        ProjectLocal,
        PostActivation,
        HandlerExists,
        Briefing,
        Handle,
        Enrich,
        Process,
        Broadcast,
    ]);
    script.bind_session = false;
    script.handler_response = Ok(HookResponse {
        context: Some("handler".into()),
        reason: Some("blocked".into()),
        decision: HookDecision::Block,
        ..Default::default()
    });
    let mut start = event(HookEventType::SessionStart);
    start.metadata.insert(
        "_startup_context".into(),
        json!([["startup", "startup text"]]),
    );
    start
        .metadata
        .insert("_startup_system_message".into(), json!("startup message"));
    let response = dispatch(&script, &mut start).unwrap();
    assert_eq!(response.context.as_deref(), Some("startup text\n\nhandler"));
    assert_eq!(response.system_message.as_deref(), Some("startup message"));
    let observer = script.observer.lock().unwrap();
    assert_eq!(observer.as_ref(), Some(&response));
    assert!(!start.metadata.contains_key("_startup_context"));
    assert!(!start.metadata.contains_key("_startup_system_message"));
    script.finished();
}

#[test]
fn rule_block_short_circuits() {
    use Action::*;
    let mut script = Script::new([
        Health,
        ProjectCached,
        ProjectActive,
        ProjectRecover,
        ProjectLocal,
        Prepare,
        DeferredCheck,
        PostActivation,
        HandlerExists,
        Briefing,
        Reconcile,
        ToolClasses,
        Rule,
        Enrich,
        Process,
        Broadcast,
        Webhook,
    ]);
    script.rule_response = HookResponse {
        decision: HookDecision::Block,
        reason: Some("fixture refusal".into()),
        ..Default::default()
    };
    let response = dispatch(&script, &mut event(HookEventType::BeforeTool)).unwrap();
    assert_eq!(response, script.rule_response);
    assert_eq!(script.exported.lock().unwrap().len(), 2);
    script.finished();
}

/// Observers whose enrichment never ends.
struct StuckEnrichment;

impl ResponseObservers for StuckEnrichment {
    fn enrich<'a>(
        &'a self,
        _event: &'a HookEvent,
        _response: &'a mut HookResponse,
        _workflow_context: &'a [ContextPart],
    ) -> BoxFut<'a, Result<(), DispatchError>> {
        Box::pin(std::future::pending())
    }

    fn broadcast<'a>(
        &'a self,
        _event: &'a HookEvent,
        _response: &'a HookResponse,
    ) -> BoxFut<'a, Result<(), DispatchError>> {
        Box::pin(async { Ok(()) })
    }
}

/// An enrichment the hook's cutoff ends leaves a denial as the rule gave it. No step that may wait
/// starts past the cutoff, so `Process` is never called: the script panics on a call it lacks.
#[test]
fn a_cut_enrichment_leaves_a_denial() {
    use Action::*;
    let mut script = Script::new([
        Health,
        ProjectCached,
        ProjectActive,
        ProjectRecover,
        ProjectLocal,
        Prepare,
        DeferredCheck,
        PostActivation,
        HandlerExists,
        Briefing,
        Reconcile,
        ToolClasses,
        Rule,
        Webhook,
    ]);
    script.rule_response = HookResponse {
        decision: HookDecision::Block,
        reason: Some("fixture refusal".into()),
        ..Default::default()
    };
    let ports = DispatchPorts {
        observers: &StuckEnrichment,
        ..script.ports()
    };
    // Never connects: only its capture is used.
    let pool = Pool::build(
        "postgresql://fixture@127.0.0.1:1/fixture_test",
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-ingress-cut-enrichment-test".into(),
            acquire_timeout: Duration::from_secs(1),
        },
    )
    .unwrap();
    let mut delivery = event(HookEventType::BeforeTool);
    let mut release = Release;
    let response = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap()
        .block_on(async {
            let cutoff = Instant::now() + Duration::from_millis(200);
            let capture = pool
                .capture_fence()
                .with_cutoff(cutoff.into(), Duration::from_secs(1));
            let manager = HookManager::default();
            let answer = capture.scope(manager.dispatch(
                &ports,
                AdmittedDelivery {
                    event: &mut delivery,
                    receipt_delivery_id: None,
                    scope: EpochScope::Local,
                    caller: Some(HookCallerScope::Operator),
                    received_at: OffsetDateTime::UNIX_EPOCH,
                    deadline: script.deadline,
                    admission: &mut release,
                },
            ));
            tokio::time::timeout(Duration::from_secs(10), answer).await
        })
        .expect("the enrichment was not cut")
        .unwrap();
    assert_eq!(response, script.rule_response);
    script.finished();
}

fn first_turn_inventory(
    inventory: Option<&'static str>,
    decision: HookDecision,
) -> (HookResponse, StagedEffects) {
    use Action::*;
    let mut calls = vec![
        Health,
        ProjectCached,
        ProjectActive,
        ProjectRecover,
        ProjectLocal,
        Prepare,
        DeferredCheck,
        PostActivation,
        HandlerExists,
        Briefing,
        Reconcile,
        ToolClasses,
        Rule,
        Discovery,
    ];
    if decision == HookDecision::Allow {
        calls.extend([BlockingWebhook, Handle]);
    }
    calls.extend([Enrich, Process, Broadcast, Webhook]);
    let mut script = Script::new(calls);
    script.inventory = inventory;
    script.rule_response.decision = decision;
    script.rule_response.reason =
        (decision == HookDecision::Block).then(|| "fixture rule block".into());
    script.rule_response.metadata.insert(
        "mcp_calls".into(),
        json!([
            {"server": "fixture", "tool": "other", "inject_result": true},
            {
                "server": "_proxy", "tool": "list_mcp_servers", "inject_result": true,
                "arguments": {"name_filter": "fixture-*", "project_id": "untrusted"}
            }
        ]),
    );
    let ports = DispatchPorts {
        discovery: Some(&script),
        ..script.ports()
    };
    let receipt = Arc::new(InventoryReceipt::default());
    let manager = HookManager::default().with_receipt_preparation(receipt.clone());
    let mut delivery = event(HookEventType::BeforeAgent);
    let mut release = Release;
    let response = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap()
        .block_on(manager.dispatch(
            &ports,
            AdmittedDelivery {
                event: &mut delivery,
                receipt_delivery_id: Some("inventory-delivery"),
                scope: EpochScope::Local,
                caller: Some(HookCallerScope::Operator),
                received_at: OffsetDateTime::UNIX_EPOCH,
                deadline: script.deadline,
                admission: &mut release,
            },
        ))
        .unwrap();
    script.finished();
    let staged = receipt.0.lock().unwrap().take().unwrap();
    (response, staged)
}

#[test]
fn first_turn_inventory_runs_before_the_handler_in_verified_scope() {
    let (response, staged) = first_turn_inventory(Some("fixture inventory"), HookDecision::Allow);
    assert_eq!(
        response.context_contributors(),
        [(
            "mcp:_proxy/list_mcp_servers".into(),
            "fixture inventory".into()
        )]
    );
    assert_eq!(
        staged.session_id,
        Some(json!("2851582c-2f9f-463c-852d-7f8bacb39aea"))
    );
    assert_eq!(
        staged.session_variables,
        Some(json!({"servers_listed": true}))
    );
}

/// Python marks the session once the listing is queued, whatever the
/// inventory returns (workflows/engine/core.py:467-478), so a failed read does not retry.
#[test]
fn first_turn_inventory_failure_preserves_decision_and_marks_listed() {
    for decision in [HookDecision::Allow, HookDecision::Block] {
        let (response, staged) = first_turn_inventory(None, decision);
        assert_eq!(response.decision, decision);
        if decision == HookDecision::Block {
            assert_eq!(response.reason.as_deref(), Some("fixture rule block"));
        }
        assert!(response.context_contributors().is_empty());
        assert_eq!(
            staged.session_id,
            Some(json!("2851582c-2f9f-463c-852d-7f8bacb39aea"))
        );
        assert_eq!(
            staged.session_variables,
            Some(json!({"servers_listed": true}))
        );
    }
}

#[test]
fn apply_rewrite_patch_is_cli_only() {
    use Action::*;
    let mut script = Script::new([
        Health,
        ProjectCached,
        ProjectActive,
        ProjectRecover,
        ProjectLocal,
        Prepare,
        DeferredCheck,
        PostActivation,
        HandlerExists,
        Briefing,
        Reconcile,
        ToolClasses,
        Rule,
        BlockingWebhook,
        Handle,
        Enrich,
        Process,
        Broadcast,
        Webhook,
    ]);
    let patch = json!({"command":"synthetic rewritten input"});
    script.handler_response = Ok(HookResponse {
        modified_input: patch.as_object().cloned(),
        ..Default::default()
    });
    let mut delivery = event(HookEventType::BeforeTool);
    delivery.data = json!({"_validated_apply_command":"synthetic rewrite marker", "_input_coerced":true, "_raw_tool_input":{}}).as_object().unwrap().clone();
    let response = dispatch(&script, &mut delivery).unwrap();
    assert_eq!(response.modified_input.as_ref(), patch.as_object());
    let exports = script.exported.lock().unwrap();
    assert_eq!(exports.len(), 2);
    assert!(exports.iter().all(|export| export.modified_input.is_none()));
    script.finished();
}

#[test]
fn session_start_and_grok_postcompact_run_handler_before_rules() {
    use Action::*;
    for (kind, source, calls) in [
        (
            HookEventType::SessionStart,
            SessionSource::Claude,
            vec![
                Health,
                Prepare,
                ProjectCached,
                ProjectActive,
                ProjectRecover,
                ProjectLocal,
                PostActivation,
                HandlerExists,
                Briefing,
                Handle,
                Reconcile,
                ToolClasses,
                Rule,
                BlockingWebhook,
                Enrich,
                Process,
                Broadcast,
                Webhook,
            ],
        ),
        (
            HookEventType::PostCompact,
            SessionSource::Grok,
            vec![
                Health,
                ProjectCached,
                ProjectActive,
                ProjectRecover,
                ProjectLocal,
                Prepare,
                DeferredCheck,
                PostActivation,
                HandlerExists,
                Briefing,
                Handle,
                ToolClasses,
                Rule,
                BlockingWebhook,
                Enrich,
                Process,
                Broadcast,
                Webhook,
            ],
        ),
    ] {
        let script = Script::new(calls);
        let mut delivery = event(kind);
        delivery.source = source;
        let response = dispatch(&script, &mut delivery).unwrap();
        assert_eq!(response.decision, HookDecision::Allow);
        script.finished();
    }
}

fn start_failure(error: HandlerError) -> Script {
    use Action::*;
    let mut script = Script::new([
        Health,
        Prepare,
        ProjectCached,
        ProjectActive,
        ProjectRecover,
        ProjectLocal,
        PostActivation,
        HandlerExists,
        Briefing,
        Handle,
    ]);
    script.handler_response = Err(error);
    script
}

#[test]
fn outer_ingress_error_mapping_preserves_other_failures() {
    let script = start_failure(HandlerError::Ingress {
        reason: "fixture refusal".into(),
    });
    assert_eq!(
        dispatch(&script, &mut event(HookEventType::SessionStart)),
        Ok(HookResponse {
            decision: HookDecision::Block,
            reason: Some("fixture refusal".into()),
            ..Default::default()
        }),
    );
    script.finished();
}

#[test]
fn ordinary_handler_error_retains_allow_diagnostic() {
    let script = start_failure(HandlerError::Handler {
        message: "fixture handler error".into(),
    });
    assert_eq!(
        dispatch(&script, &mut event(HookEventType::SessionStart)),
        Ok(HookResponse {
            reason: Some("Handler error: fixture handler error".into()),
            ..Default::default()
        }),
    );
    script.finished();
}

#[test]
fn unavailable_handler_does_not_become_allow() {
    let error = HandlerError::SeamUnavailable {
        message: "fixture seam".into(),
    };
    let script = start_failure(error.clone());
    assert_eq!(
        dispatch(&script, &mut event(HookEventType::SessionStart)),
        Err(DispatchError::Handler(error))
    );
    script.finished();
}

fn non_start_handler_failures(
    error: HandlerError,
) -> Vec<(
    HookEventType,
    SessionSource,
    Result<HookResponse, DispatchError>,
)> {
    use Action::*;
    let mut observations = Vec::new();
    for (kind, source, suffix) in [
        (
            HookEventType::BeforeTool,
            SessionSource::Claude,
            vec![Reconcile, ToolClasses, Rule, BlockingWebhook, Handle],
        ),
        (
            HookEventType::SessionEnd,
            SessionSource::Claude,
            vec![ToolClasses, Rule, BlockingWebhook, Handle],
        ),
        (
            HookEventType::PostCompact,
            SessionSource::Grok,
            vec![Handle],
        ),
    ] {
        let mut script = Script::new(
            [
                Health,
                ProjectCached,
                ProjectActive,
                ProjectRecover,
                ProjectLocal,
                Prepare,
                DeferredCheck,
                PostActivation,
                HandlerExists,
                Briefing,
            ]
            .into_iter()
            .chain(suffix),
        );
        script.handler_response = Err(error.clone());
        let mut delivery = event(kind);
        delivery.source = source;
        let result = dispatch(&script, &mut delivery);
        script.finished();
        observations.push((kind, source, result));
    }
    observations
}

#[test]
fn non_start_invoked_handler_ingress_error_retains_allow_diagnostic() {
    let observed = non_start_handler_failures(HandlerError::Ingress {
        reason: "fixture handler ingress error".into(),
    });
    let response = Ok(HookResponse {
        reason: Some("Handler error: fixture handler ingress error".into()),
        ..Default::default()
    });
    assert_eq!(
        observed,
        vec![
            (
                HookEventType::BeforeTool,
                SessionSource::Claude,
                response.clone()
            ),
            (
                HookEventType::SessionEnd,
                SessionSource::Claude,
                response.clone()
            ),
            (HookEventType::PostCompact, SessionSource::Grok, response),
        ],
    );
}

#[test]
fn non_start_unavailable_handler_stays_typed_born_passing() {
    let error = HandlerError::SeamUnavailable {
        message: "fixture unbound handler".into(),
    };
    let observed = non_start_handler_failures(error.clone());
    let response = Err(DispatchError::Handler(error));
    assert_eq!(
        observed,
        vec![
            (
                HookEventType::BeforeTool,
                SessionSource::Claude,
                response.clone()
            ),
            (
                HookEventType::SessionEnd,
                SessionSource::Claude,
                response.clone()
            ),
            (HookEventType::PostCompact, SessionSource::Grok, response),
        ],
    );
}

#[test]
fn webhook_dispatcher_closes_with_python_wait() {
    let script = Script::new([Action::Close]);
    assert_eq!(ready(HookManager::default().close(&script)), Ok(()));
    script.finished();
}

#[test]
fn admitted_dispatch_correlates_all_seven_m7_fields_before_preparation() {
    use Action::*;
    use gobby_core::json::Json;
    use gobby_workflows::event::{TurnDisposition, WaitKind, WaitResolution};
    for (data_cursor, expected_cursor) in [
        (json!(null), Json::Null),
        (json!(true), Json::Bool(true)),
        (json!(false), Json::Bool(false)),
        (json!("opaque"), Json::Str("opaque".into())),
        (json!(u64::MAX), Json::Int(u64::MAX.to_string())),
    ] {
        let mut script = Script::new([
            Health,
            ProjectCached,
            ProjectActive,
            ProjectRecover,
            ProjectLocal,
            Prepare,
            DeferredCheck,
            PostActivation,
            HandlerExists,
        ]);
        script.has_handler = false;
        let mut delivery = event(HookEventType::BeforeTool);
        delivery.lifecycle.turn_disposition = TurnDisposition::Completed;
        delivery.lifecycle.wait_kind = Some(WaitKind::Input);
        delivery.lifecycle.wait_resolution = Some(WaitResolution::Resumed);
        delivery.data = json!({"turn_id":"", "turnId":"provider-turn", "prompt_id":"other", "requestId":"provider-request", "transcript_cursor":data_cursor, "protocol_cursor":"masked"}).as_object().unwrap().clone();
        assert_eq!(
            dispatch(&script, &mut delivery),
            Ok(HookResponse::default())
        );
        let expected: Vec<(String, Json)> = vec![
            ("turn_disposition".into(), Json::Str("completed".into())),
            ("wait_kind".into(), Json::Str("input".into())),
            ("wait_token".into(), Json::Str("provider-request".into())),
            ("wait_resolution".into(), Json::Str("resumed".into())),
            (
                "provider_turn_key".into(),
                Json::Str("provider-turn".into()),
            ),
            ("request_id".into(), Json::Str("provider-request".into())),
            ("protocol_cursor".into(), expected_cursor),
        ];
        assert_eq!(
            script
                .lifecycle
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .wire_fields(),
            expected
        );
        assert_eq!(delivery.lifecycle.wire_fields(), expected);
        script.finished();
    }
}

impl ProjectReads for Script {
    fn by_session_id<'a>(
        &'a self,
        _session_id: &'a str,
    ) -> BoxFut<'a, Result<Option<ProjectSession>, DispatchError>> {
        panic!("unexpected project session-id hint")
    }
    fn cached_session<'a>(
        &'a self,
        _event: &'a HookEvent,
    ) -> BoxFut<'a, Result<Option<ProjectSession>, DispatchError>> {
        Box::pin(async {
            self.call(Action::ProjectCached);
            Ok(None)
        })
    }
    fn active_session<'a>(
        &'a self,
        _event: &'a HookEvent,
    ) -> BoxFut<'a, Result<Option<ProjectSession>, DispatchError>> {
        Box::pin(async {
            self.call(Action::ProjectActive);
            Ok(None)
        })
    }
    fn recover_session<'a>(
        &'a self,
        _event: &'a HookEvent,
    ) -> BoxFut<'a, Result<Option<ProjectSession>, DispatchError>> {
        Box::pin(async {
            self.call(Action::ProjectRecover);
            Ok(None)
        })
    }
    fn checkouts<'a>(
        &'a self,
        _machine_id: &'a str,
    ) -> BoxFut<'a, Result<Vec<ProjectCheckout>, DispatchError>> {
        panic!("unexpected node checkout read")
    }
    fn current_context(&self) -> BoxFut<'_, Result<Option<String>, DispatchError>> {
        panic!("unexpected current context")
    }
    fn local_project<'a>(
        &'a self,
        _cwd: Option<&'a str>,
    ) -> BoxFut<'a, Result<Option<String>, DispatchError>> {
        Box::pin(async {
            self.call(Action::ProjectLocal);
            if let Some(error) = &self.project_error {
                Err(error.clone())
            } else {
                Ok(None)
            }
        })
    }
}

mod corpus;
mod handler_effects;
mod replay;
mod scope;

#[test]
fn unavailable_driver_does_not_continue_to_webhook_or_handler() {
    use Action::*;
    let mut script = Script::new([
        Health,
        ProjectCached,
        ProjectActive,
        ProjectRecover,
        ProjectLocal,
        Prepare,
        DeferredCheck,
        PostActivation,
        HandlerExists,
        Briefing,
        Reconcile,
        ToolClasses,
        Rule,
    ]);
    script.rule_error = Some(DriverError::SeamUnavailable);
    assert_eq!(
        dispatch(&script, &mut event(HookEventType::BeforeTool)),
        Err(DispatchError::Rule(DriverError::SeamUnavailable))
    );
    script.finished();
}

#[test]
fn project_resolver_refusal_stops_before_rule_pass() {
    use Action::*;
    let mut script = Script::new([
        Health,
        ProjectCached,
        ProjectActive,
        ProjectRecover,
        ProjectLocal,
    ]);
    let failure = DispatchError::ProjectUnavailable {
        reason: "resolver unavailable".into(),
    };
    script.project_error = Some(failure.clone());
    assert_eq!(
        dispatch(&script, &mut event(HookEventType::BeforeTool)),
        Err(failure)
    );
    script.finished();
}

#[test]
fn retryable_managed_run_failure_propagates_before_mutations() {
    use Action::*;
    let mut script = Script::new([
        Health,
        ProjectCached,
        ProjectActive,
        ProjectRecover,
        ProjectLocal,
        Prepare,
    ]);
    let failure = DispatchError::ManagedRunRetryable {
        reason: "provisional finalize incomplete".into(),
    };
    script.prepare_error = Some(failure.clone());
    assert_eq!(
        dispatch(&script, &mut event(HookEventType::Stop)),
        Err(failure)
    );
    script.finished();
}

#[test]
fn admitted_m7_retains_exact_prepopulated_full_width_cursor_and_values() {
    use Action::*;
    use gobby_core::json::Json;
    use gobby_workflows::event::HookLifecycle;
    let mut script = Script::new([
        Health,
        ProjectCached,
        ProjectActive,
        ProjectRecover,
        ProjectLocal,
        Prepare,
        DeferredCheck,
        PostActivation,
        HandlerExists,
    ]);
    script.has_handler = false;
    let fields: Vec<(String, Json)> = vec![
        (
            "turn_disposition".into(),
            Json::Str("ended_non_user".into()),
        ),
        ("wait_kind".into(), Json::Null),
        ("wait_token".into(), Json::Str("existing-token".into())),
        ("wait_resolution".into(), Json::Null),
        (
            "provider_turn_key".into(),
            Json::Str("existing-turn".into()),
        ),
        ("request_id".into(), Json::Str("existing-request".into())),
        (
            "protocol_cursor".into(),
            Json::Int("18446744073709551616012345".into()),
        ),
    ];
    let mut delivery = event(HookEventType::BeforeTool);
    delivery.lifecycle = HookLifecycle::from_wire(&fields).unwrap();
    delivery.data = json!({"turnId":"ignore", "requestId":"ignore", "transcript_cursor":false})
        .as_object()
        .unwrap()
        .clone();
    assert_eq!(
        dispatch(&script, &mut delivery),
        Ok(HookResponse::default())
    );
    assert_eq!(
        script
            .lifecycle
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .wire_fields(),
        fields
    );
    assert_eq!(delivery.lifecycle.wire_fields(), fields);
    script.finished();
}

#[test]
fn grok_deferral_flush_and_briefing_keep_order() {
    use Action::*;
    let mut script = Script::new([
        Health,
        ProjectCached,
        ProjectActive,
        ProjectRecover,
        ProjectLocal,
        Prepare,
        DeferredCheck,
        Activate,
        Flush,
    ]);
    script.deferred_response = Some(HookResponse::default());
    let mut delivery = event(HookEventType::BeforeAgent);
    delivery.source = SessionSource::Grok;
    let response = dispatch(&script, &mut delivery).unwrap();
    assert_eq!(response.context.as_deref(), Some("flushed Grok context"));
    assert!(!delivery.metadata.contains_key("_session_just_materialized"));
    script.finished();
}

#[test]
fn admitted_m7_default_fields_reach_preparation() {
    use Action::*;
    use gobby_core::json::Json;
    let mut script = Script::new([
        Health,
        ProjectCached,
        ProjectActive,
        ProjectRecover,
        ProjectLocal,
        Prepare,
        DeferredCheck,
        PostActivation,
        HandlerExists,
    ]);
    script.has_handler = false;
    let mut delivery = event(HookEventType::BeforeTool);
    assert_eq!(
        dispatch(&script, &mut delivery),
        Ok(HookResponse::default())
    );
    let expected = vec![
        ("turn_disposition".into(), Json::Str("unknown".into())),
        ("wait_kind".into(), Json::Null),
        ("wait_token".into(), Json::Null),
        ("wait_resolution".into(), Json::Null),
        ("provider_turn_key".into(), Json::Null),
        ("request_id".into(), Json::Null),
        ("protocol_cursor".into(), Json::Null),
    ];
    assert_eq!(
        script
            .lifecycle
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .wire_fields(),
        expected
    );
    script.finished();
}

#[test]
fn unbound_rule_driver_refuses_at_real_dispatch_boundary() {
    use Action::*;
    let script = Script::new([
        Health,
        ProjectCached,
        ProjectActive,
        ProjectRecover,
        ProjectLocal,
        Prepare,
        DeferredCheck,
        PostActivation,
        HandlerExists,
        Briefing,
        Reconcile,
        ToolClasses,
    ]);
    let ports = DispatchPorts {
        rules: &crate::pipeline::rules::UnboundRuleDriver,
        ..script.ports()
    };
    let manager = HookManager::default();
    let mut delivery = event(HookEventType::BeforeTool);
    let mut release = Release;
    assert_eq!(
        ready(manager.dispatch(
            &ports,
            AdmittedDelivery {
                event: &mut delivery,
                receipt_delivery_id: None,
                scope: EpochScope::Local,
                caller: Some(HookCallerScope::Operator),
                received_at: OffsetDateTime::UNIX_EPOCH,
                deadline: script.deadline,
                admission: &mut release,
            }
        )),
        Err(DispatchError::Rule(DriverError::SeamUnavailable))
    );
    script.finished();
}

fn m7_alias_script() -> Script {
    use Action::*;
    let mut script = Script::new([
        Health,
        ProjectCached,
        ProjectActive,
        ProjectRecover,
        ProjectLocal,
        Prepare,
        DeferredCheck,
        PostActivation,
        HandlerExists,
    ]);
    script.has_handler = false;
    script
}

#[test]
fn admitted_m7_float_alias_is_absent_not_rounded() {
    // A raw integer wider than u64 currently reaches this boundary as a float.
    // Both that input and a fractional value must disappear, never round to an integer.
    for alias in [
        json!(1.25),
        serde_json::from_str("18446744073709551616012345").unwrap(),
    ] {
        assert!(alias.as_number().unwrap().is_f64());
        let script = m7_alias_script();
        let mut delivery = event(HookEventType::BeforeTool);
        delivery.data.insert("transcript_cursor".into(), alias);
        delivery
            .data
            .insert("protocol_cursor".into(), json!("masked"));
        assert_eq!(
            dispatch(&script, &mut delivery),
            Ok(HookResponse::default())
        );
        assert_eq!(
            script
                .lifecycle
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .protocol_cursor,
            None
        );
        assert_eq!(delivery.lifecycle.protocol_cursor, None);
        script.finished();
    }
}

#[test]
fn admitted_m7_negative_integer_alias_is_preserved() {
    use gobby_core::json::Json;
    let script = m7_alias_script();
    let mut delivery = event(HookEventType::BeforeTool);
    delivery.data.insert("transcript_cursor".into(), json!(-42));
    assert_eq!(
        dispatch(&script, &mut delivery),
        Ok(HookResponse::default())
    );
    assert_eq!(
        script
            .lifecycle
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .protocol_cursor
            .as_ref()
            .unwrap()
            .as_ref(),
        &Json::Int("-42".into())
    );
    assert_eq!(
        delivery
            .lifecycle
            .protocol_cursor
            .as_ref()
            .unwrap()
            .as_ref(),
        &Json::Int("-42".into())
    );
    script.finished();
}

/// The event metadata key the deferred activation leaves its synthetic start pass's staged
/// effects under.
const STARTUP_STAGED: &str = "_startup_staged_effects";

/// Dispatch `delivery` with a receipt owner bound, routed to a receipt when `routed`, and
/// return the result with the staged effects the receipt was prepared with.
fn startup_delivery(
    script: &Script,
    delivery: &mut HookEvent,
    routed: bool,
) -> (Result<HookResponse, DispatchError>, Option<StagedEffects>) {
    let receipt = Arc::new(InventoryReceipt::default());
    let manager = HookManager::default().with_receipt_preparation(receipt.clone());
    let mut release = Release;
    let result = ready(manager.dispatch(
        &script.ports(),
        AdmittedDelivery {
            event: delivery,
            receipt_delivery_id: routed.then_some("startup-delivery"),
            scope: EpochScope::Local,
            caller: Some(HookCallerScope::Operator),
            received_at: OffsetDateTime::UNIX_EPOCH,
            deadline: script.deadline,
            admission: &mut release,
        },
    ));
    let staged = receipt.0.lock().unwrap().take();
    (result, staged)
}

/// The phases of a deferred activation that answers nothing, up to the delivery's own pass.
fn activated_prompt_calls() -> Vec<Action> {
    use Action::*;
    vec![
        Health,
        ProjectCached,
        ProjectActive,
        ProjectRecover,
        ProjectLocal,
        Prepare,
        DeferredCheck,
        Activate,
        PostActivation,
        HandlerExists,
        Briefing,
        Reconcile,
        ToolClasses,
        Rule,
    ]
}

#[test]
fn startup_staged_effects_merge_under_the_delivery_receipt() {
    use Action::*;
    let mut calls = activated_prompt_calls();
    calls.extend([BlockingWebhook, Handle, Enrich, Process, Broadcast, Webhook]);
    let mut script = Script::new(calls);
    script.activate_deferred = true;
    script.startup_staged = Some(json!({
        "session_variables": {"started": true, "shared": "startup"},
        "pending_message_ids": ["startup-message"],
    }));
    script.rule_staged = StagedEffects {
        session_variables: Some(json!({"shared": "delivery"})),
        ..Default::default()
    };
    let mut delivery = event(HookEventType::BeforeAgent);
    let (result, staged) = startup_delivery(&script, &mut delivery, true);
    result.unwrap();
    script.finished();
    let staged = staged.expect("the delivery's receipt was prepared");
    assert_eq!(
        staged.session_variables,
        Some(json!({"started": true, "shared": "delivery"})),
        "startup first, the delivery wins"
    );
    assert_eq!(staged.pending_message_ids, Some(json!(["startup-message"])));
    assert!(!delivery.metadata.contains_key(STARTUP_STAGED));
}

#[test]
fn a_blocked_start_keeps_its_staged_effects_in_the_receipt() {
    use Action::*;
    let mut script = Script::new([
        Health,
        ProjectCached,
        ProjectActive,
        ProjectRecover,
        ProjectLocal,
        Prepare,
        DeferredCheck,
        Activate,
        Flush,
    ]);
    script.deferred_response = Some(HookResponse {
        decision: HookDecision::Block,
        reason: Some("startup refused".into()),
        ..Default::default()
    });
    script.startup_staged = Some(json!({"session_variables": {"started": true}}));
    let mut delivery = event(HookEventType::BeforeAgent);
    delivery.source = SessionSource::Grok;
    let (result, staged) = startup_delivery(&script, &mut delivery, true);
    let response = result.unwrap();
    script.finished();
    assert_eq!(response.decision, HookDecision::Block);
    assert_eq!(response.reason.as_deref(), Some("startup refused"));
    let staged = staged.expect("a blocked start still prepares the delivery's receipt");
    assert_eq!(staged.session_variables, Some(json!({"started": true})));
}

#[test]
fn startup_staged_effects_the_activation_did_not_write_never_reach_the_receipt() {
    use Action::*;
    let mut calls = activated_prompt_calls();
    calls.extend([BlockingWebhook, Handle, Enrich, Process, Broadcast, Webhook]);
    let mut script = Script::new(calls);
    script.activate_deferred = true;
    let mut delivery = event(HookEventType::BeforeAgent);
    delivery.metadata.insert(
        STARTUP_STAGED.into(),
        json!({"session_variables": {"forged": true}}),
    );
    let (result, staged) = startup_delivery(&script, &mut delivery, true);
    result.unwrap();
    script.finished();
    assert!(staged.expect("the delivery's receipt was prepared") == StagedEffects::default());
    assert!(
        !delivery.metadata.contains_key(STARTUP_STAGED),
        "an inbound key is dropped before the activation runs"
    );
}

#[test]
fn startup_staged_effects_without_a_receipt_route_refuse() {
    let mut script = Script::new(activated_prompt_calls());
    script.activate_deferred = true;
    script.startup_staged = Some(json!({"session_variables": {"started": true}}));
    let mut delivery = event(HookEventType::BeforeAgent);
    let (result, staged) = startup_delivery(&script, &mut delivery, false);
    assert!(
        matches!(
            result,
            Err(DispatchError::Rule(DriverError::SeamUnavailable))
        ),
        "{result:?}"
    );
    assert!(staged.is_none());
    script.finished();
}

/// Dispatch `delivery` for a caller that prepares its own receipt: a receipt owner is bound
/// but the delivery names no receipt route. Returns the result, what was handed to the caller,
/// and the staged effects the bound owner was asked to prepare, if any.
fn carried_delivery(
    script: &Script,
    delivery: &mut HookEvent,
) -> (
    Result<HookResponse, DispatchError>,
    StagedEffects,
    Option<StagedEffects>,
) {
    let receipt = Arc::new(InventoryReceipt::default());
    let manager = HookManager::default().with_receipt_preparation(receipt.clone());
    let mut release = Release;
    let mut carried = StagedEffects::default();
    let result = ready(manager.dispatch_carrying(
        &script.ports(),
        AdmittedDelivery {
            event: delivery,
            receipt_delivery_id: None,
            scope: EpochScope::Local,
            caller: Some(HookCallerScope::Operator),
            received_at: OffsetDateTime::UNIX_EPOCH,
            deadline: script.deadline,
            admission: &mut release,
        },
        &mut carried,
    ));
    let staged = receipt.0.lock().unwrap().take();
    (result, carried, staged)
}

/// A caller that prepares the delivery's one receipt itself gets the effects the delivery
/// would have settled under a receipt, startup first and the delivery's own winning, instead
/// of a refusal. Nothing is prepared here, and `dispatch` still refuses the same input
/// (`startup_staged_effects_without_a_receipt_route_refuse`).
#[test]
fn dispatch_carrying_hands_out_unsettled_startup_effects() {
    use Action::*;
    let mut calls = activated_prompt_calls();
    calls.extend([BlockingWebhook, Handle, Enrich, Process, Broadcast, Webhook]);
    let mut script = Script::new(calls);
    script.activate_deferred = true;
    script.startup_staged = Some(json!({
        "session_variables": {"started": true, "shared": "startup"},
        "pending_message_ids": ["startup-message"],
    }));
    script.rule_staged = StagedEffects {
        session_variables: Some(json!({"shared": "delivery"})),
        ..Default::default()
    };
    let mut delivery = event(HookEventType::BeforeAgent);
    let (result, carried, prepared) = carried_delivery(&script, &mut delivery);
    assert_eq!(
        carried.session_variables,
        Some(json!({"started": true, "shared": "delivery"})),
        "the merged set is handed out, startup first and the delivery winning: {result:?}"
    );
    assert_eq!(
        carried.pending_message_ids,
        Some(json!(["startup-message"]))
    );
    assert!(prepared.is_none(), "no receipt is prepared here");
    assert!(
        result.is_ok(),
        "a carried delivery is not refused: {result:?}"
    );
    assert!(!delivery.metadata.contains_key(STARTUP_STAGED));
    script.finished();
}

/// The phases of a deferred activation that answers nothing, through post-activation.
fn activated_until_post_activation() -> Vec<Action> {
    use Action::*;
    vec![
        Health,
        ProjectCached,
        ProjectActive,
        ProjectRecover,
        ProjectLocal,
        Prepare,
        DeferredCheck,
        Activate,
        PostActivation,
    ]
}

/// What the activation stages in the early-exit rows.
fn started() -> Value {
    json!({"session_variables": {"started": true}})
}

#[test]
fn a_post_activation_answer_keeps_startup_staged_effects_in_the_receipt() {
    let mut script = Script::new(activated_until_post_activation());
    script.activate_deferred = true;
    script.startup_staged = Some(started());
    script.post_activation_response = Some(HookResponse {
        reason: Some("post-activation answer".into()),
        ..Default::default()
    });
    let mut delivery = event(HookEventType::BeforeAgent);
    let (result, staged) = startup_delivery(&script, &mut delivery, true);
    let response = result.unwrap();
    script.finished();
    assert_eq!(response.reason.as_deref(), Some("post-activation answer"));
    let staged = staged.expect("the post-activation answer prepares the delivery's receipt");
    assert_eq!(staged.session_variables, Some(json!({"started": true})));
}

#[test]
fn a_delivery_without_a_handler_keeps_startup_staged_effects_in_the_receipt() {
    let mut calls = activated_until_post_activation();
    calls.push(Action::HandlerExists);
    let mut script = Script::new(calls);
    script.activate_deferred = true;
    script.has_handler = false;
    script.startup_staged = Some(started());
    let mut delivery = event(HookEventType::BeforeAgent);
    let (result, staged) = startup_delivery(&script, &mut delivery, true);
    let response = result.unwrap();
    script.finished();
    assert_eq!(response.decision, HookDecision::Allow);
    assert_eq!(response.reason, None);
    assert!(response.metadata.contains_key("_gobby_delivery_receipt"));
    let staged = staged.expect("a handlerless delivery prepares its receipt");
    assert_eq!(staged.session_variables, Some(json!({"started": true})));
}

fn carrying_grok_response_script() -> Script {
    use Action::*;
    let mut script = Script::new([
        Health,
        ProjectCached,
        ProjectActive,
        ProjectRecover,
        ProjectLocal,
        Prepare,
        DeferredCheck,
        PostActivation,
        HandlerExists,
        Briefing,
        Reconcile,
        ToolClasses,
        Rule,
        BlockingWebhook,
        Handle,
        Enrich,
        Process,
        Broadcast,
        Webhook,
    ]);
    script.rule_staged.grok_context_ids = Some(json!(["turn:delivery", "turn:shared"]));
    script.grok_rendered_ids = Some(json!(["turn:owner", "turn:shared", "turn:owner"]));
    script
}

#[test]
fn carrying_grok_response_appends_owner_context_to_delivery_context() {
    let script = carrying_grok_response_script();
    let mut event = event(HookEventType::BeforeTool);
    event.source = SessionSource::Grok;

    let (result, carried, prepared) = carried_delivery(&script, &mut event);

    let response = result.expect("the Grok response is carried");
    script.finished();
    assert_eq!(
        carried.grok_context_ids,
        Some(json!(["turn:delivery", "turn:shared", "turn:owner"]))
    );
    assert!(!response.metadata.contains_key("_gobby_staged_effects"));
    assert!(prepared.is_none());
}

#[test]
fn carrying_blocked_grok_response_leaves_owner_context_unconsumed() {
    let mut script = carrying_grok_response_script();
    script.handler_response = Ok(HookResponse {
        decision: HookDecision::Block,
        ..HookResponse::default()
    });
    let mut event = event(HookEventType::BeforeTool);
    event.source = SessionSource::Grok;

    let (result, carried, prepared) = carried_delivery(&script, &mut event);

    let response = result.expect("the blocked Grok response is carried");
    script.finished();
    assert_eq!(response.decision, HookDecision::Block);
    assert_eq!(
        carried.grok_context_ids,
        script.rule_staged.grok_context_ids
    );
    assert_eq!(
        response.metadata["_gobby_staged_effects"]["grok_context_ids"],
        script.grok_rendered_ids.expect("owner context IDs")
    );
    assert!(prepared.is_none());
}

#[test]
fn carrying_completed_grok_payload_keeps_handler_effects_and_checks_their_owner() {
    for foreign in [false, true] {
        let mut script = carrying_grok_response_script();
        let mut handler = json!({"session_variables": {"handler": true}});
        if foreign {
            handler["pending_message_session_id"] = json!(Uuid::nil());
        }
        script.handler_response = Ok(HookResponse {
            metadata: serde_json::Map::from_iter([("_gobby_staged_effects".into(), handler)]),
            ..HookResponse::default()
        });
        let mut event = event(HookEventType::BeforeTool);
        event.source = SessionSource::Grok;

        let (result, carried, prepared) = carried_delivery(&script, &mut event);

        script.finished();
        assert!(prepared.is_none());
        if foreign {
            assert!(matches!(
                result,
                Err(DispatchError::Rule(DriverError::InputUnavailable))
            ));
        } else {
            let response = result.expect("the completed Grok payload is carried");
            assert_eq!(carried.session_variables, Some(json!({"handler": true})));
            assert_eq!(
                carried.grok_context_ids,
                Some(json!(["turn:delivery", "turn:shared", "turn:owner"]))
            );
            assert!(!response.metadata.contains_key("_gobby_staged_effects"));
        }
    }
}

#[test]
fn a_failed_handler_first_post_compact_keeps_startup_staged_effects_in_the_receipt() {
    use Action::*;
    let mut calls = activated_until_post_activation();
    calls.extend([HandlerExists, Briefing, Handle]);
    let mut script = Script::new(calls);
    script.activate_deferred = true;
    script.held_startup_staged = Some(started());
    script.handler_response = Err(HandlerError::Handler {
        message: "fixture handler error".into(),
    });
    let mut delivery = event(HookEventType::PostCompact);
    delivery.source = SessionSource::Grok;
    let (result, staged) = startup_delivery(&script, &mut delivery, true);
    let response = result.unwrap();
    script.finished();
    assert_eq!(
        response.reason.as_deref(),
        Some("Handler error: fixture handler error")
    );
    let staged = staged.expect("the failed handler-first delivery prepares its receipt");
    assert_eq!(staged.session_variables, Some(json!({"started": true})));
}

#[test]
fn startup_staged_effects_at_an_early_exit_without_a_receipt_route_refuse() {
    let mut calls = activated_until_post_activation();
    calls.push(Action::HandlerExists);
    let mut script = Script::new(calls);
    script.activate_deferred = true;
    script.has_handler = false;
    script.startup_staged = Some(started());
    let mut delivery = event(HookEventType::BeforeAgent);
    let (result, staged) = startup_delivery(&script, &mut delivery, false);
    assert_eq!(
        result,
        Err(DispatchError::Rule(DriverError::SeamUnavailable))
    );
    assert!(staged.is_none());
    script.finished();
}

#[test]
fn a_held_replay_carries_its_startup_staged_effects_into_the_delivery_receipt() {
    use Action::*;
    let routed = [
        Health,
        ProjectCached,
        ProjectActive,
        ProjectRecover,
        ProjectLocal,
        Prepare,
        DeferredCheck,
        Activate,
        PostActivation,
        HandlerExists,
        Briefing,
    ];
    let mut calls = vec![ScanNewest, ScanAfter];
    // The held Claude PostCompact replays rule first.
    calls.extend(routed);
    calls.extend([
        ToolClasses,
        Rule,
        BlockingWebhook,
        Handle,
        Enrich,
        Process,
        Broadcast,
        Webhook,
    ]);
    // The settling delivery.
    calls.extend(routed);
    calls.extend([
        Reconcile,
        ToolClasses,
        Rule,
        BlockingWebhook,
        Handle,
        Enrich,
        Process,
        Broadcast,
        Webhook,
    ]);
    let mut script = Script::new(calls);
    script.replay_fixture = true;
    script.activate_deferred = true;
    script.held_startup_staged = Some(json!({
        "session_variables": {"replayed": true},
        "pending_message_ids": ["held-message"],
    }));
    let receipt = Arc::new(InventoryReceipt::default());
    let manager = HookManager::default().with_receipt_preparation(receipt.clone());
    let ports = script.ports();
    let mut release = Release;
    let mut dispatch_one = |kind, receipt_delivery_id| {
        let mut delivery = event(kind);
        delivery.data = json!({"source": "compact", "trigger": "auto", "transcript_path": "/synthetic/main.jsonl"})
            .as_object()
            .unwrap()
            .clone();
        ready(manager.dispatch(
            &ports,
            AdmittedDelivery {
                event: &mut delivery,
                receipt_delivery_id,
                scope: EpochScope::Local,
                caller: Some(HookCallerScope::Operator),
                received_at: OffsetDateTime::UNIX_EPOCH,
                deadline: script.deadline,
                admission: &mut release,
            },
        ))
    };
    assert_eq!(
        dispatch_one(HookEventType::PostCompact, None),
        Ok(HookResponse::default())
    );
    let response = dispatch_one(HookEventType::BeforeAgent, Some("settling-delivery")).unwrap();
    assert_eq!(response.context.as_deref(), Some("settling"));
    script.finished();
    let staged = receipt
        .0
        .lock()
        .unwrap()
        .take()
        .expect("the delivery's receipt was prepared");
    assert_eq!(staged.session_variables, Some(json!({"replayed": true})));
    assert_eq!(staged.pending_message_ids, Some(json!(["held-message"])));
}

/// Dispatch one `kind` delivery for the compaction-held session through `manager`, with the
/// synthetic transcript and `source`, receipt-routed under `receipt_delivery_id`.
fn settling_dispatch(
    manager: &HookManager,
    script: &Script,
    kind: HookEventType,
    source: &str,
    receipt_delivery_id: Option<&str>,
) -> Result<HookResponse, DispatchError> {
    let mut delivery = event(kind);
    delivery.data =
        json!({"source": source, "trigger": "auto", "transcript_path": "/synthetic/main.jsonl"})
            .as_object()
            .unwrap()
            .clone();
    let mut release = Release;
    ready(manager.dispatch(
        &script.ports(),
        AdmittedDelivery {
            event: &mut delivery,
            receipt_delivery_id,
            scope: EpochScope::Local,
            caller: Some(HookCallerScope::Operator),
            received_at: OffsetDateTime::UNIX_EPOCH,
            deadline: script.deadline,
            admission: &mut release,
        },
    ))
}

#[test]
fn a_failed_held_replay_still_carries_its_startup_staged_effects_into_the_delivery_receipt() {
    use Action::*;
    let mut calls = vec![ScanNewest, ScanAfter];
    // The held auto PreCompact replays rule first, and its handler fails.
    calls.extend(activated_until_post_activation());
    calls.extend([
        HandlerExists,
        Briefing,
        ToolClasses,
        Rule,
        BlockingWebhook,
        Handle,
    ]);
    // The settling delivery.
    calls.extend(activated_until_post_activation());
    calls.extend([
        HandlerExists,
        Briefing,
        Reconcile,
        ToolClasses,
        Rule,
        BlockingWebhook,
        Handle,
        Enrich,
        Process,
        Broadcast,
        Webhook,
    ]);
    let mut script = Script::new(calls);
    script.replay_fixture = true;
    script.activate_deferred = true;
    script.held_startup_staged = Some(json!({
        "session_variables": {"replayed": true},
        "pending_message_ids": ["held-message"],
    }));
    let receipt = Arc::new(InventoryReceipt::default());
    let manager = HookManager::default().with_receipt_preparation(receipt.clone());
    assert_eq!(
        settling_dispatch(
            &manager,
            &script,
            HookEventType::PreCompact,
            "compact",
            None
        ),
        Ok(HookResponse::default())
    );
    let response = settling_dispatch(
        &manager,
        &script,
        HookEventType::BeforeAgent,
        "startup",
        Some("settling-delivery"),
    )
    .unwrap();
    assert_eq!(response.context.as_deref(), Some("settling"));
    script.finished();
    let staged = receipt
        .0
        .lock()
        .unwrap()
        .take()
        .expect("the delivery's receipt was prepared");
    assert_eq!(staged.session_variables, Some(json!({"replayed": true})));
    assert_eq!(staged.pending_message_ids, Some(json!(["held-message"])));
}

/// A held Claude PostCompact whose activation stages `{replayed}`, released by a start whose
/// handler refuses with an ingress error.
fn ingress_refused_start_after_a_held_replay() -> Script {
    use Action::*;
    let mut calls = vec![ScanNewest, ScanAfter];
    calls.extend(activated_until_post_activation());
    calls.extend([
        HandlerExists,
        Briefing,
        ToolClasses,
        Rule,
        BlockingWebhook,
        Handle,
        Enrich,
        Process,
        Broadcast,
        Webhook,
    ]);
    // The releasing start runs its handler first.
    calls.extend([
        Health,
        Prepare,
        ProjectCached,
        ProjectActive,
        ProjectRecover,
        ProjectLocal,
        PostActivation,
        HandlerExists,
        Briefing,
        Handle,
    ]);
    let mut script = Script::new(calls);
    script.replay_fixture = true;
    script.activate_deferred = true;
    script.held_startup_staged = Some(json!({"session_variables": {"replayed": true}}));
    script.handler_response = Err(HandlerError::Ingress {
        reason: "fixture refusal".into(),
    });
    script
}

#[test]
fn an_ingress_refused_delivery_keeps_carried_startup_staged_effects_in_the_receipt() {
    let script = ingress_refused_start_after_a_held_replay();
    let receipt = Arc::new(InventoryReceipt::default());
    let manager = HookManager::default().with_receipt_preparation(receipt.clone());
    assert_eq!(
        settling_dispatch(
            &manager,
            &script,
            HookEventType::PostCompact,
            "compact",
            None
        ),
        Ok(HookResponse::default())
    );
    let response = settling_dispatch(
        &manager,
        &script,
        HookEventType::SessionStart,
        "startup",
        Some("refused-delivery"),
    )
    .unwrap();
    script.finished();
    assert_eq!(response.decision, HookDecision::Block);
    assert_eq!(response.reason.as_deref(), Some("fixture refusal"));
    assert!(response.metadata.contains_key("_gobby_delivery_receipt"));
    let staged = receipt
        .0
        .lock()
        .unwrap()
        .take()
        .expect("the refused delivery's receipt was prepared");
    assert_eq!(staged.session_variables, Some(json!({"replayed": true})));
}

#[test]
fn an_ingress_refused_delivery_without_a_receipt_route_refuses_carried_startup_staged_effects() {
    let script = ingress_refused_start_after_a_held_replay();
    let receipt = Arc::new(InventoryReceipt::default());
    let manager = HookManager::default().with_receipt_preparation(receipt.clone());
    assert_eq!(
        settling_dispatch(
            &manager,
            &script,
            HookEventType::PostCompact,
            "compact",
            None
        ),
        Ok(HookResponse::default())
    );
    assert_eq!(
        settling_dispatch(
            &manager,
            &script,
            HookEventType::SessionStart,
            "startup",
            None
        ),
        Err(DispatchError::Rule(DriverError::SeamUnavailable))
    );
    script.finished();
    assert!(receipt.0.lock().unwrap().take().is_none());
}

/// The phases of a deferred activation that fails, through the activation.
fn failed_activation() -> Vec<Action> {
    let mut calls = activated_until_post_activation();
    assert_eq!(calls.pop(), Some(Action::PostActivation));
    calls
}

#[test]
fn a_held_replay_whose_activation_fails_after_staging_still_carries_its_startup_staged_effects() {
    use Action::*;
    let mut calls = vec![ScanNewest, ScanAfter];
    // The held Claude PostCompact's activation stages, then fails.
    calls.extend(failed_activation());
    // The settling delivery.
    calls.extend(activated_until_post_activation());
    calls.extend([
        HandlerExists,
        Briefing,
        Reconcile,
        ToolClasses,
        Rule,
        BlockingWebhook,
        Handle,
        Enrich,
        Process,
        Broadcast,
        Webhook,
    ]);
    let mut script = Script::new(calls);
    script.replay_fixture = true;
    script.activate_deferred = true;
    script.held_startup_staged = Some(json!({
        "session_variables": {"replayed": true},
        "pending_message_ids": ["held-message"],
    }));
    script.activation_error = Some((
        HookEventType::PostCompact,
        HandlerError::SeamUnavailable {
            message: "fixture activation".into(),
        },
    ));
    let receipt = Arc::new(InventoryReceipt::default());
    let manager = HookManager::default().with_receipt_preparation(receipt.clone());
    assert_eq!(
        settling_dispatch(
            &manager,
            &script,
            HookEventType::PostCompact,
            "compact",
            None
        ),
        Ok(HookResponse::default())
    );
    let response = settling_dispatch(
        &manager,
        &script,
        HookEventType::BeforeAgent,
        "startup",
        Some("settling-delivery"),
    )
    .unwrap();
    assert_eq!(response.context.as_deref(), Some("settling"));
    script.finished();
    let staged = receipt
        .0
        .lock()
        .unwrap()
        .take()
        .expect("the delivery's receipt was prepared");
    assert_eq!(staged.session_variables, Some(json!({"replayed": true})));
    assert_eq!(staged.pending_message_ids, Some(json!(["held-message"])));
}

#[test]
fn an_ingress_refused_activation_after_staging_keeps_startup_staged_effects_in_the_receipt() {
    let mut script = Script::new(failed_activation());
    script.activate_deferred = true;
    script.startup_staged = Some(started());
    script.activation_error = Some((
        HookEventType::BeforeAgent,
        HandlerError::Ingress {
            reason: "fixture refusal".into(),
        },
    ));
    let mut delivery = event(HookEventType::BeforeAgent);
    let (result, staged) = startup_delivery(&script, &mut delivery, true);
    let response = result.unwrap();
    script.finished();
    assert_eq!(response.decision, HookDecision::Block);
    assert_eq!(response.reason.as_deref(), Some("fixture refusal"));
    assert!(response.metadata.contains_key("_gobby_delivery_receipt"));
    let staged = staged.expect("the refused delivery's receipt was prepared");
    assert_eq!(staged.session_variables, Some(json!({"started": true})));
}

fn fixture_binding(external_id: &str) -> SessionBinding {
    SessionBinding {
        session_id: Uuid::from_u128(1),
        machine_id: Uuid::from_u128(2),
        project_id: Uuid::from_u128(3),
        source: "codex".into(),
        external_id: external_id.into(),
        agent_matches: false,
    }
}

// The activation gets the row `prepare` verified, and the rule pass only the one that
// `post_activation` verified again.
#[test]
fn dispatch_carries_the_prepared_session_binding() {
    use Action::*;
    let (prepared, activated) = (fixture_binding("prepared"), fixture_binding("activated"));
    for rechecked in [Some(activated), None] {
        let mut calls = activated_prompt_calls();
        calls.extend([BlockingWebhook, Handle, Enrich, Process, Broadcast, Webhook]);
        let mut script = Script::new(calls);
        script.activate_deferred = true;
        script.prepared_binding = Some(prepared.clone());
        script.activated_binding = rechecked.clone();
        let mut delivery = event(HookEventType::BeforeAgent);
        startup_delivery(&script, &mut delivery, true).0.unwrap();
        script.finished();
        assert_eq!(
            script.bindings.into_inner().unwrap(),
            [(Activate, Some(prepared.clone())), (Rule, rechecked)]
        );
    }
}

// The handler settles the row of a start, so the rule pass gets the row the reconcile after
// the handler verified, never one an admission step verified before it.
#[test]
fn generic_session_start_passes_the_reconciled_binding() {
    let reconciled = Some(settled_binding());
    start_rule_binding(reconciled.clone(), settled_response(), None, reconciled);
}

// A start whose settled row fails the reconcile's check gets no binding, so a claim merge
// in its pass is refused.
#[test]
fn generic_session_start_without_a_reconciled_row_passes_no_binding() {
    start_rule_binding(None, settled_response(), None, None);
}

// The handler may write the settled row's provider session id over the delivery's. A row
// of another provider session than the one admitted gets no binding.
#[test]
fn start_binding_refuses_a_row_rewritten_to_another_identity() {
    let rewritten = SessionBinding {
        external_id: "rewritten".into(),
        ..settled_binding()
    };
    start_rule_binding(Some(rewritten), settled_response(), Some("rewritten"), None);
}

// Only the handler's own response proves it settled the row. A platform id left on the event
// is no proof when the response names no session (a skipped or deferred start)...
#[test]
fn start_binding_requires_the_handler_to_settle_the_row() {
    start_rule_binding(Some(settled_binding()), HookResponse::default(), None, None);
}

// ...or names a null one (a start answered without a row).
#[test]
fn start_binding_refuses_a_response_without_a_settled_row() {
    let unsettled = HookResponse {
        metadata: serde_json::Map::from_iter([("session_id".into(), json!(null))]),
        ..Default::default()
    };
    start_rule_binding(Some(settled_binding()), unsettled, None, None);
}

/// The row the scripted start handler settles, for the event's own provider session.
const SETTLED: &str = "2851582c-2f9f-463c-852d-7f8bacb39aea";

fn settled_binding() -> SessionBinding {
    SessionBinding {
        session_id: SETTLED.parse().unwrap(),
        machine_id: Uuid::from_u128(2),
        project_id: Uuid::from_u128(3),
        source: "claude".into(),
        external_id: "provider".into(),
        agent_matches: false,
    }
}

/// What a start handler answers once it has settled the row.
fn settled_response() -> HookResponse {
    HookResponse {
        metadata: serde_json::Map::from_iter([("session_id".into(), json!(SETTLED))]),
        ..Default::default()
    }
}

fn start_rule_binding(
    reconciled: Option<SessionBinding>,
    response: HookResponse,
    rewritten: Option<&'static str>,
    expected: Option<SessionBinding>,
) {
    use Action::*;
    let mut script = Script::new([
        Health,
        Prepare,
        ProjectCached,
        ProjectActive,
        ProjectRecover,
        ProjectLocal,
        PostActivation,
        HandlerExists,
        Briefing,
        Handle,
        Reconcile,
        ToolClasses,
        Rule,
        BlockingWebhook,
        Enrich,
        Process,
        Broadcast,
        Webhook,
    ]);
    script.prepared_binding = Some(fixture_binding("prepared"));
    script.activated_binding = Some(fixture_binding("activated"));
    script.reconciled_binding = reconciled;
    script.handler_response = Ok(response);
    script.rewritten_session_id = rewritten;
    dispatch(&script, &mut event(HookEventType::SessionStart)).unwrap();
    script.finished();
    assert_eq!(script.bindings.into_inner().unwrap(), [(Rule, expected)]);
}
