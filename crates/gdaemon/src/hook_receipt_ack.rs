//! Dormant owner binding for startup inbox receipt acknowledgments.

use gobby_core::postgres_pool::{Pool, Transaction};
use gobby_core::route_family::BoxFut;
use gobby_core::session_variables::SessionVariableMutation;
use gobby_ingress::maintenance::HOOK_RECEIPT_RETENTION;
use gobby_ingress::receipt_settlement::acknowledge_locked;
use std::sync::Arc;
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

/// The dormant hub implementation of receipt acknowledgment. It owns its pool, so the drain can
/// hold it for the daemon's lifetime.
pub struct HubReceiptAck {
    pool: Arc<Pool>,
}

impl HubReceiptAck {
    pub fn new(pool: Arc<Pool>) -> Self {
        Self { pool }
    }
}

impl ReceiptAck for HubReceiptAck {
    fn acknowledge<'a>(
        &'a self,
        hub_machine_id: Uuid,
        receipt_id: Uuid,
        delivery_generation: i32,
        ack_envelope_id: &'a str,
    ) -> BoxFut<'a, ReceiptAckOutcome> {
        Box::pin(async move {
            self.pool
                .fenced_transaction(None, async |tx| {
                    acknowledge_in(
                        tx,
                        hub_machine_id,
                        receipt_id,
                        delivery_generation,
                        ack_envelope_id,
                    )
                    .await
                })
                .await
                .unwrap_or(ReceiptAckOutcome::Failed)
        })
    }
}

async fn acknowledge_in(
    tx: &Transaction<'_>,
    hub_machine_id: Uuid,
    receipt_id: Uuid,
    delivery_generation: i32,
    ack_envelope_id: &str,
) -> anyhow::Result<ReceiptAckOutcome> {
    use ReceiptAckOutcome::{Absent, Committed, Refused, Stale, Unknown};

    if delivery_generation <= 0 {
        return Ok(Unknown);
    }
    let Some(hint) = tx
        .query_opt(
            "SELECT session_id FROM hook_receipt_effects WHERE receipt_id = $1",
            &[&receipt_id],
        )
        .await?
    else {
        return Ok(Absent);
    };
    let session_id = hint.try_get(0)?;
    // Match node acknowledgment and retirement: session mutation lock, then the
    // session row, then the receipt. The first read only supplies the lock key.
    tx.acquire_lock(&SessionVariableMutation { session_id })
        .await?;
    if tx
        .query_opt(
            "SELECT 1 FROM sessions WHERE id = $1 AND machine_id = $2 FOR UPDATE",
            &[&session_id, &hub_machine_id],
        )
        .await?
        .is_none()
    {
        return Ok(Refused);
    }
    let window = HOOK_RECEIPT_RETENTION.num_seconds() as f64;
    let Some(row) = tx
        .query_opt(
            "SELECT session_id, delivery_generation, state, staged_payload::text,
                    original_envelope_id, current_envelope_id,
                    transition_at > now() - make_interval(secs => $2)
             FROM hook_receipt_effects WHERE receipt_id = $1 FOR UPDATE",
            &[&receipt_id, &window],
        )
        .await?
    else {
        return Ok(Absent);
    };
    if row.try_get::<_, Uuid>(0)? != session_id {
        return Ok(Refused);
    }
    let current_generation: i32 = row.try_get(1)?;
    if delivery_generation < current_generation {
        return Ok(Stale);
    }
    if delivery_generation > current_generation {
        return Ok(Unknown);
    }
    let current: String = row.try_get(5)?;
    if current != ack_envelope_id {
        return Ok(Refused);
    }
    let state: &str = row.try_get(2)?;
    match state {
        "acknowledged" => {}
        "terminal-undelivered" if !row.try_get::<_, bool>(6)? => return Ok(Stale),
        "prepared" | "terminal-undelivered" => {
            if !acknowledge_locked(tx, session_id, receipt_id, row.try_get(3)?).await? {
                return Ok(Refused);
            }
        }
        _ => return Ok(Unknown),
    }
    let original: String = row.try_get(4)?;
    let mut carrying_envelope_ids = vec![original];
    if current != carrying_envelope_ids[0] {
        carrying_envelope_ids.push(current);
    }
    Ok(Committed {
        carrying_envelope_ids,
    })
}
