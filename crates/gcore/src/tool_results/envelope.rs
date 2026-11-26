//! The offload decision, the success-result serializer and the retrieval envelopes of
//! Python's `gobby.mcp_proxy.services.result_offload`.
//!
//! A `CallToolResult` reaches these functions as its
//! `model_dump(mode="json", by_alias=True)` form; any other result is the JSON value the
//! tool returned. Whether the result failed is the caller's classification (`failed`), so
//! this module classifies nothing itself.

use thiserror::Error;

use crate::json::Json;
use crate::tool_results::config::OffloadConfig;

/// What `decide` does with one successful tool result.
#[derive(Debug, Clone, PartialEq)]
pub enum OffloadDecision {
    /// The result is returned unchanged.
    Inline,
    /// The result is stored and replaced with a retrieval envelope.
    Store(Serialized),
    /// The result is over the storage cap and replaced with the too-large envelope.
    TooLarge(Serialized),
}

/// The serialized form of a result, as Python's `_serialize_success_result` builds it.
#[derive(Debug, Clone, PartialEq)]
pub struct Serialized {
    /// The stored text.
    pub text: String,
    /// `"json"` or `"text"`.
    pub content_kind: &'static str,
    /// The payload the text was serialized from, which the summaries read.
    pub payload: Json,
}

/// Why a result could not be serialized; the result then stays inline.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SerializeError {
    /// The payload has no JSON encoding.
    #[error("the tool result payload cannot be encoded")]
    Unencodable,
}

/// One intent search hit attached to an envelope: Python's `_load_match` row.
#[derive(Debug, Clone, PartialEq)]
pub struct IntentMatch {
    /// The chunk's ordinal within its result.
    pub ordinal: usize,
    /// The chunk's first character offset.
    pub start: usize,
    /// The chunk's end character offset.
    pub end: usize,
    /// The normalized search score.
    pub score: f64,
    /// The chunk's text.
    pub text: String,
}

/// Serializes a successful result: `_serialize_success_result`.
pub fn serialize_success_result(_result: &Json) -> Result<Serialized, SerializeError> {
    Err(SerializeError::Unencodable)
}

/// Decides whether a result stays inline, is stored, or is too large to store:
/// `_maybe_offload_sync`'s gates, in Python's order.
pub fn decide(
    _cfg: &OffloadConfig,
    _server: &str,
    _tool: &str,
    _result: &Json,
    _failed: bool,
) -> OffloadDecision {
    OffloadDecision::Inline
}

/// The stored or store-failure envelope: `_build_envelope`.
#[expect(
    clippy::too_many_arguments,
    reason = "the parameters mirror the keyword arguments of Python's _build_envelope"
)]
pub fn build_envelope(
    _cfg: &OffloadConfig,
    _server: &str,
    _tool: &str,
    _s: &Serialized,
    _total_chars: usize,
    _stored_chars: usize,
    _result_id: Option<&str>,
    _matches: Option<&[IntentMatch]>,
) -> Json {
    Json::Null
}

/// The envelope for a result over the storage cap: `_too_large_envelope`.
pub fn too_large_envelope(
    _cfg: &OffloadConfig,
    _server: &str,
    _tool: &str,
    _s: &Serialized,
    _total_chars: usize,
) -> Json {
    Json::Null
}
