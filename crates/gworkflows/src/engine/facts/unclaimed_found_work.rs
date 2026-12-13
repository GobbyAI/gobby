use std::collections::BTreeSet;

use serde_json::Value;

use super::FactReads;

pub(super) async fn unclaimed_found_work(
    _reads: &dyn FactReads,
    _session_id: &str,
    _armed_at: &Value,
    _user_prompt: &str,
    _deferred: &BTreeSet<String>,
) -> Vec<String> {
    Vec::new()
}

#[cfg(test)]
#[path = "unclaimed_found_work_tests.rs"]
mod tests;
