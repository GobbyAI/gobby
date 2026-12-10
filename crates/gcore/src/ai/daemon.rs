mod operations;
mod request;
mod response;
mod transport;
mod types;

#[cfg(test)]
mod tests;

pub use operations::{
    GenerationBudget, embed_via_daemon, generate_via_daemon, generate_via_daemon_with_candidates,
    generate_via_daemon_with_max_tokens, transcribe_via_daemon,
};
pub use request::{EMBEDDINGS_MAX_BODY_BYTES, embedding_request_body_len};
pub use types::{DaemonEmbeddingResult, DaemonTranscriptionOptions};

// Shared daemon HTTP/auth primitives reused by the generation-layer
// `daemon_agentic_chat` (tool loop) without duplicating token/url resolution.
pub use transport::grant_presentation_headers;
pub(crate) use transport::{daemon_client, daemon_url, read_api_key, with_grant_presentation};
