//! The dormant HTTP boundary for native tool chat.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use axum::Router;
use axum::http::StatusCode;
use axum::routing::post;
use gobby_core::admission::grant::RuntimeGrantCaller;
use gobby_core::ai::generation::tool_loop::ToolLoopLimits;
use gobby_core::ai::generation::transport::ToolPolicy;
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value};
use uuid::Uuid;

use super::GenerationError;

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

/// Build the route without mounting it in the daemon.
pub fn chat_router(_service: Arc<dyn ChatService>) -> Router {
    Router::new().route(
        "/api/llm/chat/completions",
        post(|| async { StatusCode::NOT_IMPLEMENTED }),
    )
}
