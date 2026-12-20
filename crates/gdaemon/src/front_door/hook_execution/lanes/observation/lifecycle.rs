//! The native web-chat lifecycle port: each web-chat lifecycle moment the chat runtime owns runs
//! as one hook through the door's own bound pass, under the runtime's trusted session identity.

use std::sync::Arc;
use std::time::Instant;

use gobby_chat::lifecycle::{
    LifecycleDecision, LifecycleError, LifecycleEvent, LifecycleFuture, LifecyclePass,
    LifecyclePort, LifecycleSession, PromptAcknowledgement, PromptDelivery,
};
use gobby_core::postgres_pool::Pool;
use gobby_ingress::adapter_execution::AdapterExecution;
use serde_json::{Map, Value};
use uuid::Uuid;

/// The door's lifecycle port for the web-chat runtime.
pub struct DoorLifecycle;

impl DoorLifecycle {
    /// A port over the door's bound `execution`, settling prompt deliveries in `pool` for the
    /// `hub` machine. RED stub: it keeps none of them.
    pub fn new(_execution: Arc<dyn AdapterExecution>, _pool: Arc<Pool>, _hub: Uuid) -> Self {
        Self
    }

    /// The settlement boundary: settles one receipt, which this port must have issued for that
    /// session, once by its (session, delivery) identity. `acknowledge_prompt` settles through
    /// it and clears the delivery only after it answers Ok. RED stub: nothing is settled.
    pub fn settle<'a>(
        &'a self,
        _acknowledgement: &'a PromptAcknowledgement,
        _deadline: Instant,
    ) -> LifecycleFuture<'a, Result<(), LifecycleError>> {
        Box::pin(async { Err(LifecycleError::Unavailable) })
    }
}

impl LifecyclePort for DoorLifecycle {
    /// RED stub: no pass runs and every event answers `NoDecision`.
    fn evaluate<'a>(
        &'a self,
        _session: &'a LifecycleSession,
        _event: LifecycleEvent,
        _data: Map<String, Value>,
        _deadline: Instant,
    ) -> LifecycleFuture<'a, LifecyclePass> {
        Box::pin(async {
            LifecyclePass {
                decision: LifecycleDecision::NoDecision,
                prompt_delivery: None,
            }
        })
    }

    /// RED stub: nothing is settled and the delivery stays pending.
    fn acknowledge_prompt<'a>(
        &'a self,
        _delivery: &'a mut PromptDelivery,
        _deadline: Instant,
    ) -> LifecycleFuture<'a, Result<(), LifecycleError>> {
        Box::pin(async { Err(LifecycleError::Unavailable) })
    }
}
