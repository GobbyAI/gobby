//! The two dormant AI route families. Each owns its prefixes, mounts no route and claims
//! no request, so the front door proxies every request under them to Python. AI-1B and AI-2
//! mount their rows when they bind admission.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::Router;
use axum::http::Method;
use axum::http::request::Parts;
use gobby_core::family::lifecycle::{Activation, FamilyMode, HookError, StopFailure, StopMode};
use gobby_core::route_family::{BoxFut, RouteFamily};

use crate::AiState;
use crate::llm::generate::generation_router;

/// The native AI family adapter for daemon composition.
pub struct AiFamily {
    state: Arc<AiState>,
    native: AtomicBool,
}

impl AiFamily {
    /// Bind the configured AI state and start with generation ownership disabled.
    pub fn new(state: Arc<AiState>) -> Self {
        Self {
            state,
            native: AtomicBool::new(false),
        }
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
        generation_router(Arc::clone(&self.state)).with_state(())
    }

    fn claims(&self, parts: &Parts) -> bool {
        self.native.load(Ordering::Acquire)
            && parts.method == Method::POST
            && parts.uri.path() == "/api/llm/generate"
    }

    fn activate<'a>(
        &'a self,
        activation: &'a mut Activation<'_>,
    ) -> BoxFut<'a, Result<(), HookError>> {
        Box::pin(async move {
            self.native
                .store(activation.mode() == FamilyMode::Native, Ordering::Release);
            Ok(())
        })
    }

    fn deactivate(&self, _mode: StopMode) -> BoxFut<'_, Result<(), StopFailure>> {
        Box::pin(async move {
            self.native.store(false, Ordering::Release);
            Ok(())
        })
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
