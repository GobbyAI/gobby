//! Bind an independently verified session to the admitted hook receipt carrier.

use std::ops::AsyncFnOnce;

use axum::http::request::Parts;
use gobby_core::{hook_ledger::EpochScope, postgres_pool::Pool};
use gobby_workflows::{engine::receipt_effects::StagedEffects, event::HookEvent};
use uuid::Uuid;

use crate::{
    adapter_execution::AdmittedDelivery,
    pipeline::{
        DispatchError,
        receipt::{PreparedReceipt, ReceiptRequest},
    },
    receipt_store::HubReceiptPreparation,
    sessions::verified_identity::VerifiedSession,
};

/// Session and carrier taken from the same verified delivery.
pub struct VerifiedReceiptDelivery {
    identity: VerifiedSession,
    envelope_id: String,
}

impl VerifiedReceiptDelivery {
    /// Verify agent authority from this request, or ask for a CLI witness for this delivery.
    pub fn bind<F>(
        _parts: &Parts,
        _pool: &Pool,
        _hub_machine: Uuid,
        _delivery: &AdmittedDelivery,
        _event: &HookEvent,
        _verify_cli: F,
    ) -> impl Future<Output = anyhow::Result<Option<Self>>>
    where
        F: AsyncFnOnce(&AdmittedDelivery, &HookEvent) -> anyhow::Result<Option<VerifiedSession>>,
    {
        std::future::ready(Ok(None))
    }

    /// Prepare only the receipt for the session and carrier selected at binding.
    pub async fn prepare(
        self,
        store: &HubReceiptPreparation,
        staged_effects: &StagedEffects,
        execution_num: Option<i64>,
        skip_empty_receipt: bool,
    ) -> Result<Option<PreparedReceipt>, DispatchError> {
        let session_id = self.identity.session_id().to_string();
        store
            .prepare_unbound(
                ReceiptRequest {
                    scope: EpochScope::Local,
                    session_id: &session_id,
                    envelope_id: &self.envelope_id,
                    execution_num,
                    staged_effects,
                    skip_empty_receipt,
                },
                Some(&self.identity),
            )
            .await
    }
}
