//! Server-owned tool loops for OpenAI-compatible endpoints.

use std::future::Future;
use std::sync::Arc;

use gobby_core::ai::generation::transport::build_request_body;
use gobby_core::ai::generation::{
    ChatCompletion, ChatCompletionRequest, ChatMessage, ChatTransport, DirectGenerationTarget,
    ToolCall, ToolChoice, ToolExecutor, ToolLoopLimits, ToolLoopOutcome, run_tool_loop,
};
use gobby_core::ai_types::{AiError, TokenUsage};
use serde::Deserialize;
use serde_json::Value;
use tokio::runtime::Handle;

/// Runs the tool loop over a caller-owned endpoint exchange.
///
/// The caller resolves and authorizes the endpoint, supplies the exchange and executor,
/// and selects the request or configured limits before entering this dormant adapter.
pub async fn run_endpoint_tool_loop<F, Fut>(
    send: F,
    model: String,
    executor: Arc<dyn ToolExecutor>,
    messages: Vec<ChatMessage>,
    limits: ToolLoopLimits,
    max_tokens: Option<usize>,
) -> Result<ToolLoopOutcome, AiError>
where
    F: Fn(Value) -> Fut + Send + 'static,
    Fut: Future<Output = Result<Value, AiError>> + Send,
{
    let transport = EndpointTransport {
        send,
        runtime: Handle::current(),
        target: DirectGenerationTarget {
            model: Some(model),
            ..DirectGenerationTarget::default()
        },
    };
    tokio::task::spawn_blocking(move || {
        run_tool_loop(&transport, executor, messages, &limits, max_tokens)
    })
    .await
    .map_err(|error| AiError::TransportFailure {
        status: None,
        body: None,
        source: format!("endpoint tool loop worker failed: {error}"),
        timeout: false,
    })?
}

struct EndpointTransport<F> {
    send: F,
    runtime: Handle,
    target: DirectGenerationTarget,
}

impl<F, Fut> ChatTransport for EndpointTransport<F>
where
    F: Fn(Value) -> Fut,
    Fut: Future<Output = Result<Value, AiError>>,
{
    fn complete(&self, request: ChatCompletionRequest<'_>) -> Result<ChatCompletion, AiError> {
        let payload = build_request_body(&self.target, &request);
        let response = self
            .runtime
            .block_on(async { tokio::time::timeout(request.timeout, (self.send)(payload)).await });
        match response {
            Ok(response) => parse_completion(response?),
            // The shared loop checks its wall-clock deadline immediately after this turn.
            Err(_) => Ok(ChatCompletion::default()),
        }
    }

    fn route(&self) -> &'static str {
        "endpoint"
    }

    fn initial_tool_choice(&self) -> ToolChoice {
        ToolChoice::Auto
    }

    fn model(&self) -> Option<&str> {
        self.target.model.as_deref()
    }
}

#[derive(Deserialize)]
struct WireCompletion {
    choices: Vec<WireChoice>,
    model: Option<String>,
    usage: Option<WireUsage>,
}

#[derive(Deserialize)]
struct WireChoice {
    message: WireMessage,
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct WireMessage {
    content: Option<String>,
    tool_calls: Option<Vec<WireToolCall>>,
}

#[derive(Deserialize)]
struct WireToolCall {
    id: String,
    function: WireFunction,
}

#[derive(Deserialize)]
struct WireFunction {
    name: String,
    arguments: Option<String>,
}

#[derive(Deserialize)]
struct WireUsage {
    prompt_tokens: Option<usize>,
    completion_tokens: Option<usize>,
    total_tokens: Option<usize>,
}

fn parse_completion(response: Value) -> Result<ChatCompletion, AiError> {
    let WireCompletion {
        choices,
        model,
        usage,
    } = serde_json::from_value(response).map_err(|_| parse_error("invalid endpoint completion"))?;
    let choice = choices
        .into_iter()
        .next()
        .ok_or_else(|| parse_error("endpoint completion has no choices"))?;
    let tool_calls = choice
        .message
        .tool_calls
        .unwrap_or_default()
        .into_iter()
        .map(parse_tool_call)
        .collect::<Result<_, _>>()?;
    Ok(ChatCompletion {
        content: choice.message.content,
        tool_calls,
        finish_reason: choice.finish_reason,
        model,
        usage: usage.map(|usage| TokenUsage {
            input_tokens: usage.prompt_tokens,
            output_tokens: usage.completion_tokens,
            total_tokens: usage.total_tokens,
        }),
    })
}

fn parse_tool_call(call: WireToolCall) -> Result<ToolCall, AiError> {
    if call.id.is_empty() || call.function.name.is_empty() {
        return Err(parse_error("endpoint tool call is missing its name or ID"));
    }
    let raw = call
        .function
        .arguments
        .as_deref()
        .filter(|value| !value.is_empty())
        .unwrap_or("{}");
    let arguments = serde_json::from_str(raw)
        .map_err(|_| parse_error("endpoint tool call has invalid JSON arguments"))?;
    Ok(ToolCall {
        id: call.id,
        name: call.function.name,
        arguments,
    })
}

fn parse_error(source: &str) -> AiError {
    AiError::ParseFailure {
        source: source.into(),
    }
}
