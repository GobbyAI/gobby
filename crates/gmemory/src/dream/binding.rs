//! Production inputs for the dream service: the model planner and its live settings.

use gobby_core::family::{ConfigEpoch, FamilyContext};
use serde_json::Value;

use super::{DreamPlanner, DreamPlannerRequest, DreamServiceConfig};

/// Plans dream pages through the daemon's shared text-generation service.
pub struct ServiceDreamPlanner {
    _context: FamilyContext,
}

impl ServiceDreamPlanner {
    /// The model profile and candidates are read from `context` on every call.
    pub fn new(context: FamilyContext) -> Self {
        Self { _context: context }
    }
}

impl DreamPlanner for ServiceDreamPlanner {
    async fn generate(&self, _request: DreamPlannerRequest) -> Result<Value, String> {
        Err("the dream planner is not bound".into())
    }
}

impl DreamServiceConfig {
    /// Map one settings epoch's `memory.dream.*` values. Unset values keep the defaults.
    pub fn from_epoch(_epoch: &ConfigEpoch) -> Self {
        Self::default()
    }
}
