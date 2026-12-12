//! Completion adapter for a pass's allow audit records.

use std::io;

use serde_json::json;

use super::driver::{DriverOutcome, RuleResult};

/// Offer each allow record to the writer and preserve the completed pass on write failure.
pub fn complete(
    outcome: DriverOutcome,
    timestamp: &str,
    mut write: impl FnMut(String) -> io::Result<()>,
) -> DriverOutcome {
    for record in &outcome.audit_records {
        if record.result != RuleResult::Allow {
            continue;
        }
        let line = json!({
            "event": record.event,
            "latency_ms": record.latency_ms,
            "result": record.result,
            "rule_name": record.rule_name,
            "session_id": record.session_id,
            "timestamp": timestamp,
        });
        // Audit delivery is best effort. A failed line cannot change the completed pass.
        let _ = write(line.to_string());
    }
    outcome
}
