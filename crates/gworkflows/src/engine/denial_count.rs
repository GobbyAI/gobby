//! The count of identical denials a step instance keeps, which ends an autonomous run
//! (`src/gobby/workflows/engine/enforcement_checks.py:206-358`).

use gobby_core::json::{CANONICAL, Json, dumps};
use serde_json::{Map, Value, json};

use super::driver::DriverError;
use super::lifecycle::EnforcementDenial;

const COUNTS_VARIABLE: &str = "_enforcement_denial_counts";
const TERMINAL_COUNT: i64 = 3;

/// The active agent run whose denials are counted, and the step its instance is on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CountedRun {
    pub run_id: String,
    /// An interactive run outlives its denials.
    pub interactive: bool,
    pub instance_id: String,
    pub agent_name: String,
    pub step_name: String,
    /// When the instance entered the step, as Python's `isoformat()` writes it.
    pub step_entered_at: Option<String>,
    pub total_action_count: i64,
}

/// A counted denial.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CountedDenial {
    pub reason: String,
    /// The error the run fails with, once the denial ends it.
    pub terminal_error: Option<String>,
}

impl CountedRun {
    /// Count a denial in the instance's variables, which the caller then saves. An error changes
    /// nothing, and the caller must keep the call refused.
    pub fn count(
        &self,
        variables: &mut Map<String, Value>,
        denial: &EnforcementDenial,
    ) -> Result<CountedDenial, DriverError> {
        let rule = denial.record.rule;
        let target = &denial.record.target;
        let scope = self.scope();
        let mut counts = variables
            .get(COUNTS_VARIABLE)
            .filter(|state| state.get("scope") == Some(&scope))
            .and_then(|state| state.get("counts")?.as_object())
            .cloned()
            .unwrap_or_default();

        let mut key = scope.clone();
        key["rule"] = rule.into();
        key["target"] = target.as_str().into();
        let key = dumps(&Json::from(&key), CANONICAL).map_err(|_| DriverError::InputUnavailable)?;
        let count = counts
            .get(&key)
            .map_or(Some(0), Value::as_i64)
            .and_then(|count| count.checked_add(1))
            .ok_or(DriverError::InputUnavailable)?;
        counts.insert(key, count.into());

        variables.insert(
            COUNTS_VARIABLE.to_owned(),
            json!({"scope": scope, "counts": counts}),
        );

        if count < TERMINAL_COUNT || self.interactive {
            return Ok(CountedDenial {
                reason: denial.reason.clone(),
                terminal_error: None,
            });
        }
        Ok(CountedDenial {
            reason: format!(
                "{}\nThe third identical denial transitioned agent run {} to a terminal blocked \
                 state. The guarded step was not advanced.",
                denial.reason, self.run_id
            ),
            terminal_error: Some(format!(
                "Agent run blocked after 3 identical enforcement denials: workflow={}, step={}, \
                 rule={rule}, target={target}",
                self.agent_name, self.step_name
            )),
        })
    }

    /// Drop every count of an admitted target. Returns whether the variables changed, and so need
    /// saving.
    pub fn clear(&self, variables: &mut Map<String, Value>, target: &str) -> bool {
        let Some(state) = variables
            .get_mut(COUNTS_VARIABLE)
            .filter(|state| state.get("scope") == Some(&self.scope()))
        else {
            return false;
        };
        let Some(counts) = state.get_mut("counts").and_then(Value::as_object_mut) else {
            return false;
        };
        let before = counts.len();
        counts.retain(|key, _| !names_target(key, target));
        if counts.len() == before {
            return false;
        }
        if counts.is_empty() {
            variables.remove(COUNTS_VARIABLE);
        }
        true
    }

    /// The run, instance and step entry that a count belongs to.
    fn scope(&self) -> Value {
        let revision = self
            .step_entered_at
            .clone()
            .unwrap_or_else(|| format!("{}:{}", self.step_name, self.total_action_count));
        json!({
            "agent_run_id": self.run_id,
            "workflow_instance_id": self.instance_id,
            "step_revision": revision,
        })
    }
}

fn names_target(key: &str, target: &str) -> bool {
    serde_json::from_str::<Value>(key)
        .is_ok_and(|key| key.get("target").and_then(Value::as_str) == Some(target))
}
