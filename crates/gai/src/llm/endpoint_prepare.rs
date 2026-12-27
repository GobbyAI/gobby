//! Makes a configured generation endpoint ready for a provider CLI that talks to it directly:
//! `ensure_local_model` and `refresh_local_model_context` (agents/local_model.py).

use std::fmt;

use crate::AiState;
use crate::local_context::LocalContextRoute;

pub const REMOVED: &str = "Model 'local' has been removed; replace it with 'endpoint:<name>'";
pub const SELECTOR: &str = "The generation endpoint selector is not valid";
pub const UNKNOWN: &str = "The generation endpoint is not configured";
pub const RESPONSES: &str = "Responses generation endpoints require provider='codex'";
pub const GENERIC_AUTO: &str = "model: auto requires an endpoint that lists its loaded models";
pub const ADDRESS: &str = "The generation endpoint's address is refused";
pub const CREDENTIAL: &str = "The generation endpoint's credential is unavailable";
pub const UNREACHABLE: &str = "The generation endpoint did not answer";
pub const REJECTED: &str = "The generation endpoint refused the request";
pub const CATALOGUE: &str = "The generation endpoint returned an invalid model catalogue";
pub const NOTHING_LOADED: &str = "model: auto requires a loaded model";
pub const NOT_ONE_SERVED: &str = "model: auto requires exactly one served vLLM model";
pub const NOT_SERVED: &str = "The generation endpoint does not serve the requested model";

/// Tells one configuration of an endpoint from another in this process. It covers the name, the
/// base URL and the key's binding, and is never written anywhere.
#[derive(Clone, PartialEq, Eq)]
pub struct EndpointIdentity(u64);

impl fmt::Debug for EndpointIdentity {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("EndpointIdentity")
    }
}

/// An endpoint whose model is available, as one configuration snapshot describes it.
#[derive(Clone)]
pub struct PreparedEndpoint {
    /// The model the server knows, never a selector and never `auto`.
    pub model: String,
    pub api_base: String,
    pub key: Option<String>,
    /// The observed local route, for a server on this machine.
    pub route: Option<LocalContextRoute>,
    pub identity: EndpointIdentity,
}

impl fmt::Debug for PreparedEndpoint {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PreparedEndpoint")
            .field("model", &self.model)
            .finish_non_exhaustive()
    }
}

/// Prepare what `model` selects. `None` when it is a plain model. An error is a fixed text that
/// names no address, key or provider answer.
pub async fn prepare(
    _state: &AiState,
    _model: &str,
) -> Result<Option<PreparedEndpoint>, &'static str> {
    Err("not implemented")
}

#[cfg(test)]
#[path = "endpoint_prepare/tests.rs"]
mod tests;
