//! Transcript frames sent over the authenticated hub-to-node channel.
//!
//! Command payloads name the recorded transcript. The connection supplies the
//! machine identity, and hub-owned row identities stay out of page results.

use gobby_sessions::message_search::SEARCH_GROUP_BUDGET;
use gobby_sessions::transcripts::message_stats::MessageStats;
use gobby_sessions::transcripts::observations::TranscriptObservation;
use gobby_sessions::transcripts::search::SearchMatch;
use gobby_sessions::transcripts::window::{WindowOrder, WindowResult};
use serde::de::{self, Deserializer};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{Map, Value};
use uuid::Uuid;

use super::{CommandTag, positive_u64};

literal_string!(ReadName, "transcript.read");
literal_string!(WindowName, "transcript.window");
literal_string!(SearchName, "transcript.search");
literal_string!(StatusName, "transcript.status");
literal_string!(RestoreName, "transcript.restore");
literal_string!(CompactBoundaryName, "transcript.compact_boundary");
literal_string!(ProcessName, "transcript.process");
literal_string!(TranscriptOrigin, "transcript");

pub(crate) const PROCESS_TIMEOUT_LIMIT_MS: u64 = 30_000;

fn contract_version<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
    let value = u64::deserialize(deserializer)?;
    if value != super::CONTRACT_VERSION {
        return Err(de::Error::custom("v must equal CONTRACT_VERSION"));
    }
    Ok(value)
}

fn search_group_budget<'de, D: Deserializer<'de>>(deserializer: D) -> Result<usize, D::Error> {
    let value = usize::deserialize(deserializer)?;
    if !(1..=SEARCH_GROUP_BUDGET).contains(&value) {
        return Err(de::Error::custom(
            "group_budget is outside the search budget",
        ));
    }
    Ok(value)
}

fn process_timeout<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
    let value = positive_u64(deserializer)?;
    if value > PROCESS_TIMEOUT_LIMIT_MS {
        return Err(de::Error::custom(format_args!(
            "timeout_ms must be at most {PROCESS_TIMEOUT_LIMIT_MS}"
        )));
    }
    Ok(value)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TranscriptCommand<Name, Payload> {
    #[serde(rename = "type")]
    pub frame_type: CommandTag,
    #[serde(deserialize_with = "contract_version")]
    pub v: u64,
    pub request_id: Uuid,
    pub command: Name,
    pub payload: Payload,
}

// Keep the three locator fields flat so the concrete payload rejects every
// unknown field, including a caller-supplied machine identifier.
macro_rules! transcript_payload {
    ($name:ident { $($(#[$attribute:meta])* $field:ident: $kind:ty),* $(,)? }) => {
        #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(deny_unknown_fields)]
        pub struct $name {
            pub source: String,
            pub external_id: String,
            pub transcript_path: String,
            $($(#[$attribute])* pub $field: $kind,)*
        }
    };
}

transcript_payload!(TranscriptLocator {});
transcript_payload!(ReadPayload {
    offset: u64,
    length: u64,
});
transcript_payload!(WindowPayload {
    order: WindowOrder,
    offset: usize,
    limit: usize,
    #[serde(deserialize_with = "Option::deserialize")]
    max_span: Option<u64>,
});
transcript_payload!(SearchPayload {
    query: String,
    limit: usize,
    full_content: bool,
    group_start: usize,
    #[serde(deserialize_with = "search_group_budget")]
    group_budget: usize,
});
transcript_payload!(CompactBoundaryPayload {
    since: String,
    deadline: String,
});
transcript_payload!(ProcessPayload {
    offset: u64,
    #[serde(deserialize_with = "process_timeout")]
    timeout_ms: u64,
});

pub type ReadCommand = TranscriptCommand<ReadName, ReadPayload>;
pub type WindowCommand = TranscriptCommand<WindowName, WindowPayload>;
pub type SearchCommand = TranscriptCommand<SearchName, SearchPayload>;
pub type StatusCommand = TranscriptCommand<StatusName, TranscriptLocator>;
pub type RestoreCommand = TranscriptCommand<RestoreName, TranscriptLocator>;
pub type CompactBoundaryCommand = TranscriptCommand<CompactBoundaryName, CompactBoundaryPayload>;
pub type ProcessCommand = TranscriptCommand<ProcessName, ProcessPayload>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadResult {
    pub transcript_bytes_b64: String,
    pub next_offset: u64,
    pub eof: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TranscriptWindowResult {
    pub transcript_window: WindowResult,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SearchResult {
    pub transcript_matches: Vec<SearchMatch>,
    pub groups_scanned: usize,
    #[serde(deserialize_with = "Option::deserialize")]
    pub resume_group: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StatusResult {
    pub transcript_status: TranscriptStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TranscriptStatus {
    pub live_exists: bool,
    pub archive_exists: bool,
    pub raw_record_count: usize,
    pub parsed_message_count: usize,
    #[serde(deserialize_with = "Option::deserialize")]
    pub detected_source: Option<String>,
    pub parse_failed: bool,
    #[serde(deserialize_with = "Option::deserialize")]
    pub compressed_size: Option<u64>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub archive_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RestoreResult {
    pub restored_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompactBoundaryResult {
    pub compact_boundary: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProcessResult {
    pub transcript_page: TranscriptPage,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TranscriptPage {
    pub next_offset: u64,
    pub eof: bool,
    pub source_hash: String,
    pub message_stats: MessageStats,
    pub unmodeled_observations: Vec<TranscriptObservation>,
    pub token_events: Vec<TranscriptTokenEvent>,
}

/// A parsed event without a session or project ID. The hub supplies both IDs
/// from its selected row after it validates the reply and source snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TranscriptTokenEvent {
    #[serde(deserialize_with = "Option::deserialize")]
    pub message_id: Option<String>,
    pub source: String,
    pub origin: TranscriptOrigin,
    #[serde(deserialize_with = "Option::deserialize")]
    pub model: Option<String>,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_creation_tokens: i64,
    pub cache_read_tokens: i64,
    pub event_at: String,
    #[serde(deserialize_with = "Option::deserialize")]
    pub context_window: Option<i32>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub metadata: Option<Map<String, Value>>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub api_calls: Option<i32>,
}
