//! The local LLM: readiness of the embedding provider, the startup check and one-shot text
//! generation (`POST /api/llm/generate`).

mod adapters;
pub(crate) mod candidates;
pub mod chat;
mod cli_runner;
pub(crate) mod embed;
pub(crate) mod embed_cache;
pub(crate) mod embed_transport;
mod endpoint;
pub mod endpoint_chat;
pub mod endpoint_prepare;
pub mod generate;
pub mod generation;
pub(crate) mod images;
pub mod readiness;
pub mod startup;
pub mod status;
pub mod tool_chat;
pub mod tool_lease;
pub mod tools;

pub use candidates::{
    ChatCandidate, FeatureRoutingError, chat_candidates, validate_feature_routing,
};
pub(crate) use endpoint::vllm_origin;
pub use generate::generation_router;
pub use generation::{
    CapabilityUnavailable, GenerationError, TextGenerationRequest, TextGenerationResult,
    TextGenerationService,
};
