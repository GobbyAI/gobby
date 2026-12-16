//! Dormant settlement of receipts for one admitted hook session.

use std::{
    collections::BTreeSet,
    fs::File,
    io::Read,
    path::{Component, Path},
};

use gobby_agents::messaging::{acknowledge_in, lock_represented_messages_in};
use gobby_core::{
    postgres_pool::{Pool, Transaction},
    session_variables::{SessionVariableMutation, mutate_in},
};
use gobby_ingress::{
    handlers::agent::grok_pending::{GROK_PENDING_KEYS, acknowledge_variables},
    pipeline::DispatchError,
    sessions::lookup::BoundSession,
};
use gobby_sessions::hook_rows::HookMutationScope;
use gobby_workflows::engine::receipt_effects::{PENDING_STEP_TRANSITION_NOTICE, StagedEffects};
use rustix::fs::{Mode, OFlags, open, openat};
use serde::Deserialize;
use serde_json::Value;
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
        .map_err(settlement_unavailable)?;
    let lock = SessionVariableMutation { session_id: id };
    for receipt in confirmed {
        let result = pool
            .transaction(Some(&lock), async |tx| {
                settle_in(tx, id, admitted, &receipt).await
            })
            .await;
        if let Err(error) = result {
            // A failed transaction leaves the carrier and prepared row available for retry.
            tracing::warn!(%error, "Could not settle hook delivery receipt");
        }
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

fn confirmed_receipts(inbox: &Path, prepared: Vec<PreparedReceipt>) -> Vec<PreparedReceipt> {
    let Ok(directory) = open(
        inbox,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) else {
        return Vec::new();
    };
    prepared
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
            let Ok(leaf) = openat(
                &directory,
                format!("{carrier}.json").as_str(),
                OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
                Mode::empty(),
            ) else {
                return false;
            };
            let file = File::from(leaf);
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
        .collect()
}

async fn settle_in(
    tx: &Transaction<'_>,
    session: Uuid,
    admitted: HookMutationScope,
    receipt: &PreparedReceipt,
) -> anyhow::Result<()> {
    let Some(row) = tx
        .query_opt(
            "SELECT r.staged_payload::text
             FROM hook_receipt_effects r JOIN sessions s ON s.id = r.session_id
             WHERE s.id = $1 AND s.machine_id = $2 AND s.project_id = $3
               AND r.receipt_id = $4 AND r.current_envelope_id = $5
               AND r.delivery_generation = $6 AND r.original_envelope_id = $7
               AND r.state = 'prepared'
             FOR UPDATE OF r, s",
            &[
                &session,
                &admitted.machine_id,
                &admitted.project_id,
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
    let payload: StagedEffects = serde_json::from_str(row.try_get::<_, &str>(0)?)?;
    let startup = payload.startup_context.as_ref();
    if !same_session(payload.session_id.as_ref(), session)
        || !same_session(startup.and_then(|value| value.get("session_id")), session)
    {
        // Cross-session effects require a transfer lock and separate authority proof.
        return Ok(());
    }
    if !payload.step_transition_notice_ids.is_empty()
        && payload
            .session_id
            .as_ref()
            .and_then(Value::as_str)
            .and_then(|id| id.parse().ok())
            != Some(session)
    {
        return Ok(());
    }
    match payload.pending_message_ids.as_ref() {
        None | Some(Value::Null) => {}
        Some(Value::Array(ids)) if ids.is_empty() => {}
        Some(Value::Array(ids)) => {
            let recipient = payload
                .pending_message_session_id
                .as_ref()
                .and_then(Value::as_str)
                .and_then(|id| Uuid::parse_str(id).ok());
            if recipient != Some(session) {
                return Ok(());
            }
            let Some(ids) = ids
                .iter()
                .map(|id| Uuid::parse_str(id.as_str()?).ok())
                .collect::<Option<Vec<_>>>()
            else {
                return Ok(());
            };
            if !lock_represented_messages_in(tx, session, &ids).await? {
                return Ok(());
            }
            acknowledge_in(tx, session, &ids).await?;
        }
        Some(_) => return Ok(()),
    }

    tx.execute(
        "UPDATE hook_receipt_effects SET state = 'acknowledged', transition_at = now()
         WHERE receipt_id = $1",
        &[&receipt.id],
    )
    .await?;
    apply_variable_effects(tx, session, &payload).await?;
    acknowledge_step_notices(tx, session, &payload.step_transition_notice_ids).await?;
    if let Some((generation, owner)) = startup.and_then(startup_claim) {
        tx.execute(
            "UPDATE sessions SET startup_claim_state = 'committed',
                    context_injected = TRUE, updated_at = now()
             WHERE id = $1 AND startup_claim_state = 'claimed'
               AND startup_claim_generation = $2 AND startup_claim_owner = $3",
            &[&session, &generation, &owner],
        )
        .await?;
    }
    Ok(())
}

async fn acknowledge_step_notices(
    tx: &Transaction<'_>,
    session: Uuid,
    ids: &[Uuid],
) -> anyhow::Result<()> {
    if ids.is_empty() {
        return Ok(());
    }
    let delivered: BTreeSet<_> = ids.iter().copied().collect();
    mutate_in(
        tx,
        session,
        &[PENDING_STEP_TRANSITION_NOTICE],
        false,
        |stored| {
            let Some(Value::Array(queue)) = stored.get_mut(PENDING_STEP_TRANSITION_NOTICE) else {
                return ((), false);
            };
            let before = queue.len();
            queue.retain(|notice| {
                !notice["id"]
                    .as_str()
                    .and_then(|id| id.parse().ok())
                    .is_some_and(|id| delivered.contains(&id))
            });
            let changed = queue.len() != before;
            if changed && queue.is_empty() {
                stored.remove(PENDING_STEP_TRANSITION_NOTICE);
            }
            ((), changed)
        },
    )
    .await?;
    Ok(())
}

fn same_session(target: Option<&Value>, admitted: Uuid) -> bool {
    match target {
        None | Some(Value::Null) => true,
        Some(Value::String(id)) => {
            id.is_empty() || id.parse::<Uuid>().is_ok_and(|id| id == admitted)
        }
        Some(_) => false,
    }
}

fn startup_claim(startup: &Value) -> Option<(i32, &str)> {
    let generation = i32::try_from(startup.get("generation")?.as_i64()?).ok()?;
    let owner = startup
        .get("owner_token")?
        .as_str()
        .filter(|owner| !owner.is_empty())?;
    Some((generation, owner))
}

async fn apply_variable_effects(
    tx: &Transaction<'_>,
    session: Uuid,
    payload: &StagedEffects,
) -> anyhow::Result<()> {
    let updates = payload
        .session_variables
        .as_ref()
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter(|(key, _)| key.as_str() != PENDING_STEP_TRANSITION_NOTICE);
    let appends: Vec<_> = payload
        .append_set_variables
        .as_ref()
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter_map(|(key, value)| {
            let values = string_list(value);
            (!key.is_empty() && key != PENDING_STEP_TRANSITION_NOTICE && !values.is_empty())
                .then_some((key.as_str(), values))
        })
        .collect();
    let grok_ids = payload
        .grok_context_ids
        .as_ref()
        .map_or_else(Vec::new, string_list);
    let mut keys: Vec<&str> = updates.clone().map(|(key, _)| key.as_str()).collect();
    keys.extend(appends.iter().map(|(key, _)| *key));
    if !grok_ids.is_empty() {
        keys.extend(GROK_PENDING_KEYS);
    }
    if keys.is_empty() {
        return Ok(());
    }
    mutate_in(tx, session, &keys, true, |variables| {
        let mut changed = match acknowledge_variables(variables, &grok_ids) {
            Ok(changed) => changed,
            Err(error) => return (Err(error), false),
        };
        for (key, appended) in appends {
            let current = variables.get(key).map_or_else(Vec::new, string_list);
            let merged: BTreeSet<_> = current.into_iter().chain(appended).collect();
            let merged = Value::Array(merged.into_iter().map(Value::String).collect());
            if variables.get(key) != Some(&merged) {
                variables.insert(key.to_owned(), merged);
                changed = true;
            }
        }
        for (key, value) in updates {
            if variables.get(key) != Some(value) {
                variables.insert(key.clone(), value.clone());
                changed = true;
            }
        }
        (Ok(()), changed)
    })
    .await??;
    Ok(())
}

fn string_list(value: &Value) -> Vec<String> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .collect()
}

fn settlement_unavailable(error: impl std::fmt::Display) -> DispatchError {
    tracing::warn!(%error, "Hook receipt settlement is unavailable");
    DispatchError::SeamUnavailable
}
