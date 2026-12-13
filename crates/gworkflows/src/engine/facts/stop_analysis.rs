use serde_json::{Map, Value};
use time::OffsetDateTime;

use super::FactReads;

pub(super) enum StopAnalysis {
    Cached {
        shirk: bool,
        shirk_confirmed: bool,
        terminal_validation_failures: Vec<String>,
    },
    Fresh {
        cache_key: String,
        shirk: bool,
        shirk_confirmed: bool,
        needs_terminal_evidence: bool,
    },
}

pub(super) async fn analyze_stop(
    _reads: &dyn FactReads,
    _session_id: &str,
    _event_data: &Value,
    _variables: &Map<String, Value>,
    _boot_at: OffsetDateTime,
) -> StopAnalysis {
    StopAnalysis::Fresh {
        cache_key: String::new(),
        shirk: false,
        shirk_confirmed: false,
        needs_terminal_evidence: true,
    }
}

#[cfg(test)]
#[path = "stop_analysis_tests.rs"]
mod tests;
