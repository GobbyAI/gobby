use serde_json::{Map, Value};

use super::FactReads;
use crate::engine::lifecycle::truthy;
use crate::engine::observers::Read;

#[derive(Debug, Default, PartialEq, Eq)]
#[cfg_attr(test, derive(serde::Deserialize))]
pub(in crate::engine) struct StopWaitFacts {
    #[cfg_attr(test, serde(rename = "_has_active_agent_wait"))]
    pub(super) has_active_agent_wait: bool,
    #[cfg_attr(test, serde(rename = "_has_active_coordination_wait"))]
    pub(super) has_active_coordination_wait: bool,
    #[cfg_attr(test, serde(rename = "_active_coordination_wait_count"))]
    pub(super) active_coordination_wait_count: Option<u64>,
    #[cfg_attr(test, serde(rename = "_has_durable_stop_wait"))]
    pub(in crate::engine) has_durable_stop_wait: bool,
}

impl StopWaitFacts {
    pub(in crate::engine) fn write_facts(&self, facts: &mut Map<String, Value>) {
        facts.insert(
            "_has_active_agent_wait".into(),
            self.has_active_agent_wait.into(),
        );
        facts.insert(
            "_has_active_coordination_wait".into(),
            self.has_active_coordination_wait.into(),
        );
        facts.insert(
            "_active_coordination_wait_count".into(),
            self.active_coordination_wait_count
                .map_or(Value::Null, Value::from),
        );
        facts.insert(
            "_has_durable_stop_wait".into(),
            self.has_durable_stop_wait.into(),
        );
    }
}

pub(in crate::engine) async fn stop_wait_facts(
    reads: &dyn FactReads,
    is_turn_end: bool,
    session_id: &str,
    variables: &Map<String, Value>,
) -> StopWaitFacts {
    if !is_turn_end {
        return StopWaitFacts::default();
    }

    let active_coordination_wait_count =
        match reads.active_coordination_wait_count(session_id).await {
            Read::Available(count) => Some(count),
            Read::Missing | Read::Unavailable => None,
        };
    let has_active_coordination_wait =
        active_coordination_wait_count.is_some_and(|count| count > 0);
    let has_active_agent_wait = matches!(
        reads.has_active_agent_wait(session_id).await,
        Read::Available(true)
    );

    let claimed_tasks = variables
        .get("claimed_tasks")
        .and_then(Value::as_object)
        .filter(|tasks| truthy(variables.get("task_claimed")) && !tasks.is_empty());
    let durable_task_wait = if let Some(claimed_tasks) = claimed_tasks {
        let task_ids: Vec<&str> = claimed_tasks.keys().map(String::as_str).collect();
        matches!(
            reads.all_tasks_have_durable_stop_wait(&task_ids).await,
            Read::Available(true)
        )
    } else {
        false
    };

    StopWaitFacts {
        has_active_agent_wait,
        has_active_coordination_wait,
        active_coordination_wait_count,
        has_durable_stop_wait: has_active_agent_wait
            || has_active_coordination_wait
            || durable_task_wait,
    }
}

#[cfg(test)]
#[path = "stop_wait_tests.rs"]
mod tests;
