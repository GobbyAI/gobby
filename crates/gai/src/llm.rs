//! The local LLM: readiness of the embedding provider, the startup check and one-shot text
//! generation (`POST /api/llm/generate`).

mod adapters;
mod candidates;
mod cli_runner;
mod endpoint;
pub mod generate;
pub mod generation;
mod images;
pub mod readiness;
pub mod startup;

pub use generate::generation_router;
pub use generation::{
    CapabilityUnavailable, GenerationError, TextGenerationRequest, TextGenerationResult,
    TextGenerationService,
};
