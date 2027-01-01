use std::sync::{Arc, OnceLock};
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

/// The AI state the tool answers from. Serve fills it after it composes the registry.
pub(crate) type AiSlot = Arc<OnceLock<Arc<AiState>>>;

/// The decision tools. A call before the slot is filled answers as an unconfigured service.
pub struct DecisionsFamily(AiSlot);

impl DecisionsFamily {
    pub const SERVER: &str = "gobby-decisions";
    pub const EVALUATE: &str = "evaluate";

    pub fn new(ai: Arc<AiState>) -> Self {
        Self(Arc::new(OnceLock::from(ai)))
    }

    pub(crate) fn with_slot(ai: AiSlot) -> Self {
        Self(ai)
    }
}

/// Python's `evaluate` schema. The tool publishes it, and the handler answers the values it
/// forbids with the decisions failure envelope.
fn evaluate_schema() -> Value {
    let text = json!({"type": "string", "minLength": 1});
    let question = |kind: &str, field: Option<(&str, Value)>| {
        let mut properties = json!({"type": {"const": kind}, "instructions": text});
        let mut required = vec!["type", "instructions"];
        if let Some((name, schema)) = field {
            properties[name] = schema;
            required.push(name);
        }
        json!({
            "type": "object",
            "properties": properties,
            "required": required,
            "additionalProperties": false,
        })
    };
    let criteria = json!({
        "type": "object",
        "minProperties": 2,
        "maxProperties": 255,
        "additionalProperties": text,
    });
    let levels = json!({"type": "array", "minItems": 2, "maxItems": 10, "items": text});
    json!({
        "type": "object",
        "properties": {
            "state": {"type": "object"},
            "questions": {
                "type": "object",
                "minProperties": 1,
                "maxProperties": 64,
                "propertyNames": {"pattern": "^[A-Za-z0-9_.-]{1,100}$"},
                "additionalProperties": {
                    "oneOf": [
                        question("choice", Some(("criteria", criteria))),
                        question("noul", None),
                        question("score", Some(("levels", levels))),
                        question("box", Some(("image_path", text.clone()))),
                    ],
                },
            },
            "timeout_seconds": {"type": "number", "exclusiveMinimum": 0},
        },
        "required": ["state", "questions"],
        "additionalProperties": false,
    })
}

impl ToolFamily for DecisionsFamily {
    fn server(&self) -> ToolServer {
        let ai = Arc::clone(&self.0);
        let evaluate = ToolDefinition::new(
            Self::EVALUATE,
            "Answer decision questions through the configured decision service. Each question runs on \
             the endpoint configured for its type: choice, noul, score, or box.",
            move |_: ToolContext, args: EvaluateArgs| {
                let ai = Arc::clone(&ai);
                async move {
                    let ai = ai.get().map(Arc::as_ref);
                    Ok::<Value, ToolError>(evaluate_request(ai, args).await)
                }
            },
        )
        .publishing(evaluate_schema())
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

async fn evaluate_request(ai: Option<&AiState>, args: EvaluateArgs) -> Value {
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
    let configured = |ai: &&AiState| {
        ai.config().is_some_and(|config| {
            DecisionKind::ALL.iter().any(|&kind| {
                !matches!(
                    config.decision_route(kind),
                    DecisionRoute::Unavailable { .. }
                )
            })
        })
    };
    let Some(ai) = ai.filter(configured) else {
        return request_failure(
            "unconfigured",
            "no decisions endpoint is configured for any type",
        );
    };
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
