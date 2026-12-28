use std::{future::ready, sync::Mutex};

use crate::hook_handlers::test_support::event;
use gobby_core::hook_ledger::EpochScope;
use gobby_ingress::sessions::lookup::{BindingOrigin, BindingRow, bind_lookup_row};
use gobby_workflows::event::{HookDecision, HookEventType, SessionSource};
use serde_json::json;

use super::*;

const ROW: Uuid = Uuid::from_u128(11);
const MACHINE: Uuid = Uuid::from_u128(22);
const PROJECT: Uuid = Uuid::from_u128(33);
const OTHER: Uuid = Uuid::from_u128(44);
const SCOPE: HookMutationScope = HookMutationScope {
    machine_id: MACHINE,
    project_id: PROJECT,
};

fn now() -> DateTime<Utc> {
    DateTime::from_timestamp(1_785_000_000, 0).unwrap()
}

fn bind(delivery: &mut HookEvent) -> BoundSession {
    bind_lookup_row(
        delivery,
        EpochScope::Local,
        &MACHINE.to_string(),
        Some(BindingRow {
            id: ROW.to_string(),
            machine_id: Some(MACHINE.to_string()),
            project_id: PROJECT.to_string(),
            source: "claude".into(),
            external_id: "fixture".into(),
            session_type: "terminal".into(),
            terminal_context: Some(json!({"seat": "trusted"})),
        }),
        BindingOrigin::Ordinary,
    )
    .unwrap()
}

fn stored(delivery: &HookEvent) -> CompactionSession {
    CompactionSession {
        id: ROW,
        machine_id: Some(MACHINE),
        project_id: Some(PROJECT),
        source: delivery.source.as_str().into(),
        external_id: delivery.session_id.clone(),
        model: Some("persisted-model".into()),
        context_window: Some(72_000),
        terminal_context: Some(json!({"seat": "persisted"})),
    }
}

fn pre(source: SessionSource, trigger: Option<Value>) -> HookEvent {
    let mut delivery = event(HookEventType::PreCompact);
    delivery.source = source;
    if let Some(trigger) = trigger {
        delivery.data.insert("trigger".into(), trigger);
    }
    delivery
}

fn post(source: SessionSource) -> HookEvent {
    let mut delivery = event(HookEventType::PostCompact);
    delivery.source = source;
    delivery.data = json!({
        "model": "payload-model",
        "context_window": 1,
        "terminal_context": {"seat": "payload"}
    })
    .as_object()
    .unwrap()
    .clone();
    delivery
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Call {
    Attention,
    Submit,
    Status,
    Watch,
    Summary,
    Load,
    Boundary,
    Stamp,
    Usage,
    Prepare,
    ResetAgent,
    ClearQueue,
    RestoreTasks,
    Continue,
}

use Call::*;

const GROK: &[Call] = &[
    Load,
    Boundary,
    Stamp,
    Usage,
    Prepare,
    ResetAgent,
    ClearQueue,
    RestoreTasks,
    Continue,
];

#[derive(Default)]
struct Recorder {
    calls: Mutex<Vec<Call>>,
    failed: Option<Call>,
    status_updated: bool,
    usage_updated: bool,
    row: Option<CompactionSession>,
}

fn effect_error(call: Call) -> HandlerError {
    HandlerError::Handler {
        message: format!("synthetic {call:?} failure"),
    }
}

impl Recorder {
    fn ports<'a>(&'a self, bound: Option<&'a BoundSession>) -> CompactionPorts<'a> {
        CompactionPorts {
            bound,
            scope: SCOPE,
            shutting_down: false,
            now: now(),
            attention: Some(self),
            sessions: Some(self),
            terminal: Some(self),
            summaries: Some(self),
        }
    }

    fn record(&self, call: Call, target: CompactionTarget) -> Result<(), HandlerError> {
        assert_eq!(target.id, ROW);
        assert_eq!(target.scope.machine_id, MACHINE);
        assert_eq!(target.scope.project_id, PROJECT);
        self.calls.lock().unwrap().push(call);
        if self.failed == Some(call) {
            return Err(effect_error(call));
        }
        Ok(())
    }

    fn into_calls(self) -> Vec<Call> {
        self.calls.into_inner().unwrap()
    }

    fn assert_terminal_row(&self, session: &CompactionSession) {
        let row = self.row.as_ref().unwrap();
        assert_eq!(session.id, row.id);
        assert_eq!(session.machine_id, row.machine_id);
        assert_eq!(session.project_id, row.project_id);
        assert_eq!(session.source, row.source);
        assert_eq!(session.external_id, row.external_id);
        assert_eq!(session.model, row.model);
        assert_eq!(session.context_window, row.context_window);
        assert_eq!(session.terminal_context, row.terminal_context);
    }
}

impl CompactionAttention for Recorder {
    fn publish<'a>(
        &'a self,
        target: CompactionTarget,
        bound: &'a BoundSession,
    ) -> CompactionEffect<'a> {
        assert_eq!(bound.row().id, ROW.to_string());
        assert_eq!(
            bound.row().terminal_context,
            Some(json!({"seat": "trusted"}))
        );
        Box::pin(ready(self.record(Attention, target)))
    }
}

impl CompactionSessions for Recorder {
    fn load(&self, target: CompactionTarget) -> CompactionEffect<'_, Option<CompactionSession>> {
        Box::pin(ready(self.record(Load, target).map(|()| self.row.clone())))
    }

    fn set_awaiting_handoff(&self, target: CompactionTarget) -> CompactionEffect<'_, bool> {
        Box::pin(ready(
            self.record(Status, target).map(|()| self.status_updated),
        ))
    }

    fn reset_context_usage<'a>(
        &'a self,
        target: CompactionTarget,
        usage: HookContextUsage<'a>,
    ) -> CompactionEffect<'a, bool> {
        let row = self.row.as_ref().unwrap();
        assert_eq!(usage.source, row.source);
        assert_eq!(usage.confidence, "unknown");
        assert_eq!(usage.timestamp, now());
        assert_eq!(usage.model, row.model.as_deref());
        assert_eq!(usage.context_window, row.context_window);
        assert_eq!(usage.context_used_tokens, None);
        assert_eq!(usage.context_usage_ratio, None);
        assert_eq!(usage.raw_prompt_footprint, None);
        assert_eq!(usage.uncached_prompt_tokens, None);
        assert_eq!(usage.cache_read_tokens, None);
        assert_eq!(usage.cache_creation_tokens, None);
        assert_eq!(usage.output_tokens, None);
        Box::pin(ready(
            self.record(Usage, target).map(|()| self.usage_updated),
        ))
    }

    fn prepare_context_loss(&self, target: CompactionTarget) -> CompactionEffect<'_> {
        Box::pin(ready(self.record(Prepare, target)))
    }

    fn stamp_compact_notification(
        &self,
        target: CompactionTarget,
        at: DateTime<Utc>,
    ) -> CompactionEffect<'_> {
        assert_eq!(at, now());
        Box::pin(ready(self.record(Stamp, target)))
    }

    fn reset_agent_context(&self, target: CompactionTarget) -> CompactionEffect<'_> {
        Box::pin(ready(self.record(ResetAgent, target)))
    }

    fn clear_queued_context(&self, target: CompactionTarget) -> CompactionEffect<'_> {
        Box::pin(ready(self.record(ClearQueue, target)))
    }

    fn restore_task_context(&self, target: CompactionTarget) -> CompactionEffect<'_> {
        Box::pin(ready(self.record(RestoreTasks, target)))
    }
}

impl CompactionTerminal for Recorder {
    fn record_submit(&self, target: CompactionTarget, _: DateTime<Utc>) -> CompactionEffect<'_> {
        Box::pin(ready(self.record(Submit, target)))
    }

    fn watch_codex_compact(&self, target: CompactionTarget) -> CompactionEffect<'_> {
        Box::pin(ready(self.record(Watch, target)))
    }

    fn notify_compact_boundary<'a>(
        &'a self,
        target: CompactionTarget,
        session: &'a CompactionSession,
    ) -> CompactionEffect<'a> {
        self.assert_terminal_row(session);
        Box::pin(ready(self.record(Boundary, target)))
    }

    fn continue_handoff<'a>(
        &'a self,
        target: CompactionTarget,
        session: &'a CompactionSession,
    ) -> CompactionEffect<'a> {
        self.assert_terminal_row(session);
        Box::pin(ready(self.record(Continue, target)))
    }
}

impl CompactionSummaries for Recorder {
    fn schedule<'a>(
        &'a self,
        target: CompactionTarget,
        delivery: &'a HookEvent,
    ) -> CompactionEffect<'a> {
        assert_eq!(delivery.event_type, HookEventType::PreCompact);
        assert_eq!(delivery.session_id, "fixture-session");
        assert_eq!(delivery.timestamp, time::OffsetDateTime::UNIX_EPOCH);
        Box::pin(ready(self.record(Summary, target)))
    }
}

fn assert_allow(result: Result<HookResponse, HandlerError>) {
    let response = result.expect("a compaction hook returns Allow");
    assert_eq!(
        response,
        HookResponse {
            decision: HookDecision::Allow,
            ..Default::default()
        }
    );
    assert!(response.context_parts.is_empty());
}

#[tokio::test]
async fn pre_unbound_or_foreign_binding_ignores_payload_identity() {
    for foreign in [false, true] {
        let mut delivery = pre(SessionSource::Codex, Some(json!("manual")));
        let binding = foreign.then(|| bind(&mut delivery));
        delivery
            .metadata
            .insert("_platform_session_id".into(), json!(ROW));
        let recorder = Recorder::default();
        let mut ports = recorder.ports(binding.as_ref());
        if foreign {
            ports.scope.machine_id = OTHER;
        }
        assert_allow(pre_compact(&mut delivery, &ports).await);
        assert_eq!(recorder.into_calls(), []);
    }
}

#[tokio::test]
async fn pre_manual_codex_aliases_submit_before_status_watch_and_summary() {
    for (trigger, status_updated) in [("manual", true), ("user", false), ("compact", true)] {
        let mut delivery = pre(SessionSource::Codex, Some(json!(trigger)));
        let binding = bind(&mut delivery);
        let recorder = Recorder {
            status_updated,
            ..Default::default()
        };
        assert_allow(pre_compact(&mut delivery, &recorder.ports(Some(&binding))).await);
        assert_eq!(
            recorder.into_calls(),
            [Attention, Submit, Status, Watch, Summary]
        );
    }
}

#[tokio::test]
async fn pre_automatic_codex_still_publishes_attention_and_schedules_summary() {
    for trigger in [
        None,
        Some(json!("auto")),
        Some(json!("Manual")),
        Some(Value::Null),
    ] {
        let mut delivery = pre(SessionSource::Codex, trigger);
        let binding = bind(&mut delivery);
        let recorder = Recorder::default();
        assert_allow(pre_compact(&mut delivery, &recorder.ports(Some(&binding))).await);
        assert_eq!(recorder.into_calls(), [Attention, Summary]);
    }
}

#[tokio::test]
async fn pre_shutdown_skips_only_status_for_manual_codex() {
    let mut delivery = pre(SessionSource::Codex, Some(json!("manual")));
    let binding = bind(&mut delivery);
    let recorder = Recorder::default();
    let mut ports = recorder.ports(Some(&binding));
    ports.shutting_down = true;
    assert_allow(pre_compact(&mut delivery, &ports).await);
    assert_eq!(recorder.into_calls(), [Attention, Submit, Watch, Summary]);
}

#[tokio::test]
async fn pre_optional_owners_preserve_independent_effects() {
    let mut delivery = pre(SessionSource::Codex, Some(json!("manual")));
    let binding = bind(&mut delivery);
    let recorder = Recorder::default();
    let mut ports = recorder.ports(Some(&binding));
    ports.sessions = None;
    assert_allow(pre_compact(&mut delivery, &ports).await);
    assert_eq!(recorder.into_calls(), [Attention, Submit, Summary]);

    let recorder = Recorder::default();
    let mut ports = recorder.ports(Some(&binding));
    ports.attention = None;
    ports.terminal = None;
    ports.summaries = None;
    assert_allow(pre_compact(&mut delivery, &ports).await);
    assert_eq!(recorder.into_calls(), [Status]);
}

#[tokio::test]
async fn pre_attention_failure_prevents_later_effects() {
    assert_eq!(pre_calls_after_failure(Attention).await, [Attention]);
}

#[tokio::test]
async fn pre_submit_and_status_failures_prevent_later_effects() {
    assert_eq!(pre_calls_after_failure(Submit).await, [Attention, Submit]);
    assert_eq!(
        pre_calls_after_failure(Status).await,
        [Attention, Submit, Status]
    );
}

async fn pre_calls_after_failure(failed: Call) -> Vec<Call> {
    let mut delivery = pre(SessionSource::Codex, Some(json!("manual")));
    let binding = bind(&mut delivery);
    let recorder = Recorder {
        failed: Some(failed),
        ..Default::default()
    };
    assert_eq!(
        pre_compact(&mut delivery, &recorder.ports(Some(&binding)))
            .await
            .unwrap_err(),
        effect_error(failed)
    );
    recorder.into_calls()
}

#[tokio::test]
async fn pre_watch_and_summary_failures_allow_compaction() {
    for failed in [Watch, Summary] {
        let mut delivery = pre(SessionSource::Codex, Some(json!("manual")));
        let binding = bind(&mut delivery);
        let recorder = Recorder {
            failed: Some(failed),
            ..Default::default()
        };
        assert_allow(pre_compact(&mut delivery, &recorder.ports(Some(&binding))).await);
        assert_eq!(
            recorder.into_calls(),
            [Attention, Submit, Status, Watch, Summary]
        );
    }
}

#[tokio::test]
async fn post_unbound_or_missing_session_owner_allows_without_effects() {
    let mut delivery = post(SessionSource::Grok);
    delivery
        .metadata
        .insert("_platform_session_id".into(), json!(ROW));
    let recorder = Recorder::default();
    assert_allow(post_compact(&mut delivery, &recorder.ports(None)).await);
    let binding = bind(&mut delivery);
    let mut ports = recorder.ports(Some(&binding));
    ports.sessions = None;
    assert_allow(post_compact(&mut delivery, &ports).await);
    assert_eq!(recorder.into_calls(), []);
}

#[tokio::test]
async fn post_missing_row_or_failed_lookup_stops_before_mutations() {
    for failed in [None, Some(Load)] {
        let mut delivery = post(SessionSource::Grok);
        let binding = bind(&mut delivery);
        let recorder = Recorder {
            failed,
            ..Default::default()
        };
        assert_allow(post_compact(&mut delivery, &recorder.ports(Some(&binding))).await);
        assert_eq!(recorder.into_calls(), [Load]);
    }
}

#[tokio::test]
async fn post_rechecks_persisted_identity_and_rejects_unsupported_sources() {
    let mut delivery = post(SessionSource::Grok);
    let binding = bind(&mut delivery);
    let row = stored(&delivery);
    for mismatched in [
        CompactionSession {
            id: OTHER,
            ..row.clone()
        },
        CompactionSession {
            machine_id: Some(OTHER),
            ..row.clone()
        },
        CompactionSession {
            machine_id: None,
            ..row.clone()
        },
        CompactionSession {
            project_id: Some(OTHER),
            ..row.clone()
        },
        CompactionSession {
            project_id: None,
            ..row.clone()
        },
        CompactionSession {
            source: "claude".into(),
            ..row.clone()
        },
        CompactionSession {
            source: "unknown-fixture".into(),
            ..row.clone()
        },
        CompactionSession {
            external_id: "other-delivery".into(),
            ..row.clone()
        },
    ] {
        let recorder = Recorder {
            row: Some(mismatched),
            ..Default::default()
        };
        assert_allow(post_compact(&mut delivery, &recorder.ports(Some(&binding))).await);
        assert_eq!(recorder.into_calls(), [Load]);
    }
}

#[tokio::test]
async fn post_claude_notifies_terminal_before_resetting_usage_from_persisted_row() {
    let mut delivery = post(SessionSource::Claude);
    let binding = bind(&mut delivery);
    let recorder = Recorder {
        row: Some(stored(&delivery)),
        usage_updated: true,
        ..Default::default()
    };
    assert_allow(post_compact(&mut delivery, &recorder.ports(Some(&binding))).await);
    assert_eq!(recorder.into_calls(), [Load, Boundary, Usage]);
}

#[tokio::test]
async fn post_grok_continues_without_a_prior_compact_notification_marker() {
    let mut delivery = post(SessionSource::Grok);
    let binding = bind(&mut delivery);
    let recorder = Recorder {
        row: Some(stored(&delivery)),
        usage_updated: true,
        ..Default::default()
    };
    assert_allow(post_compact(&mut delivery, &recorder.ports(Some(&binding))).await);
    assert_eq!(recorder.into_calls(), GROK);
}

#[tokio::test]
async fn post_grok_terminal_and_usage_failures_leave_other_effects_running() {
    for failed in [Boundary, Stamp, Usage, Continue] {
        let mut delivery = post(SessionSource::Grok);
        let binding = bind(&mut delivery);
        let recorder = Recorder {
            row: Some(stored(&delivery)),
            failed: Some(failed),
            ..Default::default()
        };
        assert_allow(post_compact(&mut delivery, &recorder.ports(Some(&binding))).await);
        assert_eq!(recorder.into_calls(), GROK);
    }
}

#[tokio::test]
async fn post_grok_context_loss_failure_stops_its_group_and_still_continues() {
    for (failed, expected) in [
        (
            Prepare,
            &[Load, Boundary, Stamp, Usage, Prepare, Continue][..],
        ),
        (
            ResetAgent,
            &[Load, Boundary, Stamp, Usage, Prepare, ResetAgent, Continue][..],
        ),
        (
            ClearQueue,
            &[
                Load, Boundary, Stamp, Usage, Prepare, ResetAgent, ClearQueue, Continue,
            ][..],
        ),
        (RestoreTasks, GROK),
    ] {
        let mut delivery = post(SessionSource::Grok);
        let binding = bind(&mut delivery);
        let recorder = Recorder {
            row: Some(stored(&delivery)),
            failed: Some(failed),
            ..Default::default()
        };
        assert_allow(post_compact(&mut delivery, &recorder.ports(Some(&binding))).await);
        assert_eq!(recorder.into_calls(), expected);
    }
}

#[tokio::test]
async fn post_grok_resets_usage_and_context_without_a_terminal_owner() {
    let mut delivery = post(SessionSource::Grok);
    let binding = bind(&mut delivery);
    let row = CompactionSession {
        model: None,
        context_window: None,
        ..stored(&delivery)
    };
    let recorder = Recorder {
        row: Some(row),
        ..Default::default()
    };
    let mut ports = recorder.ports(Some(&binding));
    ports.terminal = None;
    assert_allow(post_compact(&mut delivery, &ports).await);
    assert_eq!(
        recorder.into_calls(),
        [
            Load,
            Stamp,
            Usage,
            Prepare,
            ResetAgent,
            ClearQueue,
            RestoreTasks
        ]
    );
}

const HANDLERS: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/contracts/pipeline/cases/handlers.json"
));
const FAILURES: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/contracts/pipeline/cases/failures.json"
));

fn recorded_case(corpus: &str, id: &str, kind: HookEventType) -> (HookEvent, Value) {
    let corpus: Value = serde_json::from_str(corpus).unwrap();
    let case = corpus["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["id"] == id)
        .unwrap();
    assert_eq!(case["expect"]["event_type"], kind.as_str());
    assert_eq!(case["expect"]["native_output"]["continue"], true);

    let mut delivery = event(kind);
    delivery.source = SessionSource::from_wire(case["source"].as_str().unwrap()).unwrap();
    delivery.data = case["payload"].as_object().unwrap().clone();
    delivery.session_id = delivery
        .data
        .get("session_id")
        .or_else(|| delivery.data.get("sessionId"))
        .and_then(Value::as_str)
        .unwrap()
        .into();
    (delivery, case["expect"].clone())
}

fn assert_recorded_call(expected: &Value, collaborator: &str, method: &str, outcome: &str) {
    assert!(
        expected["collaborator_calls"]
            .as_array()
            .unwrap()
            .contains(&json!({
                "collaborator": collaborator,
                "method": method,
                "outcome": outcome,
            }))
    );
}

#[tokio::test]
async fn recorded_claude_pre_compact_updates_status() {
    let (mut delivery, expected) =
        recorded_case(HANDLERS, "claude-pre-compact", HookEventType::PreCompact);
    assert_recorded_call(&expected, "session_manager", "update_session_status", "ok");
    let binding = bind(&mut delivery);
    let recorder = Recorder {
        status_updated: true,
        ..Default::default()
    };
    let mut ports = recorder.ports(Some(&binding));
    ports.attention = None;
    ports.terminal = None;
    ports.summaries = None;
    assert_allow(pre_compact(&mut delivery, &ports).await);
    assert_eq!(recorder.into_calls(), [Status]);
}

#[tokio::test]
async fn recorded_memory_manager_failure_preserves_pre_compact_status_and_allow() {
    let (mut delivery, expected) = recorded_case(
        FAILURES,
        "failing-memory-manager",
        HookEventType::PreCompact,
    );
    assert_recorded_call(&expected, "session_manager", "update_session_status", "ok");
    assert_recorded_call(&expected, "memory_manager", "(attribute read)", "failed");
    let binding = bind(&mut delivery);
    let recorder = Recorder {
        status_updated: true,
        ..Default::default()
    };
    let mut ports = recorder.ports(Some(&binding));
    ports.attention = None;
    ports.terminal = None;
    // The failed Python read never reached the dispatcher. The native summary owner
    // has no memory-manager dependency.
    ports.summaries = None;
    assert_allow(pre_compact(&mut delivery, &ports).await);
    assert_eq!(recorder.into_calls(), [Status]);
}

#[tokio::test]
async fn recorded_attention_failure_leaves_later_pre_compact_effects_untouched() {
    let (mut delivery, expected) = recorded_case(
        FAILURES,
        "failing-attention-metadata-store",
        HookEventType::PreCompact,
    );
    assert_recorded_call(&expected, "attention_metadata_store", "set", "failed");
    assert!(
        expected["response"]["reason"]
            .as_str()
            .unwrap()
            .starts_with("Handler error: attention_metadata_store.set:")
    );
    let binding = bind(&mut delivery);
    let recorder = Recorder {
        failed: Some(Attention),
        ..Default::default()
    };
    assert_eq!(
        pre_compact(&mut delivery, &recorder.ports(Some(&binding)))
            .await
            .unwrap_err(),
        effect_error(Attention)
    );
    assert_eq!(recorder.into_calls(), [Attention]);
}

#[tokio::test]
async fn recorded_grok_post_compact_applies_usage_and_context_before_continuation() {
    let (mut delivery, expected) =
        recorded_case(HANDLERS, "grok-post-compact", HookEventType::PostCompact);
    assert_recorded_call(&expected, "session_manager", "update_context_usage", "ok");
    assert_recorded_call(&expected, "task_manager", "list_tasks", "ok");
    assert_recorded_call(&expected, "session_coordinator", "_event_loop", "ok");
    let binding = bind(&mut delivery);
    let recorder = Recorder {
        row: Some(stored(&delivery)),
        usage_updated: true,
        ..Default::default()
    };
    assert_allow(post_compact(&mut delivery, &recorder.ports(Some(&binding))).await);
    assert_eq!(recorder.into_calls(), GROK);
}

#[tokio::test]
async fn recorded_terminal_registry_failure_still_allows_grok_post_compact() {
    let (mut delivery, expected) = recorded_case(
        FAILURES,
        "failing-terminal-runtime-registry",
        HookEventType::PostCompact,
    );
    assert_recorded_call(&expected, "session_manager", "update_context_usage", "ok");
    assert_recorded_call(&expected, "task_manager", "list_tasks", "ok");
    assert_recorded_call(
        &expected,
        "terminal_runtime_registry",
        "(attribute read)",
        "failed",
    );
    let binding = bind(&mut delivery);
    let recorder = Recorder {
        row: Some(stored(&delivery)),
        failed: Some(Continue),
        usage_updated: true,
        ..Default::default()
    };
    assert_allow(post_compact(&mut delivery, &recorder.ports(Some(&binding))).await);
    assert_eq!(recorder.into_calls(), GROK);
}
