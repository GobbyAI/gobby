use serde_json::{Map, Value};

use super::FactReads;

#[derive(Debug, Default, PartialEq, Eq)]
#[cfg_attr(test, derive(serde::Deserialize))]
pub(super) struct StopWaitFacts {
    #[cfg_attr(test, serde(rename = "_has_active_agent_wait"))]
    pub(super) has_active_agent_wait: bool,
    #[cfg_attr(test, serde(rename = "_has_active_coordination_wait"))]
    pub(super) has_active_coordination_wait: bool,
    #[cfg_attr(test, serde(rename = "_active_coordination_wait_count"))]
    pub(super) active_coordination_wait_count: Option<u64>,
    #[cfg_attr(test, serde(rename = "_has_durable_stop_wait"))]
    pub(super) has_durable_stop_wait: bool,
}

pub(super) async fn stop_wait_facts(
    _reads: &dyn FactReads,
    _is_turn_end: bool,
    _session_id: &str,
    _variables: &Map<String, Value>,
) -> StopWaitFacts {
    StopWaitFacts::default()
}

#[cfg(test)]
#[path = "stop_wait_tests.rs"]
mod tests;
