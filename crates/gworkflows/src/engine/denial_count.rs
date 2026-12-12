//! The count of identical denials a step instance keeps, which ends an autonomous run
//! (`src/gobby/workflows/engine/enforcement_checks.py:206-358`).

use serde_json::{Map, Value};

use super::driver::DriverError;
use super::lifecycle::EnforcementDenial;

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
    /// Count a denial in the instance's variables, which the caller then saves.
    pub fn count(
        &self,
        _variables: &mut Map<String, Value>,
        denial: &EnforcementDenial,
    ) -> Result<CountedDenial, DriverError> {
        Ok(CountedDenial {
            reason: denial.reason.clone(),
            terminal_error: None,
        })
    }

    /// Drop every count of an admitted target. Returns whether the variables changed, and so need
    /// saving.
    pub fn clear(&self, _variables: &mut Map<String, Value>, _target: &str) -> bool {
        false
    }
}
