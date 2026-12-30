//! Bind an independently verified session to the admitted hook receipt carrier.

use std::ops::AsyncFnOnce;

use axum::http::request::Parts;
use gobby_core::{
    admission::{self, Admission, Caller},
    hook_ledger::EpochScope,
    postgres_pool::Pool,
};
use gobby_workflows::{
    engine::receipt_effects::StagedEffects,
    event::{HookEvent, SessionSource},
};
use serde_json::Value;
use uuid::Uuid;

use crate::{
    adapter_execution::AdmittedDelivery,
    adapters::{acp, agy, droid},
    pipeline::{
        DispatchError,
        receipt::{AgyTurnBudget, PreparedReceipt, ReceiptRequest},
    },
    receipt_store::HubReceiptPreparation,
    sessions::verified_identity::{VerifiedSession, Witness},
};

/// Session and carrier taken from the same verified delivery.
pub struct VerifiedReceiptDelivery {
    identity: VerifiedSession,
    envelope_id: String,
}

impl VerifiedReceiptDelivery {
    /// Verify agent authority from this request, or ask for a CLI witness for this delivery.
    /// The CLI producer must prove the peer and mint its witness from the given delivery
    /// and translated event before returning it.
    pub async fn bind<F>(
        parts: &Parts,
        pool: &Pool,
        hub_machine: Uuid,
        delivery: &AdmittedDelivery,
        event: &HookEvent,
        verify_cli: F,
    ) -> anyhow::Result<Option<Self>>
    where
        F: AsyncFnOnce(&AdmittedDelivery, &HookEvent) -> anyhow::Result<Option<VerifiedSession>>,
    {
        if delivery.scope != EpochScope::Local {
            return Ok(None);
        }

        let admitted = delivery.adapter_delivery();
        let Some(source) = SessionSource::from_wire(admitted.source) else {
            return Ok(None);
        };
        let Some(external_id) = receipt_external_id(source, &admitted.input_data) else {
            return Ok(None);
        };
        if event.source != source || event.session_id != external_id {
            return Ok(None);
        }

        // The adapter view sets this field from admitted spool or live metadata and
        // removes it when neither exists. Raw payload values cannot become a carrier.
        let Some(envelope_id) = admitted
            .input_data
            .get("source_event_id")
            .and_then(Value::as_str)
            .map(str::to_owned)
        else {
            return Ok(None);
        };

        let (expected_witness, identity) =
            match (delivery.verified_agent.as_ref(), admission::of(parts)) {
                (Some(admitted), Admission::Admitted(Caller::Agent(current)))
                    if admitted == current =>
                {
                    let identity = VerifiedSession::from_agent_token(
                        parts,
                        pool,
                        hub_machine,
                        source,
                        &external_id,
                    )
                    .await?;
                    (Witness::AgentToken, identity)
                }
                (Some(_), _) | (None, Admission::Admitted(Caller::Agent(_))) => return Ok(None),
                (None, _) => (Witness::CliClaim, verify_cli(delivery, event).await?),
            };

        Ok(identity
            .filter(|identity| {
                identity.witness() == expected_witness
                    && identity.hub_machine() == hub_machine
                    && identity.source() == source
                    && identity.external_id() == external_id
            })
            .map(|identity| Self {
                identity,
                envelope_id,
            }))
    }

    /// Prepare only the receipt for the session and carrier selected at binding.
    pub async fn prepare(
        self,
        store: &HubReceiptPreparation,
        staged_effects: &StagedEffects,
        agy_turn_budget: Option<AgyTurnBudget>,
        skip_empty_receipt: bool,
    ) -> Result<Option<PreparedReceipt>, DispatchError> {
        let session_id = self.identity.session_id().to_string();
        store
            .prepare_unbound(
                ReceiptRequest {
                    scope: EpochScope::Local,
                    session_id: &session_id,
                    envelope_id: &self.envelope_id,
                    agy_turn_budget,
                    staged_effects,
                    skip_empty_receipt,
                    finished_start: None,
                },
                Some(&self.identity),
            )
            .await
    }
}

/// Use the same provider session extraction as the hook adapters.
fn receipt_external_id(source: SessionSource, input: &Value) -> Option<String> {
    match source {
        SessionSource::Claude | SessionSource::Codex => input
            .get("session_id")
            .and_then(Value::as_str)
            .map(str::to_owned),
        SessionSource::Droid => droid::session_external_id(input.as_object()?),
        SessionSource::Grok => acp::session_external_id(input.as_object()?),
        SessionSource::Agy => agy::session_external_id(input),
        SessionSource::Git | SessionSource::Pipeline | SessionSource::Unknown => None,
    }
    .filter(|id| !id.is_empty())
}
