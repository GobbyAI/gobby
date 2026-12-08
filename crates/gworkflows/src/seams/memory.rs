//! Ordered checkout replies for offline replay and tests.

use super::{CheckoutReadCode, NodeCheckoutBackend, NodeReadError, NodeReply, NodeRequest};
use std::collections::VecDeque;
use uuid::Uuid;

#[derive(Debug)]
pub struct ScriptedRead {
    pub machine_id: Uuid,
    pub request: NodeRequest,
    pub reply: Result<NodeReply, NodeReadError>,
}

#[derive(Debug, Default)]
pub struct ScriptedCheckout {
    remaining: VecDeque<ScriptedRead>,
    unexpected: Vec<(Uuid, NodeRequest)>,
}

impl ScriptedCheckout {
    pub fn new(reads: impl IntoIterator<Item = ScriptedRead>) -> Self {
        Self {
            remaining: reads.into_iter().collect(),
            unexpected: Vec::new(),
        }
    }

    pub fn is_complete(&self) -> bool {
        self.remaining.is_empty() && self.unexpected.is_empty()
    }
}

impl NodeCheckoutBackend for ScriptedCheckout {
    fn read(&mut self, machine_id: Uuid, request: NodeRequest) -> Result<NodeReply, NodeReadError> {
        if self
            .remaining
            .front()
            .is_some_and(|next| next.machine_id == machine_id && next.request == request)
            && let Some(next) = self.remaining.pop_front()
        {
            return next.reply;
        }
        self.unexpected.push((machine_id, request));
        Err(NodeReadError::Command(CheckoutReadCode::InvalidPayload))
    }
}
