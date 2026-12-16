//! The dormant HTTP boundary for native tool chat.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Extension, Router};
use gobby_core::admission::grant::RuntimeGrantCaller;
use gobby_core::ai::generation::tool_loop::ToolLoopLimits;
use gobby_core::ai::generation::transport::ToolPolicy;
use gobby_core::child::ProviderEnvironment;
use gobby_core::route_family::BoxFut;
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value, json};
use tokio::sync::watch;
use uuid::{Uuid, Version};

use super::candidates::{self, Attempt};
use super::generation::cancellation_requested;
use super::tool_lease::{ToolLease, ToolLeaseRuntime, with_tool_lease};
use super::tools::{ToolRuntime, validate_read_only_command, validate_read_only_policy};
use super::{CapabilityUnavailable, GenerationError, TextGenerationRequest, endpoint};
use crate::AiState;
use crate::registry::{AdapterStyle, Capability, CapabilityBinding, CapabilityRegistry};

/// The validated fields the route passes to tool chat.
pub struct ChatRequest {
    pub system_prompt: Option<String>,
    pub prompt: String,
    pub project_path: PathBuf,
    pub tool_policy: ToolPolicy,
    pub caller: String,
    pub request_id: Uuid,
    pub profile: Option<String>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub candidates: Vec<Value>,
    pub limits: Option<ToolLoopLimits>,
    pub tool_timeout: Option<Duration>,
    pub reasoning_effort: Option<String>,
}

/// The completion and tool investigation independent of its HTTP representation.
pub struct ChatCompletion {
    pub text: String,
    pub model: String,
    pub tool_use_count: usize,
    pub turns: usize,
    pub tools: BTreeMap<String, usize>,
    pub adapter_style: String,
    pub stop_reason: Option<String>,
    pub usage: Option<Map<String, Value>>,
    pub applied_reasoning_effort: Option<String>,
}

/// The managed tool-chat service used by the dormant route.
pub trait ChatService: Send + Sync {
    fn complete(
        &self,
        caller: RuntimeGrantCaller,
        request: ChatRequest,
    ) -> BoxFut<'_, Result<ChatCompletion, GenerationError>>;
}

/// Inputs for the adapter selected by the daemon's chat dispatcher.
pub struct ManagedChatRun {
    pub request: ChatRequest,
    pub limits: ToolLoopLimits,
    pub executor: Arc<ToolRuntime>,
    pub lease: ToolLease,
    pub deadline: Instant,
    pub cancelled: watch::Receiver<bool>,
}

/// Supplies the tool channel to a provider dispatcher using an isolated
/// credential and the authorized checkout for the duration of one request.
pub struct ManagedChatService<R> {
    runtime: Arc<ToolLeaseRuntime>,
    tool_bin: PathBuf,
    default_limits: ToolLoopLimits,
    dispatch: Arc<R>,
}

impl<R> ManagedChatService<R> {
    pub fn new(
        runtime: Arc<ToolLeaseRuntime>,
        tool_bin: PathBuf,
        default_limits: ToolLoopLimits,
        dispatch: R,
    ) -> Self {
        Self {
            runtime,
            tool_bin,
            default_limits,
            dispatch: Arc::new(dispatch),
        }
    }
}

impl<R, F> ChatService for ManagedChatService<R>
where
    R: Fn(ManagedChatRun) -> F + Send + Sync + 'static,
    F: std::future::Future<Output = Result<ChatCompletion, GenerationError>> + Send + 'static,
{
    fn complete(
        &self,
        caller: RuntimeGrantCaller,
        mut request: ChatRequest,
    ) -> BoxFut<'_, Result<ChatCompletion, GenerationError>> {
        Box::pin(async move {
            let limits = request.limits.unwrap_or(self.default_limits);
            let timeout = limits.loop_timeout();
            limits
                .validate()
                .map_err(|error| GenerationError::Rejected(error.to_string()))?;
            validate_read_only_policy(&request.tool_policy)
                .map_err(|error| GenerationError::Rejected(error.to_string()))?;
            for command in &request.tool_policy.tools {
                validate_read_only_command(command)
                    .map_err(|error| GenerationError::Rejected(error.to_string()))?;
            }
            if !self.tool_bin.is_absolute() {
                return Err(GenerationError::Failed(
                    "gcode runtime path is unavailable".into(),
                ));
            }
            let (session, issuer) = self.runtime.bind(caller).await?;
            let dispatch = self.dispatch.clone();
            let bin = self.tool_bin.clone();
            // The hub caps role validity at 24 hours.
            let lifetime = timeout.min(Duration::from_secs(24 * 60 * 60));
            let deadline = Instant::now()
                .checked_add(lifetime)
                .ok_or_else(chat_timeout)?;
            with_tool_lease(
                issuer,
                session,
                request.project_path.clone(),
                lifetime,
                move |lease, cancelled| async move {
                    let tool_timeout = request
                        .tool_timeout
                        .unwrap_or_else(|| limits.tool_timeout());
                    request.project_path.clone_from(&lease.project_path);
                    let mut environment: ProviderEnvironment = lease
                        .launch
                        .env
                        .iter()
                        .map(|(key, value)| (key.into(), value.into()))
                        .collect();
                    environment.insert("PATH".into(), bin.into_os_string());
                    let executor = Arc::new(
                        ToolRuntime::new(
                            request.tool_policy.clone(),
                            lease.project_path.clone(),
                            limits,
                            environment,
                        )
                        .map_err(|error| GenerationError::Rejected(error.to_string()))?
                        .bound(
                            tool_timeout,
                            deadline,
                            lease.directory.clone(),
                        ),
                    );
                    let run = ManagedChatRun {
                        request,
                        limits,
                        executor: executor.clone(),
                        lease,
                        deadline,
                        cancelled: cancelled.clone(),
                    };
                    // Catch adapter panics and drain blocking tool workers before the
                    // lease owner removes the file and revokes the hub credential.
                    let result = tokio::spawn(async move {
                        tokio::select! {
                            biased;
                            () = cancellation_requested(cancelled) => {
                                Err(GenerationError::Failed("tool chat cancelled".into()))
                            }
                            result = tokio::time::timeout_at(deadline.into(), dispatch(run)) => {
                                result.map_err(|_| chat_timeout())?
                            }
                        }
                    })
                    .await;
                    let tools = tokio::task::spawn_blocking(move || executor.close())
                        .await
                        .map_err(|_| {
                            GenerationError::Failed("tool executor cleanup failed".into())
                        })?;
                    let mut result = result
                        .map_err(|_| GenerationError::Failed("tool adapter failed".into()))??;
                    if result.tools.is_empty() {
                        result.tools = tools;
                    }
                    Ok(result)
                },
            )
            .await
        })
    }
}

fn chat_timeout() -> GenerationError {
    GenerationError::Failed("tool chat deadline elapsed".into())
}

/// The candidate binding and resolved fields a CLI exchange factory receives.
pub struct ChatBinding {
    pub binding: CapabilityBinding,
    pub model: String,
    pub reasoning_effort: Option<String>,
}

/// Dispatch using the native tool-chat capability registry. The daemon supplies
/// its CLI exchange factory separately from the built-in HTTP exchange.
pub async fn dispatch_native_chat(
    state: Arc<AiState>,
    run: ManagedChatRun,
    cli: impl for<'a> Fn(
        &'a ManagedChatRun,
        ChatBinding,
    ) -> BoxFut<'a, Result<ChatCompletion, GenerationError>>,
) -> Result<ChatCompletion, GenerationError> {
    let config = state
        .config()
        .ok_or_else(|| GenerationError::Failed("daemon config not found".into()))?;
    let request = &run.request;
    let attempts = candidates::candidate_requests_for(
        &TextGenerationRequest {
            profile: request.profile.clone(),
            provider: request.provider.clone(),
            model: request.model.clone(),
            candidates: request.candidates.clone(),
            reasoning_effort: request.reasoning_effort.clone(),
            ..Default::default()
        },
        &config,
        Capability::ToolChat,
    )?;
    let status = CapabilityRegistry::build(&state).status(Capability::ToolChat);
    let mut unavailable = Vec::new();
    for attempt in attempts {
        let label = attempt.label();
        let result = async {
            let selected = select_chat(&status, &attempt)?;
            if selected.binding.adapter_style == AdapterStyle::OpenaiCompatible {
                endpoint::chat(state.clone(), config.clone(), &run, selected).await
            } else {
                cli(&run, selected).await
            }
        }
        .await;
        match result {
            Err(GenerationError::Unavailable(error)) => {
                unavailable.push(format!(
                    "{label}: CapabilityUnavailableError: {}",
                    capability_reason(&error)
                ));
            }
            result => return result,
        }
    }
    let reason = if unavailable.is_empty() {
        "No tool_chat candidate succeeded (tried: []; errors: [])".to_owned()
    } else {
        format!(
            "All tool_chat candidates unavailable: {}",
            unavailable.join("; ")
        )
    };
    Err(GenerationError::Unavailable(CapabilityUnavailable {
        provider: None,
        model: None,
        reason: Some(reason),
    }))
}

fn select_chat(
    status: &crate::registry::CapabilityStatus,
    attempt: &Attempt,
) -> Result<ChatBinding, GenerationError> {
    let binding = candidates::select_for(
        status,
        attempt.provider.as_deref(),
        attempt.model.as_deref(),
        Capability::ToolChat,
    )?;
    let model = attempt
        .model
        .as_ref()
        .filter(|model| !model.is_empty())
        .or_else(|| binding.models.first())
        .cloned()
        .unwrap_or_default();
    Ok(ChatBinding {
        binding: binding.clone(),
        model,
        reasoning_effort: candidates::gate_reasoning(attempt, binding)?,
    })
}

/// Build the route without mounting it in the daemon.
pub fn chat_router(service: Arc<dyn ChatService>) -> Router {
    Router::new()
        .route("/api/llm/chat/completions", post(complete))
        .with_state(service)
}

async fn complete(
    State(service): State<Arc<dyn ChatService>>,
    caller: Option<Extension<RuntimeGrantCaller>>,
    body: Bytes,
) -> Response {
    let payload = match Payload::decode(&body) {
        Ok(payload) => payload,
        Err(error) => return detail(StatusCode::UNPROCESSABLE_ENTITY, json!([error])),
    };
    let Some(Extension(caller)) = caller.filter(|Extension(caller)| {
        caller
            .principal
            .session_id
            .as_deref()
            .is_some_and(|id| Uuid::parse_str(id).is_ok())
    }) else {
        return detail(
            StatusCode::UNAUTHORIZED,
            json!("Authenticated session header is required"),
        );
    };
    let request = match payload.into_request() {
        Ok(request) => request,
        Err(error) => return error_response(error),
    };
    let request_id = request.request_id;
    let request_caller = request.caller.clone();
    match service.complete(caller, request).await {
        Ok(result) => json_response(StatusCode::OK, result.response(&request_caller, request_id)),
        Err(error) => error_response(error),
    }
}

impl ChatCompletion {
    fn response(self, caller: &str, request_id: Uuid) -> Value {
        let finish = match self.stop_reason.as_deref() {
            None | Some("" | "completed" | "stop") => "stop",
            Some("max_turns" | "max_tool_calls") => "length",
            Some(reason) => reason,
        };
        let mut response = json!({
            "choices": [{
                "message": {"role": "assistant", "content": self.text},
                "finish_reason": finish,
            }],
            "model": self.model,
            "investigation": {
                "caller": caller,
                "request_id": request_id,
                "tool_use_count": self.tool_use_count,
                "turns": self.turns,
                "tools": self.tools,
                "adapter_style": self.adapter_style,
                "stop_reason": self.stop_reason,
            },
        });
        if let Some(usage) = self.usage {
            response["usage"] = Value::Object(usage);
        }
        if let Some(effort) = self.applied_reasoning_effort {
            response["applied_reasoning_effort"] = Value::String(effort);
        }
        response
    }
}

fn detail(status: StatusCode, detail: Value) -> Response {
    json_response(status, json!({"detail": detail}))
}

fn json_response(status: StatusCode, body: Value) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        body.to_string(),
    )
        .into_response()
}

fn error_response(error: GenerationError) -> Response {
    match error {
        GenerationError::Unavailable(error) => {
            let reason = error
                .reason
                .as_deref()
                .filter(|reason| !reason.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| capability_reason(&error));
            json_response(
                StatusCode::BAD_REQUEST,
                json!({
                    "code": "capability_unavailable",
                    "capability": "tool_chat",
                    "provider": error.provider,
                    "model": error.model,
                    "reason": reason,
                }),
            )
        }
        GenerationError::Rejected(message) | GenerationError::ReasoningRejected(message) => {
            detail(StatusCode::BAD_REQUEST, json!(message))
        }
        GenerationError::Failed(_) => {
            detail(StatusCode::INTERNAL_SERVER_ERROR, json!("tool_chat failed"))
        }
    }
}

fn capability_reason(error: &CapabilityUnavailable) -> String {
    let mut message = error
        .reason
        .as_deref()
        .filter(|reason| !reason.is_empty())
        .unwrap_or("No available binding for tool_chat")
        .to_owned();
    if let Some(provider) = error.provider.as_deref().filter(|value| !value.is_empty()) {
        message.push_str(&format!(" (provider={provider})"));
    }
    if let Some(model) = error.model.as_deref().filter(|value| !value.is_empty()) {
        message.push_str(&format!(" (model={model})"));
    }
    message
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Role {
    System,
    User,
    Assistant,
}

#[derive(Deserialize)]
struct Message {
    role: Role,
    content: String,
}

#[derive(Deserialize)]
struct Policy {
    cli: String,
    tools: Vec<String>,
    #[serde(default)]
    allow_mutation: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Limits {
    #[serde(deserialize_with = "required_optional_turns")]
    max_turns: Option<usize>,
    max_tool_calls: usize,
    max_bytes_per_tool_result: usize,
    tool_timeout_seconds: f64,
    loop_timeout_seconds: u64,
}

fn required_optional_turns<'de, D: Deserializer<'de>>(value: D) -> Result<Option<usize>, D::Error> {
    Option::deserialize(value)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Payload {
    messages: Vec<Message>,
    project_path: String,
    tool_policy: Policy,
    caller: String,
    request_id: Uuid,
    profile: Option<String>,
    provider: Option<String>,
    model: Option<String>,
    #[serde(default)]
    candidates: Vec<Value>,
    limits: Option<Limits>,
    reasoning_effort: Option<String>,
}

impl Payload {
    fn decode(body: &[u8]) -> Result<Self, Value> {
        let input = serde_json::from_slice::<Value>(body)
            .map_err(|error| validation("json_invalid", &[], &error.to_string(), &Value::Null))?;
        let fields = input.as_object().ok_or_else(|| {
            validation(
                "model_attributes_type",
                &[],
                "Input should be a valid dictionary or object to extract fields from",
                &input,
            )
        })?;
        check_fields(
            fields,
            &[],
            &[
                "messages",
                "project_path",
                "tool_policy",
                "caller",
                "request_id",
            ],
            &[
                "profile",
                "provider",
                "model",
                "candidates",
                "limits",
                "reasoning_effort",
            ],
        )?;
        if let Some(limits) = input["limits"].as_object() {
            check_fields(
                limits,
                &["limits"],
                &[
                    "max_turns",
                    "max_tool_calls",
                    "max_bytes_per_tool_result",
                    "tool_timeout_seconds",
                    "loop_timeout_seconds",
                ],
                &[],
            )?;
        }
        if let Some(candidates) = input["candidates"].as_array()
            && let Some((index, invalid)) = candidates
                .iter()
                .enumerate()
                .find(|(_, value)| !value.is_string() && !value.is_object())
        {
            let mut error = validation(
                "string_type",
                &["candidates"],
                "Input should be a valid string",
                invalid,
            );
            error["loc"] = json!(["body", "candidates", index, "str"]);
            return Err(error);
        }
        let payload: Self = serde_json::from_value(input.clone())
            .map_err(|error| validation("value_error", &[], &error.to_string(), &input))?;
        if payload.request_id.get_version() != Some(Version::Random) {
            let mut error = validation(
                "uuid_version",
                &["request_id"],
                "UUID version 4 expected",
                &input["request_id"],
            );
            error["ctx"] = json!({"expected_version": 4});
            return Err(error);
        }
        for (invalid, kind, path, message) in [
            (
                payload.messages.is_empty(),
                "too_short",
                &["messages"][..],
                "List should have at least 1 item",
            ),
            (
                payload.project_path.is_empty(),
                "string_too_short",
                &["project_path"],
                "String should have at least 1 character",
            ),
            (
                payload.tool_policy.cli != "gcode",
                "literal_error",
                &["tool_policy", "cli"],
                "Input should be 'gcode'",
            ),
            (
                payload.tool_policy.tools.is_empty(),
                "too_short",
                &["tool_policy", "tools"],
                "Tuple should have at least 1 item",
            ),
            (
                payload.tool_policy.allow_mutation,
                "literal_error",
                &["tool_policy", "allow_mutation"],
                "Input should be False",
            ),
            (
                payload.caller.trim().is_empty(),
                "value_error",
                &["caller"],
                "Value error, caller must not be blank",
            ),
        ] {
            if invalid {
                let value = path.iter().fold(&input, |value, key| &value[*key]);
                return Err(validation(kind, path, message, value));
            }
        }
        if let Some(limits) = &payload.limits {
            for (invalid, field) in [
                (limits.max_turns == Some(0), "max_turns"),
                (limits.max_tool_calls == 0, "max_tool_calls"),
                (
                    limits.max_bytes_per_tool_result == 0,
                    "max_bytes_per_tool_result",
                ),
                (
                    !limits.tool_timeout_seconds.is_finite() || limits.tool_timeout_seconds <= 0.0,
                    "tool_timeout_seconds",
                ),
                (limits.loop_timeout_seconds == 0, "loop_timeout_seconds"),
            ] {
                if invalid {
                    let mut error = validation(
                        "greater_than",
                        &["limits", field],
                        "Input should be greater than 0",
                        &input["limits"][field],
                    );
                    error["ctx"] = json!({"gt": 0});
                    return Err(error);
                }
            }
        }
        Ok(payload)
    }

    fn into_request(self) -> Result<ChatRequest, GenerationError> {
        let mut system = Vec::new();
        let mut prompt = Vec::new();
        for message in self.messages {
            if message.content.trim().is_empty() {
                continue;
            }
            match message.role {
                Role::System => system.push(message.content),
                Role::User => prompt.push(format!("User:\n{}", message.content)),
                Role::Assistant => prompt.push(format!("Assistant:\n{}", message.content)),
            }
        }
        if prompt.is_empty() {
            return Err(GenerationError::Rejected(
                "chat completion requires at least one non-empty user or assistant message".into(),
            ));
        }
        if let Some(limits) = &self.limits {
            const MIN_TYPED_ERROR_BYTES: usize = br#"{"error":"result exceeds cap","error_code":"tool_result_too_large","success":false}"#.len();
            if limits.max_bytes_per_tool_result < MIN_TYPED_ERROR_BYTES {
                return Err(GenerationError::Rejected(format!(
                    "max_bytes_per_tool_result must be at least {MIN_TYPED_ERROR_BYTES} bytes to carry a typed error result"
                )));
            }
        }
        let explicit = [&self.profile, &self.provider, &self.model]
            .into_iter()
            .any(|text| text.as_deref().is_some_and(|text| !text.is_empty()))
            || !self.candidates.is_empty();
        let profile = if explicit {
            self.profile
        } else {
            Some("feature_high".into())
        };
        let tool_timeout = self
            .limits
            .as_ref()
            .map(|limits| Duration::try_from_secs_f64(limits.tool_timeout_seconds))
            .transpose()
            .map_err(|_| {
                GenerationError::Rejected(
                    "tool_timeout_seconds exceeds the supported duration".into(),
                )
            })?;
        Ok(ChatRequest {
            system_prompt: (!system.is_empty()).then(|| system.join("\n\n")),
            prompt: prompt.join("\n\n"),
            project_path: self.project_path.into(),
            tool_policy: ToolPolicy {
                cli: self.tool_policy.cli,
                tools: self.tool_policy.tools,
                allow_mutation: false,
            },
            caller: self.caller.trim().to_owned(),
            request_id: self.request_id,
            profile,
            provider: self.provider,
            model: self.model,
            candidates: self.candidates,
            tool_timeout,
            limits: self.limits.map(|limits| ToolLoopLimits {
                max_turns: limits.max_turns,
                max_tool_calls: limits.max_tool_calls,
                max_bytes_per_tool_result: limits.max_bytes_per_tool_result,
                tool_timeout_seconds: limits.tool_timeout_seconds.ceil() as u64,
                loop_timeout_seconds: limits.loop_timeout_seconds,
            }),
            reasoning_effort: self.reasoning_effort,
        })
    }
}

fn check_fields(
    fields: &Map<String, Value>,
    parent: &[&str],
    required: &[&str],
    optional: &[&str],
) -> Result<(), Value> {
    for &name in required {
        if !fields.contains_key(name) {
            let path: Vec<_> = parent.iter().copied().chain([name]).collect();
            return Err(validation(
                "missing",
                &path,
                "Field required",
                &Value::Object(fields.clone()),
            ));
        }
    }
    for (name, value) in fields {
        if !required.contains(&name.as_str()) && !optional.contains(&name.as_str()) {
            let path: Vec<_> = parent.iter().copied().chain([name.as_str()]).collect();
            return Err(validation(
                "extra_forbidden",
                &path,
                "Extra inputs are not permitted",
                value,
            ));
        }
    }
    Ok(())
}

fn validation(kind: &str, path: &[&str], message: &str, input: &Value) -> Value {
    let loc: Vec<_> = std::iter::once("body")
        .chain(path.iter().copied())
        .collect();
    json!({"type": kind, "loc": loc, "msg": message, "input": input})
}
