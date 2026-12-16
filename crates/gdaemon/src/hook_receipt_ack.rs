//! Dormant owner binding for startup inbox receipt acknowledgments.

use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use uuid::Uuid;

/// The durable outcome of a machine-scoped delivery receipt acknowledgment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReceiptAckOutcome {
    /// The effects committed now or had already committed at this generation.
    Committed { carrying_envelope_ids: Vec<String> },
    /// A completed authoritative lookup found a definitively stale receipt.
    Stale,
    /// A completed authoritative lookup found no receipt at this ID.
    Absent,
    /// The receipt could not be classified as terminal.
    Unknown,
    /// The receipt or its effects fell outside the admitted scope.
    Refused,
    /// The lookup or write failed, including loss of the deployment fence.
    Failed,
}

/// Settles one claimed receipt for the trusted local hub machine.
pub trait ReceiptAck: Send + Sync {
    fn acknowledge<'a>(
        &'a self,
        hub_machine_id: Uuid,
        receipt_id: Uuid,
        delivery_generation: i32,
        ack_envelope_id: &'a str,
    ) -> BoxFut<'a, ReceiptAckOutcome>;
}

/// The dormant hub implementation of receipt acknowledgment.
pub struct HubReceiptAck;

impl HubReceiptAck {
    pub fn new(_pool: &Pool) -> Self {
        Self
    }
}

impl ReceiptAck for HubReceiptAck {
    fn acknowledge<'a>(
        &'a self,
        _hub_machine_id: Uuid,
        _receipt_id: Uuid,
        _delivery_generation: i32,
        _ack_envelope_id: &'a str,
    ) -> BoxFut<'a, ReceiptAckOutcome> {
        Box::pin(async { ReceiptAckOutcome::Failed })
    }
}
