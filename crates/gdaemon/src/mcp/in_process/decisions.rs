use std::sync::Arc;

use gobby_ai::AiState;
use gobby_ai::config::{DecisionKind, DecisionRoute};
use gobby_ai::decisions::evaluate_tool;
use gobby_core::mcp::{ToolContext, ToolDefinition, ToolError, ToolFamily, ToolServer};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Map, Value, json};

#[derive(Deserialize, JsonSchema)]
struct EvaluateArgs {
    state: Map<String, Value>,
    questions: Map<String, Value>,
    #[serde(rename = "timeout_seconds")]
    _timeout_seconds: Option<Value>,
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
        .read_only(true);
        ToolServer::new(
            Self::SERVER,
            "Decision classifier over the configured decision wire",
            vec![evaluate],
        )
    }
}

async fn evaluate_request(ai: &AiState, args: EvaluateArgs) -> Value {
    let (reason, detail) = if !(1..=64).contains(&args.questions.len()) {
        ("invalid_request", "questions must hold 1 to 64 entries")
    } else if ai.config().is_none_or(|config| {
        DecisionKind::ALL.iter().all(|&kind| {
            matches!(
                config.decision_route(kind),
                DecisionRoute::Unavailable { .. }
            )
        })
    }) {
        (
            "unconfigured",
            "no decisions endpoint is configured for any type",
        )
    } else {
        let questions: Vec<_> = args.questions.into_iter().collect();
        return evaluate_tool(ai, &Value::Object(args.state), &questions).await;
    };
    json!({
        "success": false,
        "reason": reason,
        "detail": detail,
        "error": format!("{reason}: {detail}"),
    })
}
