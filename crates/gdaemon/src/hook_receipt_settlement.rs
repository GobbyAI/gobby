//! Dormant settlement of receipts for one admitted hook session.

#[cfg(unix)]
use std::fs::File;
use std::{
    io::Read,
    path::{Component, Path},
};

use gobby_core::{
    postgres_pool::{Pool, Transaction},
    session_variables::SessionVariableMutation,
};
use gobby_ingress::{
    pipeline::DispatchError, receipt_settlement::acknowledge_locked, sessions::lookup::BoundSession,
};
use gobby_sessions::hook_rows::HookMutationScope;
#[cfg(unix)]
use rustix::fs::{Mode, OFlags, open, openat};
use serde::Deserialize;
use uuid::Uuid;

// Carrier acknowledgments contain only a few identifiers and the envelope metadata.
const MAX_CARRIER_BYTES: u64 = 64 * 1024;

#[derive(Deserialize)]
struct CarrierAck {
    schema_version: u32,
    kind: String,
    receipt_id: Uuid,
    original_envelope_id: String,
    delivery_generation: i32,
}

struct PreparedReceipt {
    id: Uuid,
    carrier: String,
    original: String,
    generation: i32,
}

/// Settle matching durable acknowledgments before the dormant tool rule pass.
pub(crate) async fn settle_session_receipts(
    pool: &Pool,
    inbox: &Path,
    session: &BoundSession,
    admitted: HookMutationScope,
) -> Result<(), DispatchError> {
    let id = Uuid::parse_str(&session.row().id).map_err(|_| DispatchError::CallerScopeRefused)?;
    let prepared = prepared_receipts(pool, id, admitted)
        .await
        .map_err(settlement_unavailable)?;
    if prepared.is_empty() {
        return Ok(());
    }
    let inbox = inbox.to_owned();
    let confirmed = tokio::task::spawn_blocking(move || confirmed_receipts(&inbox, prepared))
        .await
        .map_err(settlement_unavailable)??;
    let lock = SessionVariableMutation { session_id: id };
    let mut failed = 0;
    for receipt in confirmed {
        let result = pool
            .transaction(Some(&lock), async |tx| {
                settle_in(tx, id, admitted, &receipt).await
            })
            .await;
        if result.is_err() {
            // A failed transaction leaves the carrier and prepared row available for retry.
            failed += 1;
        }
    }
    if failed > 0 {
        tracing::warn!(session_id = %id, failed, "Could not settle hook delivery receipt");
    }
    Ok(())
}

async fn prepared_receipts(
    pool: &Pool,
    session: Uuid,
    admitted: HookMutationScope,
) -> anyhow::Result<Vec<PreparedReceipt>> {
    let client = pool.get().await?;
    let rows = client
        .query(
            "SELECT r.receipt_id, r.current_envelope_id, r.original_envelope_id, r.delivery_generation
             FROM hook_receipt_effects r JOIN sessions s ON s.id = r.session_id
             WHERE s.id = $1 AND s.machine_id = $2 AND s.project_id = $3
               AND r.state = 'prepared'
             ORDER BY r.created_at, r.receipt_id",
            &[&session, &admitted.machine_id, &admitted.project_id],
        )
        .await?;
    rows.iter()
        .map(|row| {
            Ok(PreparedReceipt {
                id: row.try_get(0)?,
                carrier: row.try_get(1)?,
                original: row.try_get(2)?,
                generation: row.try_get(3)?,
            })
        })
        .collect()
}

fn confirmed_receipts(
    inbox: &Path,
    prepared: Vec<PreparedReceipt>,
) -> Result<Vec<PreparedReceipt>, DispatchError> {
    #[cfg(unix)]
    let Ok(directory) = open(
        inbox,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) else {
        return Ok(Vec::new());
    };
    #[cfg(windows)]
    let directory = gobby_core::files_home::held_folder::HeldFolder::hold(inbox)
        .map_err(settlement_unavailable)?;

    #[cfg(unix)]
    let open_carrier = |name: &str| {
        openat(
            &directory,
            name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .ok()
        .map(File::from)
    };
    #[cfg(windows)]
    let open_carrier = |name: &str| directory.open(std::ffi::OsStr::new(name)).ok();

    Ok(prepared
        .into_iter()
        .filter(|receipt| {
            let carrier = receipt.carrier.as_str();
            if carrier.starts_with('.')
                || carrier.contains(['/', '\\'])
                || !matches!(
                    Path::new(carrier).components().next(),
                    Some(Component::Normal(_))
                )
            {
                return false;
            }
            let Some(file) = open_carrier(&format!("{carrier}.json")) else {
                return false;
            };
            if !file.metadata().is_ok_and(|metadata| metadata.is_file()) {
                return false;
            }
            let mut bytes = Vec::new();
            if file
                .take(MAX_CARRIER_BYTES + 1)
                .read_to_end(&mut bytes)
                .is_err()
                || bytes.len() as u64 > MAX_CARRIER_BYTES
            {
                return false;
            }
            serde_json::from_slice::<CarrierAck>(&bytes).is_ok_and(|ack| {
                ack.schema_version == 1
                    && ack.kind == "delivery-receipt"
                    && ack.receipt_id == receipt.id
                    && ack.original_envelope_id == receipt.original
                    && ack.delivery_generation == receipt.generation
            })
        })
        .collect())
}

async fn settle_in(
    tx: &Transaction<'_>,
    session: Uuid,
    admitted: HookMutationScope,
    receipt: &PreparedReceipt,
) -> anyhow::Result<()> {
    // The caller holds SessionVariableMutation. Lock the owning session before
    // its receipt, matching the receipt acknowledgment and retirement paths.
    if tx
        .query_opt(
            "SELECT 1 FROM sessions
             WHERE id = $1 AND machine_id = $2 AND project_id = $3 FOR UPDATE",
            &[&session, &admitted.machine_id, &admitted.project_id],
        )
        .await?
        .is_none()
    {
        return Ok(());
    }
    let Some(row) = tx
        .query_opt(
            "SELECT staged_payload::text FROM hook_receipt_effects
             WHERE session_id = $1 AND receipt_id = $2 AND current_envelope_id = $3
               AND delivery_generation = $4 AND original_envelope_id = $5
               AND state = 'prepared'
             FOR UPDATE",
            &[
                &session,
                &receipt.id,
                &receipt.carrier,
                &receipt.generation,
                &receipt.original,
            ],
        )
        .await?
    else {
        return Ok(());
    };
    acknowledge_locked(tx, session, receipt.id, row.try_get(0)?).await?;
    Ok(())
}

fn settlement_unavailable(_error: impl std::fmt::Display) -> DispatchError {
    tracing::warn!("Hook receipt settlement is unavailable");
    DispatchError::SeamUnavailable
}
