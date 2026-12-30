//! Admitted delivery receipt preparation; storage and adapter filtering are owner ports.

use gobby_core::{hook_ledger::EpochScope, route_family::BoxFut};
use gobby_sessions::hook_rows::HookMutationScope;
use gobby_workflows::engine::receipt_effects::StagedEffects;
use uuid::Uuid;

use super::DispatchError;

/// A live AGY delivery either begins a user turn or requests one continuation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AgyTurnBudget {
    Start,
    Continue,
}

/// Caller-admitted session and delivery facts, never raw provider authority.
#[derive(Clone, Copy)]
pub struct ReceiptRequest<'a> {
    pub scope: EpochScope,
    pub session_id: &'a str,
    /// The delivery ID: the envelope key, or `live-<id>` for a live delivery.
    pub envelope_id: &'a str,
    pub agy_turn_budget: Option<AgyTurnBudget>,
    pub staged_effects: &'a StagedEffects,
    pub skip_empty_receipt: bool,
    /// The mark of the start this delivery finished, removed with the receipt that carries it.
    pub finished_start: Option<&'a str>,
}

/// Durable identity and optional budget count returned by the receipt owner.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PreparedReceipt {
    pub receipt_id: String,
    pub original_envelope_id: String,
    pub delivery_generation: u64,
    pub force_continue_count: Option<u32>,
}

/// One preparation per admitted delivery. The owner carries forward earlier
/// staged effects, applies the skip rule, and prepares the receipt and budget
/// count in one transaction. `Ok(None)` means no receipt is needed.
pub trait ReceiptPreparation: Send + Sync {
    fn prepare<'a>(
        &'a self,
        request: ReceiptRequest<'a>,
    ) -> BoxFut<'a, Result<Option<PreparedReceipt>, DispatchError>>;

    /// Prepare a detached receipt while the admitted session still owns its original scope.
    fn prepare_replay<'a>(
        &'a self,
        _request: ReceiptRequest<'a>,
        _binding: (Uuid, HookMutationScope),
    ) -> BoxFut<'a, Result<Option<PreparedReceipt>, DispatchError>> {
        Box::pin(async { Err(DispatchError::SeamUnavailable) })
    }

    /// Stage mailbox effects under live, checked session ownership. The flag says
    /// whether the response can expose the candidate mailbox context.
    fn prepare_mailbox<'a>(
        &'a self,
        _request: ReceiptRequest<'a>,
        _binding: (Uuid, HookMutationScope),
        _open: &'a (dyn Fn() -> bool + Send + Sync),
    ) -> BoxFut<'a, Result<(Option<PreparedReceipt>, bool), DispatchError>> {
        Box::pin(async { Ok((None, false)) })
    }
}

/// Dormant binding. The delivery remains usable without a durable receipt.
pub struct UnboundReceiptPreparation;

impl ReceiptPreparation for UnboundReceiptPreparation {
    fn prepare<'a>(
        &'a self,
        _request: ReceiptRequest<'a>,
    ) -> BoxFut<'a, Result<Option<PreparedReceipt>, DispatchError>> {
        Box::pin(async { Err(DispatchError::SeamUnavailable) })
    }
}

/// Prepare receipt identity and count for the caller's adapter filtering.
/// Absent admission or preparation failure yields no receipt and no count.
pub fn prepare_delivery_receipt<'a>(
    port: &'a dyn ReceiptPreparation,
    request: Option<ReceiptRequest<'a>>,
) -> BoxFut<'a, Option<PreparedReceipt>> {
    Box::pin(async move {
        let request = request?;
        if request.session_id.is_empty() || request.envelope_id.is_empty() {
            return None;
        }
        match port.prepare(request).await {
            Ok(receipt) => receipt,
            Err(DispatchError::SeamUnavailable) => None,
            Err(_) => {
                tracing::warn!(
                    envelope_id = crate::log_identifier(request.envelope_id),
                    "Failed to prepare hook delivery receipt"
                );
                None
            }
        }
    })
}
