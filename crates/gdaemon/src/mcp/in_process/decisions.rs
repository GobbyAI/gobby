use std::sync::Arc;
use std::time::Duration;

use gobby_ai::AiState;
use gobby_ai::config::{DecisionKind, DecisionRoute};
use gobby_ai::decisions::{evaluate_tool_with_timeout, validate_tool_questions};
use gobby_core::mcp::{ToolContext, ToolDefinition, ToolError, ToolFamily, ToolServer};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Map, Value, json};

#[derive(Deserialize, JsonSchema)]
struct EvaluateArgs {
    state: Map<String, Value>,
    questions: Map<String, Value>,
    // Validate here so invalid values receive the decisions failure envelope.
    timeout_seconds: Option<Value>,
}

/// The decision tools for explicit registration by their owning activation.
pub struct DecisionsFamily(Arc<AiState>);

impl DecisionsFamily {
    pub const SERVER: &str = "gobby-decisions";
    pub const EVALUATE: &str = "evaluate";

    pub fn new(ai: Arc<AiState>) -> Self {
        Self(ai)
    }
}

impl ToolFamily for DecisionsFamily {
    fn server(&self) -> ToolServer {
        let ai = Arc::clone(&self.0);
        let evaluate = ToolDefinition::new(
            Self::EVALUATE,
            "Answer decision questions through the configured decision service",
            move |_: ToolContext, args: EvaluateArgs| {
                let ai = Arc::clone(&ai);
                async move { Ok::<Value, ToolError>(evaluate_request(&ai, args).await) }
            },
        )
        .read_only(true)
        // A call is paid egress and can upload a file the caller names, so no other tool may
        // make it.
        .nested_callable(false);
        ToolServer::new(
            Self::SERVER,
            "Decision classifier over the configured decision wire",
            vec![evaluate],
        )
    }
}

async fn evaluate_request(ai: &AiState, args: EvaluateArgs) -> Value {
    let timeout = match args.timeout_seconds.as_ref().map(parse_timeout).transpose() {
        Ok(timeout) => timeout,
        Err(detail) => return request_failure("invalid_request", detail),
    };
    if !(1..=64).contains(&args.questions.len()) {
        return request_failure("invalid_request", "questions must hold 1 to 64 entries");
    }
    if let Err(detail) = validate_tool_questions(&args.questions) {
        return request_failure("invalid_request", detail);
    }
    if ai.config().is_none_or(|config| {
        DecisionKind::ALL.iter().all(|&kind| {
            matches!(
                config.decision_route(kind),
                DecisionRoute::Unavailable { .. }
            )
        })
    }) {
        return request_failure(
            "unconfigured",
            "no decisions endpoint is configured for any type",
        );
    }
    let questions: Vec<_> = args.questions.into_iter().collect();
    evaluate_tool_with_timeout(ai, &Value::Object(args.state), &questions, timeout).await
}

fn parse_timeout(value: &Value) -> Result<Duration, &'static str> {
    let seconds = value.as_f64().ok_or("timeout_seconds must be a number")?;
    if !seconds.is_finite() || seconds <= 0.0 {
        return Err("timeout_seconds must be finite and above 0");
    }
    // A positive value above Duration's range cannot tighten an endpoint budget.
    Ok(Duration::try_from_secs_f64(seconds).unwrap_or(Duration::MAX))
}

fn request_failure(reason: &str, detail: &str) -> Value {
    json!({
        "success": false,
        "reason": reason,
        "detail": detail,
        "error": format!("{reason}: {detail}"),
    })
}
