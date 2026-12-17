use std::{future::Future, time::Duration};

use serde_json::Value;

/// Input to the dream planning model. The activation owner binds the model.
pub struct DreamPlannerRequest {
    pub prompt: String,
    pub schema: Value,
    pub profile: &'static str,
    pub max_tokens: Option<u32>,
    pub deadline: Duration,
}

/// Dream's model boundary, supplied by the caller.
pub trait DreamPlanner: Sync {
    fn generate(
        &self,
        request: DreamPlannerRequest,
    ) -> impl Future<Output = Result<Value, String>> + Send;
}
