use std::future::Future;

use gobby_core::admission::py_strip;
use gobby_ingress::{handlers::misc::neutral_observation_response, seams::HandlerError};
use gobby_sessions::hook_rows::HookUsage;
use gobby_workflows::event::{
    HookEvent, HookEventType, HookResponse, SessionSource, WaitKind, WaitResolution,
};
use serde_json::Value;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnEffect {
    Enter(WaitKind),
    Resolve(WaitResolution),
    Resume,
}

pub trait ObservationPorts: Sync {
    fn observe(&self, name: &str, session: Option<&str>, subtype: Option<&str>);

    fn turn(
        &self,
        session: Uuid,
        event: &HookEvent,
        effect: TurnEffect,
    ) -> impl Future<Output = ()> + Send;

    /// Ends the pending Git-operation claim of a call that will never run.
    fn cancel_git_operation(&self, session: Uuid, call_id: &str)
    -> impl Future<Output = ()> + Send;

    fn resolve_model(
        &self,
        source: SessionSource,
        name: &str,
    ) -> impl Future<Output = Option<String>> + Send;

    fn record_model(&self, session: Uuid, model: &str) -> impl Future<Output = ()> + Send;

    fn update_usage(
        &self,
        session: Uuid,
        usage: HookUsage<'_>,
    ) -> impl Future<Output = bool> + Send;

    fn broadcast_usage(
        &self,
        session: Uuid,
        reported_model: Option<&str>,
    ) -> impl Future<Output = ()> + Send;

    fn codex_request_failed(&self, session: Uuid, status: &str, event: &HookEvent);
}

macro_rules! neutral_handlers {
    ($($handler:ident => $kind:ident),+ $(,)?) => {
        $(
            pub async fn $handler(
                event: &mut HookEvent,
                ports: &impl ObservationPorts,
            ) -> Result<HookResponse, HandlerError> {
                Ok(observe(HookEventType::$kind, event, ports, None))
            }
        )+
    };
}

neutral_handlers! {
    setup => Setup,
    user_prompt_expansion => UserPromptExpansion,
    post_tool_batch => PostToolBatch,
    message_display => MessageDisplay,
    directory_added => DirectoryAdded,
    before_tool_selection => BeforeToolSelection,
    pre_model_switch => PreModelSwitch,
    task_created => TaskCreated,
    task_completed => TaskCompleted,
    teammate_idle => TeammateIdle,
    instructions_loaded => InstructionsLoaded,
    config_change => ConfigChange,
    cwd_changed => CwdChanged,
    file_changed => FileChanged,
    elicitation => Elicitation,
    elicitation_result => ElicitationResult,
}

pub async fn notification(
    event: &mut HookEvent,
    ports: &impl ObservationPorts,
) -> Result<HookResponse, HandlerError> {
    let subtype = [
        "notification_type",
        "notificationType",
        "type",
        "level",
        "severity",
    ]
    .iter()
    .filter_map(|key| event.data.get(*key).and_then(Value::as_str))
    .map(py_strip)
    .find(|subtype| !subtype.is_empty())
    .unwrap_or("general");
    let response = observe(HookEventType::Notification, event, ports, Some(subtype));
    let lifecycle = &event.lifecycle;
    let effect = lifecycle
        .wait_resolution
        .map(TurnEffect::Resolve)
        .or_else(|| lifecycle.wait_kind.map(TurnEffect::Enter));
    if let Some(effect) = effect {
        dispatch_wait(event, ports, effect).await;
    }
    Ok(response)
}

pub async fn permission_request(
    event: &mut HookEvent,
    ports: &impl ObservationPorts,
) -> Result<HookResponse, HandlerError> {
    let subtype = event
        .data
        .get("permission_type")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let response = observe(
        HookEventType::PermissionRequest,
        event,
        ports,
        Some(subtype),
    );
    dispatch_wait(event, ports, TurnEffect::Enter(WaitKind::Approval)).await;
    Ok(response)
}

pub async fn permission_denied(
    event: &mut HookEvent,
    ports: &impl ObservationPorts,
) -> Result<HookResponse, HandlerError> {
    let response = observe(HookEventType::PermissionDenied, event, ports, None);
    dispatch_wait(event, ports, TurnEffect::Resolve(WaitResolution::Abandoned)).await;
    let call_id = event.data.get("tool_use_id").and_then(Value::as_str);
    if let Some(call_id) = call_id.filter(|id| !id.is_empty())
        && let Some(session) = platform_session(event)
    {
        ports.cancel_git_operation(session, call_id).await;
    }
    Ok(response)
}

pub async fn before_model(
    event: &mut HookEvent,
    ports: &impl ObservationPorts,
) -> Result<HookResponse, HandlerError> {
    let response = observe(HookEventType::BeforeModel, event, ports, None);
    if let Some(session) = platform_session(event) {
        record_reported_model(session, event, "model", ports).await;
        // Codex requests can run outside the prompt-to-Stop turn.
        if event.source != SessionSource::Codex {
            ports.turn(session, event, TurnEffect::Resume).await;
        }
    }
    Ok(response)
}

pub async fn post_model_switch(
    event: &mut HookEvent,
    ports: &impl ObservationPorts,
) -> Result<HookResponse, HandlerError> {
    if let Some(session) = platform_session(event) {
        record_reported_model(session, event, "to_model", ports).await;
    }
    Ok(HookResponse::default())
}

pub async fn after_model(
    event: &mut HookEvent,
    ports: &impl ObservationPorts,
) -> Result<HookResponse, HandlerError> {
    let session = platform_session(event);
    if let Some(session) = session.filter(|_| event.source == SessionSource::Codex) {
        record_reported_model(session, event, "model", ports).await;
        if let Some(status @ ("failed" | "cancelled")) =
            event.data.get("status").and_then(Value::as_str)
        {
            ports.codex_request_failed(session, status, event);
        }
        // The transcript ledger owns Codex totals. This event describes one attempt.
        return Ok(HookResponse::default());
    }

    let response = observe(HookEventType::AfterModel, event, ports, None);
    if let Some(session) = session
        && let Some(usage) = typed_usage(event)
    {
        let model = usage.model;
        if ports.update_usage(session, usage).await {
            ports.broadcast_usage(session, model).await;
        }
    }
    Ok(response)
}

fn observe(
    kind: HookEventType,
    event: &HookEvent,
    ports: &impl ObservationPorts,
    subtype: Option<&str>,
) -> HookResponse {
    let (name, session, response) = neutral_observation_response(kind, &event.metadata);
    ports.observe(&name, session, subtype);
    response
}

fn platform_session(event: &HookEvent) -> Option<Uuid> {
    event
        .metadata
        .get("_platform_session_id")
        .and_then(Value::as_str)
        .and_then(|session| session.parse().ok())
}

async fn dispatch_wait(event: &HookEvent, ports: &impl ObservationPorts, effect: TurnEffect) {
    if event
        .lifecycle
        .wait_token
        .as_deref()
        .is_some_and(|token| !token.is_empty())
        && let Some(session) = platform_session(event)
    {
        ports.turn(session, event, effect).await;
    }
}

async fn record_reported_model(
    session: Uuid,
    event: &HookEvent,
    field: &str,
    ports: &impl ObservationPorts,
) {
    // A native subagent binds to its parent's session.
    if event.metadata.get("_native_subagent_binding") == Some(&Value::Bool(true)) {
        return;
    }
    let Some(name) = event
        .data
        .get(field)
        .and_then(Value::as_str)
        .map(py_strip)
        .filter(|name| !name.is_empty())
    else {
        return;
    };
    if let Some(canonical) = ports.resolve_model(event.source, name).await {
        ports.record_model(session, &canonical).await;
    } else if name.contains('-') {
        ports.record_model(session, name).await;
    }
}

fn typed_usage(event: &HookEvent) -> Option<HookUsage<'_>> {
    let usage = event
        .data
        .get("response")?
        .as_object()?
        .get("usageMetadata")?
        .as_object()?;
    if usage.is_empty() {
        return None;
    }
    let prompt = token_count(usage.get("promptTokenCount").or_else(|| usage.get("input")));
    let cache_read = token_count(
        usage
            .get("cachedContentTokenCount")
            .or_else(|| usage.get("cached")),
    );
    if cache_read > prompt {
        tracing::warn!("Typed model usage reported more cached tokens than prompt tokens");
    }
    let candidates = token_count(
        usage
            .get("candidatesTokenCount")
            .or_else(|| usage.get("output")),
    );
    let thinking = token_count(
        ["thoughtsTokenCount", "thinkingTokenCount", "thoughts"]
            .iter()
            .filter_map(|key| usage.get(*key))
            .find(|value| json_truthy(value)),
    );
    let model = event
        .data
        .get("model_name")
        .filter(|value| json_truthy(value))
        .or_else(|| event.data.get("model"))
        .and_then(Value::as_str);
    Some(HookUsage {
        input_tokens: (prompt - cache_read).max(0),
        output_tokens: candidates.saturating_add(thinking),
        cache_read_tokens: cache_read,
        model,
        ..HookUsage::default()
    })
}

fn token_count(value: Option<&Value>) -> i64 {
    match value {
        Some(Value::Number(number)) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|number| number as i64)),
        Some(Value::String(number)) => py_strip(number).parse().ok(),
        _ => None,
    }
    .unwrap_or_default()
    .max(0)
}

fn json_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|number| number != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
    }
}

#[cfg(test)]
#[path = "observation/tests.rs"]
mod tests;
