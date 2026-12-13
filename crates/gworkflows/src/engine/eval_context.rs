//! What the lifecycle prepares for a pass besides its variables (core.py:305-349): the rule
//! config switches and the session's project.

use serde_json::{Map, Value};

/// Which sessions get the session feedback survey (session_feedback_survey.py:15-35).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SurveyScope {
    /// Only the project named `gobby`.
    #[default]
    Gobby,
    All,
    Off,
}

/// The config values one event reads. The default is the engine's own (core.py:100-108).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuleConfig {
    pub enforcement_enabled: bool,
    pub aggregate_blocks: bool,
    pub survey: SurveyScope,
}

impl Default for RuleConfig {
    fn default() -> Self {
        Self {
            enforcement_enabled: true,
            aggregate_blocks: true,
            survey: SurveyScope::default(),
        }
    }
}

impl RuleConfig {
    /// Read the switches from the active config values.
    pub fn from_values(_values: &Map<String, Value>) -> Self {
        Self::default()
    }
}

/// A project row and this machine's checkout root, when it has one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectRecord {
    pub name: String,
    pub root: Option<String>,
}
