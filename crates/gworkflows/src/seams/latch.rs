use super::checkout::NodeCheckoutBackend;
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckoutReadCode {
    InvalidPayload,
    NoProjectRoot,
    Outside,
    Truncated,
    NodeTimeout,
    NodeReplyLost,
    ChannelClosed,
    Other(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckoutReadUnavailable {
    pub code: CheckoutReadCode,
    pub machine_id: Uuid,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckoutReadError {
    NotNodeDelivery,
    Unavailable(CheckoutReadUnavailable),
}

pub(super) struct LatchedReads<'a, B: NodeCheckoutBackend> {
    pub(super) machine_id: Uuid,
    pub(super) _delivery_cwd: &'a str,
    pub(super) _backend: &'a mut B,
}

impl<'a, B: NodeCheckoutBackend> LatchedReads<'a, B> {
    pub(super) fn new(machine_id: Uuid, delivery_cwd: &'a str, backend: &'a mut B) -> Self {
        Self {
            machine_id,
            _delivery_cwd: delivery_cwd,
            _backend: backend,
        }
    }

    pub(super) fn unavailable(&self, code: CheckoutReadCode) -> CheckoutReadError {
        CheckoutReadError::Unavailable(CheckoutReadUnavailable {
            code,
            machine_id: self.machine_id,
        })
    }
}
