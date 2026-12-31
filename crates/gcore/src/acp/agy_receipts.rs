use std::sync::Arc;

use serde_json::Value;

use super::{PreToolCallback, PreToolDecision};

/// Records hook arrivals for an AGY ACP launch.
#[derive(Default)]
pub struct AgyReceipts {
    _private: (),
}

impl AgyReceipts {
    pub fn register(&self, _receipt: &Value) -> bool {
        false
    }

    pub fn permission_callback(self: &Arc<Self>, _policy: PreToolCallback) -> PreToolCallback {
        Arc::new(|_| Box::pin(async { Ok(Some(PreToolDecision::Deny { reason: None })) }))
    }
}
