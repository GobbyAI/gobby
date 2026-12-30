//! Bounds for native tool discovery. The native route requires registry admission of both keys.

use std::num::NonZeroU32;
use std::time::Duration;

use serde_json::Value;

pub const VECTOR_PAGE_SIZE: &str = "mcp_discovery.vector_page_size";
pub const DEFAULT_VECTOR_PAGE_SIZE: u32 = 100;
pub const FAILURE_SUGGESTION_TIMEOUT_MS: &str = "mcp_discovery.failure_suggestion_timeout_ms";
pub const DEFAULT_FAILURE_SUGGESTION_TIMEOUT_MS: u32 = 5000;

/// Resolve the number of upstream vector results to request per page.
pub fn vector_page_size(value: Option<&Value>) -> usize {
    positive_u32(value).map_or(DEFAULT_VECTOR_PAGE_SIZE, NonZeroU32::get) as usize
}

/// Resolve the maximum time allowed for a failure suggestion.
pub fn failure_suggestion_timeout(value: Option<&Value>) -> Duration {
    let millis = positive_u32(value).map_or(DEFAULT_FAILURE_SUGGESTION_TIMEOUT_MS, NonZeroU32::get);
    Duration::from_millis(u64::from(millis))
}

fn positive_u32(value: Option<&Value>) -> Option<NonZeroU32> {
    NonZeroU32::new(u32::try_from(value?.as_u64()?).ok()?)
}
