use std::sync::Mutex;

use gobby_workflows::event::correlate_hook_lifecycle;
use serde_json::{Value, json};

use super::*;
use crate::hook_handlers::test_support::event;

const SESSION: &str = "00000000-0000-0000-0000-000000000007";

#[derive(Debug, PartialEq)]
enum Call {
    Observe(String, Option<String>, Option<String>),
    Turn(TurnEffect),
    SettleDenied(String),
    ResolveModel(SessionSource, String),
    RecordModel(String),
    Usage(i64, i64, i64, i64, Option<String>),
    Broadcast(Option<String>),
    Failed(String, Value, Value),
}

#[derive(Default)]
struct Recorder {
    calls: Mutex<Vec<Call>>,
    usage_written: bool,
}

impl Recorder {
    fn record(&self, call: Call) {
        self.calls.lock().unwrap().push(call);
    }

    fn take_calls(&self) -> Vec<Call> {
        std::mem::take(&mut *self.calls.lock().unwrap())
    }
}

macro_rules! assert_observation {
    ($ports:ident, $result:expr, $expected:expr $(,)?) => {{
        let response = $result.expect("handler should allow");
        assert_eq!(response, HookResponse::default());
        assert!(response.context_contributors().is_empty());
        let expected: &[Call] = $expected;
        assert_eq!($ports.take_calls().as_slice(), expected);
    }};
}

impl ObservationPorts for Recorder {
    fn observe(&self, name: &str, session: Option<&str>, subtype: Option<&str>) {
        self.record(Call::Observe(
            name.into(),
            session.map(str::to_owned),
            subtype.map(str::to_owned),
        ));
    }

    async fn turn(&self, session: Uuid, event: &HookEvent, effect: TurnEffect) {
        assert_eq!(session, Uuid::from_u128(7));
        assert_eq!(event.metadata["_platform_session_id"], SESSION);
        if effect != TurnEffect::Resume {
            let token = event.lifecycle.wait_token.as_deref().unwrap();
            assert!(!token.is_empty());
        }
        self.record(Call::Turn(effect));
    }

    async fn settle_denied_call(&self, session: Uuid, call_id: &str) {
        assert_eq!(session, Uuid::from_u128(7));
        self.record(Call::SettleDenied(call_id.into()));
    }

    async fn resolve_model(&self, source: SessionSource, name: &str) -> Option<String> {
        self.record(Call::ResolveModel(source, name.into()));
        (name == "opus").then(|| "claude-opus-5-5".into())
    }

    async fn record_model(&self, session: Uuid, model: &str) {
        assert_eq!(session, Uuid::from_u128(7));
        self.record(Call::RecordModel(model.into()));
    }

    async fn update_usage(&self, session: Uuid, usage: HookUsage<'_>) -> bool {
        assert_eq!(session, Uuid::from_u128(7));
        assert_eq!(usage.context_window, None);
        self.record(Call::Usage(
            usage.input_tokens,
            usage.output_tokens,
            usage.cache_creation_tokens,
            usage.cache_read_tokens,
            usage.model.map(str::to_owned),
        ));
        self.usage_written
    }

    async fn broadcast_usage(&self, session: Uuid, model: Option<&str>) {
        assert_eq!(session, Uuid::from_u128(7));
        self.record(Call::Broadcast(model.map(str::to_owned)));
    }

    fn codex_request_failed(&self, session: Uuid, status: &str, event: &HookEvent) {
        assert_eq!(session, Uuid::from_u128(7));
        self.record(Call::Failed(
            status.into(),
            event.data["turn_id"].clone(),
            event.data["error"].clone(),
        ));
    }
}

fn admitted(kind: HookEventType) -> HookEvent {
    let mut hook = event(kind);
    hook.metadata
        .insert("_platform_session_id".into(), json!(SESSION));
    hook
}

fn with_wait(kind: HookEventType) -> HookEvent {
    let mut hook = admitted(kind);
    hook.lifecycle.wait_token = Some("admitted-wait".into());
    hook
}

fn recorded_event(kind: HookEventType) -> HookEvent {
    let corpus: Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/contracts/pipeline/cases/handlers.json"
    )))
    .expect("valid recorded handler corpus");
    let row = corpus["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["event_type"] == kind.as_str())
        .expect("recorded case for this handler");
    let mut hook = admitted(kind);
    let (source, data) = if row["payload"].is_object() {
        (&row["source"], &row["payload"])
    } else {
        (&row["event"]["source"], &row["event"]["data"])
    };
    hook.source = SessionSource::from_wire(source.as_str().unwrap()).unwrap();
    hook.data = data.as_object().unwrap().clone();
    correlate_hook_lifecycle(&mut hook);
    hook
}

fn observation(name: &str, session: Option<&str>, subtype: Option<&str>) -> Call {
    Call::Observe(
        name.into(),
        session.map(str::to_owned),
        subtype.map(str::to_owned),
    )
}

#[tokio::test]
async fn neutral_events_allow_and_observe_their_names() {
    let ports = Recorder::default();
    macro_rules! assert_neutral {
        ($handler:ident, $kind:ident, $name:literal) => {{
            let mut hook = recorded_event(HookEventType::$kind);
            assert_observation!(
                ports,
                $handler(&mut hook, &ports).await,
                &[observation($name, Some(SESSION), None)],
            );
        }};
    }
    assert_neutral!(setup, Setup, "SETUP");
    assert_neutral!(
        user_prompt_expansion,
        UserPromptExpansion,
        "USER_PROMPT_EXPANSION"
    );
    assert_neutral!(post_tool_batch, PostToolBatch, "POST_TOOL_BATCH");
    assert_neutral!(message_display, MessageDisplay, "MESSAGE_DISPLAY");
    assert_neutral!(directory_added, DirectoryAdded, "DIRECTORY_ADDED");
    assert_neutral!(pre_model_switch, PreModelSwitch, "PRE_MODEL_SWITCH");
    assert_neutral!(
        before_tool_selection,
        BeforeToolSelection,
        "BEFORE_TOOL_SELECTION"
    );
    assert_neutral!(task_created, TaskCreated, "TASK_CREATED");
    assert_neutral!(task_completed, TaskCompleted, "TASK_COMPLETED");
    assert_neutral!(teammate_idle, TeammateIdle, "TEAMMATE_IDLE");
    assert_neutral!(
        instructions_loaded,
        InstructionsLoaded,
        "INSTRUCTIONS_LOADED"
    );
    assert_neutral!(config_change, ConfigChange, "CONFIG_CHANGE");
    assert_neutral!(cwd_changed, CwdChanged, "CWD_CHANGED");
    assert_neutral!(file_changed, FileChanged, "FILE_CHANGED");
    assert_neutral!(elicitation, Elicitation, "ELICITATION");
    assert_neutral!(elicitation_result, ElicitationResult, "ELICITATION_RESULT");
}

#[tokio::test]
async fn recorded_notification_observes_idle_prompt_without_wait_dispatch() {
    let ports = Recorder::default();
    let mut hook = recorded_event(HookEventType::Notification);
    assert_observation!(
        ports,
        notification(&mut hook, &ports).await,
        &[observation(
            "NOTIFICATION",
            Some(SESSION),
            Some("idle_prompt"),
        )],
    );
}

#[tokio::test]
async fn recorded_permission_events_dispatch_the_correlated_request() {
    let ports = Recorder::default();
    let mut request = recorded_event(HookEventType::PermissionRequest);
    let mut denied = recorded_event(HookEventType::PermissionDenied);
    assert_eq!(request.lifecycle.wait_token.as_deref(), Some("toolu_03"));
    assert_eq!(denied.lifecycle.wait_token, request.lifecycle.wait_token);
    assert_observation!(
        ports,
        permission_request(&mut request, &ports).await,
        &[
            observation("PERMISSION_REQUEST", Some(SESSION), Some("unknown")),
            Call::Turn(TurnEffect::Enter(WaitKind::Approval)),
        ],
    );
    assert_observation!(
        ports,
        permission_denied(&mut denied, &ports).await,
        &[
            observation("PERMISSION_DENIED", Some(SESSION), None),
            Call::Turn(TurnEffect::Resolve(WaitResolution::Abandoned)),
            Call::SettleDenied("toolu_03".into()),
        ],
    );
}

#[tokio::test]
async fn permission_denied_cancels_only_the_call_its_own_payload_names() {
    let ports = Recorder::default();
    let mut hook = admitted(HookEventType::PermissionDenied);
    hook.lifecycle.request_id = Some("other-call".into());
    for call_id in [None, Some(Value::Null), Some(json!("")), Some(json!(3))] {
        hook.data.remove("tool_use_id");
        if let Some(call_id) = call_id {
            hook.data.insert("tool_use_id".into(), call_id);
        }
        assert_observation!(
            ports,
            permission_denied(&mut hook, &ports).await,
            &[observation("PERMISSION_DENIED", Some(SESSION), None)],
        );
    }
    hook.data.insert("tool_use_id".into(), json!("toolu_03"));
    assert_observation!(
        ports,
        permission_denied(&mut hook, &ports).await,
        &[
            observation("PERMISSION_DENIED", Some(SESSION), None),
            Call::SettleDenied("toolu_03".into()),
        ],
    );
}

#[tokio::test]
async fn recorded_model_events_preserve_observation_and_write_order() {
    let ports = Recorder::default();
    let mut before = recorded_event(HookEventType::BeforeModel);
    assert_observation!(
        ports,
        before_model(&mut before, &ports).await,
        &[
            observation("BEFORE_MODEL", Some(SESSION), None),
            Call::ResolveModel(SessionSource::Codex, "gpt-5-codex".into()),
            Call::RecordModel("gpt-5-codex".into()),
        ],
    );
    let mut after = recorded_event(HookEventType::AfterModel);
    assert_observation!(
        ports,
        after_model(&mut after, &ports).await,
        &[
            Call::ResolveModel(SessionSource::Codex, "gpt-5-codex".into()),
            Call::RecordModel("gpt-5-codex".into()),
        ],
    );
    let mut switch = recorded_event(HookEventType::PostModelSwitch);
    assert_observation!(ports, post_model_switch(&mut switch, &ports).await, &[]);
}

#[tokio::test]
async fn tool_selection_observes_absent_empty_and_nonempty_platform_session() {
    let ports = Recorder::default();
    let mut hook = event(HookEventType::BeforeToolSelection);
    for (input, expected) in [
        (Value::Null, None),
        (json!(""), None),
        (json!("alias"), Some("alias")),
    ] {
        hook.metadata.insert("_platform_session_id".into(), input);
        assert_observation!(
            ports,
            before_tool_selection(&mut hook, &ports).await,
            &[observation("BEFORE_TOOL_SELECTION", expected, None)],
        );
    }
}

#[tokio::test]
async fn notification_prefers_resolution_and_dispatches_only_once() {
    let ports = Recorder::default();
    let mut hook = with_wait(HookEventType::Notification);
    hook.data
        .insert("notificationType".into(), json!("  custom  "));
    hook.lifecycle.wait_kind = Some(WaitKind::Approval);
    for resolution in [
        WaitResolution::Resumed,
        WaitResolution::Abandoned,
        WaitResolution::Ambiguous,
    ] {
        hook.lifecycle.wait_resolution = Some(resolution);
        assert_observation!(
            ports,
            notification(&mut hook, &ports).await,
            &[
                observation("NOTIFICATION", Some(SESSION), Some("custom")),
                Call::Turn(TurnEffect::Resolve(resolution)),
            ],
        );
    }
    hook.lifecycle.wait_resolution = None;
    for kind in [WaitKind::Approval, WaitKind::Input, WaitKind::Handoff] {
        hook.lifecycle.wait_kind = Some(kind);
        assert_observation!(
            ports,
            notification(&mut hook, &ports).await,
            &[
                observation("NOTIFICATION", Some(SESSION), Some("custom")),
                Call::Turn(TurnEffect::Enter(kind)),
            ],
        );
    }
}

#[tokio::test]
async fn notification_subtype_aliases_use_first_nonempty_string() {
    let ports = Recorder::default();
    let mut hook = admitted(HookEventType::Notification);
    for field in [
        "severity",
        "level",
        "type",
        "notificationType",
        "notification_type",
    ] {
        hook.data.insert(field.into(), json!(format!(" {field} ")));
        assert_observation!(
            ports,
            notification(&mut hook, &ports).await,
            &[observation("NOTIFICATION", Some(SESSION), Some(field))],
        );
    }
    hook.data.insert("notification_type".into(), json!([]));
    hook.data.insert("notificationType".into(), json!("  "));
    assert_observation!(
        ports,
        notification(&mut hook, &ports).await,
        &[observation("NOTIFICATION", Some(SESSION), Some("type"))],
    );
}

#[tokio::test]
async fn notification_unbound_observes_without_turn_effects() {
    let ports = Recorder::default();
    let mut hook = event(HookEventType::Notification);
    hook.lifecycle.wait_kind = Some(WaitKind::Input);
    hook.lifecycle.wait_resolution = Some(WaitResolution::Resumed);
    hook.lifecycle.wait_token = Some("admitted-wait".into());
    hook.data
        .insert("_platform_session_id".into(), json!(SESSION));
    assert_observation!(
        ports,
        notification(&mut hook, &ports).await,
        &[observation("NOTIFICATION", None, Some("general"))],
    );
    hook.metadata
        .insert("_platform_session_id".into(), json!("not-uuid"));
    assert_observation!(
        ports,
        notification(&mut hook, &ports).await,
        &[observation(
            "NOTIFICATION",
            Some("not-uuid"),
            Some("general"),
        )],
    );
}

#[tokio::test]
async fn permission_request_enters_approval_independently_of_hints() {
    let ports = Recorder::default();
    let mut hook = with_wait(HookEventType::PermissionRequest);
    hook.lifecycle.wait_kind = Some(WaitKind::Input);
    hook.data.insert("permission_type".into(), json!("tool"));
    assert_observation!(
        ports,
        permission_request(&mut hook, &ports).await,
        &[
            observation("PERMISSION_REQUEST", Some(SESSION), Some("tool")),
            Call::Turn(TurnEffect::Enter(WaitKind::Approval)),
        ],
    );
    let mut unbound = event(HookEventType::PermissionRequest);
    assert_observation!(
        ports,
        permission_request(&mut unbound, &ports).await,
        &[observation("PERMISSION_REQUEST", None, Some("unknown"))],
    );
}

#[tokio::test]
async fn permission_denied_resolves_abandoned_and_does_not_dispatch_without_binding() {
    let ports = Recorder::default();
    let mut hook = with_wait(HookEventType::PermissionDenied);
    hook.lifecycle.wait_resolution = Some(WaitResolution::Resumed);
    assert_observation!(
        ports,
        permission_denied(&mut hook, &ports).await,
        &[
            observation("PERMISSION_DENIED", Some(SESSION), None),
            Call::Turn(TurnEffect::Resolve(WaitResolution::Abandoned)),
        ],
    );
    let mut unbound = event(HookEventType::PermissionDenied);
    assert_observation!(
        ports,
        permission_denied(&mut unbound, &ports).await,
        &[observation("PERMISSION_DENIED", None, None)],
    );
}

#[tokio::test]
async fn wait_handlers_observe_but_do_not_dispatch_without_a_nonempty_token() {
    let ports = Recorder::default();
    for token in [None, Some(String::new())] {
        let mut notification_hook = admitted(HookEventType::Notification);
        notification_hook.lifecycle.wait_token = token.clone();
        notification_hook.lifecycle.wait_kind = Some(WaitKind::Input);
        notification_hook.lifecycle.wait_resolution = Some(WaitResolution::Resumed);
        assert_observation!(
            ports,
            notification(&mut notification_hook, &ports).await,
            &[observation("NOTIFICATION", Some(SESSION), Some("general"))],
        );
        let mut request = admitted(HookEventType::PermissionRequest);
        request.lifecycle.wait_token = token.clone();
        assert_observation!(
            ports,
            permission_request(&mut request, &ports).await,
            &[observation(
                "PERMISSION_REQUEST",
                Some(SESSION),
                Some("unknown"),
            )],
        );
        let mut denied = admitted(HookEventType::PermissionDenied);
        denied.lifecycle.wait_token = token;
        assert_observation!(
            ports,
            permission_denied(&mut denied, &ports).await,
            &[observation("PERMISSION_DENIED", Some(SESSION), None)],
        );
    }
}

#[tokio::test]
async fn before_model_records_catalog_alias_before_resuming() {
    let ports = Recorder::default();
    let mut hook = admitted(HookEventType::BeforeModel);
    hook.data.insert("model".into(), json!(" opus "));
    assert_observation!(
        ports,
        before_model(&mut hook, &ports).await,
        &[
            observation("BEFORE_MODEL", Some(SESSION), None),
            Call::ResolveModel(SessionSource::Claude, "opus".into()),
            Call::RecordModel("claude-opus-5-5".into()),
            Call::Turn(TurnEffect::Resume),
        ],
    );
}

#[tokio::test]
async fn codex_before_model_records_model_without_resuming() {
    let ports = Recorder::default();
    let mut hook = admitted(HookEventType::BeforeModel);
    hook.source = SessionSource::Codex;
    hook.data.insert("model".into(), json!("gpt-5.6"));
    assert_observation!(
        ports,
        before_model(&mut hook, &ports).await,
        &[
            observation("BEFORE_MODEL", Some(SESSION), None),
            Call::ResolveModel(SessionSource::Codex, "gpt-5.6".into()),
            Call::RecordModel("gpt-5.6".into()),
        ],
    );
}

#[tokio::test]
async fn before_model_with_no_reported_model_resumes_only_a_bound_non_codex_turn() {
    let ports = Recorder::default();
    let mut hook = admitted(HookEventType::BeforeModel);
    for value in [Value::Null, json!(8), json!(" ")] {
        hook.data.insert("model".into(), value);
        assert_observation!(
            ports,
            before_model(&mut hook, &ports).await,
            &[
                observation("BEFORE_MODEL", Some(SESSION), None),
                Call::Turn(TurnEffect::Resume),
            ],
        );
    }
    let mut unbound = event(HookEventType::BeforeModel);
    unbound.data.insert("model".into(), json!("opus"));
    assert_observation!(
        ports,
        before_model(&mut unbound, &ports).await,
        &[observation("BEFORE_MODEL", None, None)],
    );
}

#[tokio::test]
async fn post_model_switch_records_applied_model_and_skips_native_subagent() {
    let ports = Recorder::default();
    let mut hook = admitted(HookEventType::PostModelSwitch);
    hook.data.insert("to_model".into(), json!("opus"));
    hook.data.insert("requested_model".into(), json!("sonnet"));
    assert_observation!(
        ports,
        post_model_switch(&mut hook, &ports).await,
        &[
            Call::ResolveModel(SessionSource::Claude, "opus".into()),
            Call::RecordModel("claude-opus-5-5".into()),
        ],
    );
    hook.metadata
        .insert("_native_subagent_binding".into(), json!(true));
    assert_observation!(ports, post_model_switch(&mut hook, &ports).await, &[]);
}

#[tokio::test]
async fn post_model_switch_discards_unknown_alias_and_ignores_an_unbound_switch() {
    let ports = Recorder::default();
    let mut hook = admitted(HookEventType::PostModelSwitch);
    hook.data.insert("to_model".into(), json!("default"));
    assert_observation!(
        ports,
        post_model_switch(&mut hook, &ports).await,
        &[Call::ResolveModel(SessionSource::Claude, "default".into())],
    );
    hook.metadata.clear();
    assert_observation!(ports, post_model_switch(&mut hook, &ports).await, &[]);
}

#[tokio::test]
async fn codex_after_model_logs_failed_and_cancelled_attempts_without_usage_writes() {
    let ports = Recorder::default();
    for status in ["failed", "cancelled", "completed"] {
        let mut hook = admitted(HookEventType::AfterModel);
        hook.source = SessionSource::Codex;
        hook.data.insert("model".into(), json!("gpt-5.6"));
        hook.data.insert("status".into(), json!(status));
        hook.data.insert("turn_id".into(), json!("attempt-1"));
        hook.data.insert("error".into(), json!("retry pending"));
        hook.data
            .insert("token_usage".into(), json!({"input_tokens": 100}));
        let mut expected = vec![
            Call::ResolveModel(SessionSource::Codex, "gpt-5.6".into()),
            Call::RecordModel("gpt-5.6".into()),
        ];
        if status != "completed" {
            expected.push(Call::Failed(
                status.into(),
                json!("attempt-1"),
                json!("retry pending"),
            ));
        }
        assert_observation!(ports, after_model(&mut hook, &ports).await, &expected);
    }
}

#[tokio::test]
async fn codex_after_model_with_subagent_binding_logs_failure_without_writing_parent_model() {
    let ports = Recorder::default();
    let mut hook = admitted(HookEventType::AfterModel);
    hook.source = SessionSource::Codex;
    hook.metadata
        .insert("_native_subagent_binding".into(), json!(true));
    hook.data.insert("model".into(), json!("gpt-5.6"));
    hook.data.insert("status".into(), json!("failed"));
    hook.data.insert("turn_id".into(), Value::Null);
    hook.data.insert("error".into(), Value::Null);
    assert_observation!(
        ports,
        after_model(&mut hook, &ports).await,
        &[Call::Failed("failed".into(), Value::Null, Value::Null)],
    );
}

#[tokio::test]
async fn after_model_deoverlaps_cached_input_and_broadcasts_after_successful_write() {
    let mut hook = admitted(HookEventType::AfterModel);
    hook.data
        .insert("model_name".into(), json!("gemini-3-flash-agent"));
    hook.data.insert("model".into(), json!("unused"));
    hook.data.insert(
        "response".into(),
        json!({"usageMetadata": {
            "promptTokenCount": 41, "cachedContentTokenCount": 19, "candidatesTokenCount": 7,
            "thinkingTokenCount": 9, "toolUsePromptTokenCount": 11
        }}),
    );
    for usage_written in [true, false] {
        let ports = Recorder {
            usage_written,
            ..Recorder::default()
        };
        let model = Some("gemini-3-flash-agent".into());
        let mut expected = vec![
            observation("AFTER_MODEL", Some(SESSION), None),
            Call::Usage(22, 16, 0, 19, model.clone()),
        ];
        if usage_written {
            expected.push(Call::Broadcast(model));
        }
        assert_observation!(ports, after_model(&mut hook, &ports).await, &expected);
    }
}

#[tokio::test]
async fn after_model_reads_fallback_usage_fields_and_clamps_overlapping_input() {
    let ports = Recorder {
        usage_written: true,
        ..Recorder::default()
    };
    let mut hook = admitted(HookEventType::AfterModel);
    hook.data.insert("model_name".into(), json!(""));
    hook.data.insert("model".into(), json!("fallback-model"));
    hook.data.insert(
        "response".into(),
        json!({"usageMetadata": {
            "input": 8, "cached": 9, "output": 5, "thoughtsTokenCount": 0, "thoughts": 3
        }}),
    );
    assert_observation!(
        ports,
        after_model(&mut hook, &ports).await,
        &[
            observation("AFTER_MODEL", Some(SESSION), None),
            Call::Usage(0, 8, 0, 9, Some("fallback-model".into())),
            Call::Broadcast(Some("fallback-model".into())),
        ],
    );
}

#[tokio::test]
async fn after_model_without_typed_usage_or_binding_does_not_write_or_broadcast() {
    let ports = Recorder::default();
    let mut hook = admitted(HookEventType::AfterModel);
    for response in [
        Value::Null,
        json!({"usageMetadata": []}),
        json!({"usageMetadata": {}}),
    ] {
        hook.data.insert("response".into(), response);
        assert_observation!(
            ports,
            after_model(&mut hook, &ports).await,
            &[observation("AFTER_MODEL", Some(SESSION), None)],
        );
    }
    hook.metadata.clear();
    hook.data
        .insert("response".into(), json!({"usageMetadata": {"input": 8}}));
    for source in [SessionSource::Claude, SessionSource::Codex] {
        hook.source = source;
        assert_observation!(
            ports,
            after_model(&mut hook, &ports).await,
            &[observation("AFTER_MODEL", None, None)],
        );
    }
}

#[tokio::test]
async fn after_model_does_not_supply_a_model_when_the_payload_is_missing_it() {
    let ports = Recorder {
        usage_written: true,
        ..Recorder::default()
    };
    let mut hook = admitted(HookEventType::AfterModel);
    hook.data
        .insert("response".into(), json!({"usageMetadata": {"output": 2}}));
    assert_observation!(
        ports,
        after_model(&mut hook, &ports).await,
        &[
            observation("AFTER_MODEL", Some(SESSION), None),
            Call::Usage(0, 2, 0, 0, None),
            Call::Broadcast(None),
        ],
    );
}
