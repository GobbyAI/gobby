//! The two dormant AI route families. Each owns its prefixes, mounts no route and claims
//! no request, so the front door proxies every request under them to Python. AI-1B and AI-2
//! mount their rows when they bind admission.

use std::sync::Arc;

use axum::Router;
use axum::http::request::Parts;
use gobby_core::route_family::RouteFamily;

use crate::AiState;

/// The native AI family adapter for daemon composition.
pub struct AiFamily;

impl AiFamily {
    pub fn new(_state: Arc<AiState>) -> Self {
        Self
    }
}

impl<S: Clone + Send + Sync + 'static> RouteFamily<S> for AiFamily {
    fn name(&self) -> &'static str {
        AI.name
    }

    fn prefixes(&self) -> &'static [&'static str] {
        AI.prefixes
    }

    fn router(&self) -> Router<S> {
        Router::new()
    }

    fn claims(&self, _parts: &Parts) -> bool {
        false
    }
}

/// A route family that owns `prefixes` and serves nothing yet.
pub struct DormantFamily {
    name: &'static str,
    prefixes: &'static [&'static str],
}

impl DormantFamily {
    const fn new(name: &'static str, prefixes: &'static [&'static str]) -> Self {
        Self { name, prefixes }
    }
}

impl<S: Clone + Send + Sync + 'static> RouteFamily<S> for DormantFamily {
    fn name(&self) -> &'static str {
        self.name
    }

    fn prefixes(&self) -> &'static [&'static str] {
        self.prefixes
    }

    fn router(&self) -> Router<S> {
        Router::new()
    }

    fn claims(&self, _parts: &Parts) -> bool {
        false
    }
}

/// The `ai` family: the embeddings rows and the LLM rows.
pub static AI: DormantFamily = DormantFamily::new("ai", &["/api/llm", "/api/embeddings"]);

/// The `ai-embedding-switch` family. Its prefix is longer than `ai`'s `/api/embeddings`, so
/// it wins the switch rows.
pub static AI_EMBEDDING_SWITCH: DormantFamily =
    DormantFamily::new("ai-embedding-switch", &["/api/embeddings/switch"]);
