//! Settlement of one delivery receipt's staged effects.
//!
//! Two callers lock a receipt row under their own predicate and then share
//! [`acknowledge_locked`]. The daemon's carrier settlement locks a prepared receipt by its
//! durable carrier, and the hub's node route ([`acknowledge_node_receipt`]) locks a receipt
//! by id for the machine that owns its session.

use std::collections::BTreeSet;

use gobby_agents::messaging::{acknowledge_in, lock_represented_messages_in};
use gobby_core::{
    postgres_pool::{Pool, Transaction},
    session_variables::{SessionVariableMutation, mutate_in},
};
use gobby_workflows::engine::receipt_effects::{PENDING_STEP_TRANSITION_NOTICE, StagedEffects};
use serde_json::Value;
use uuid::Uuid;

use crate::handlers::agent::grok_pending::{GROK_PENDING_KEYS, acknowledge_variables};
use crate::maintenance::HOOK_RECEIPT_RETENTION;

/// Acknowledge `receipt` of `session` and commit its staged `payload` in `tx`, which already
/// holds the session's variable lock and the receipt row's lock. Returns whether the receipt
/// was acknowledged.
///
/// It is left unacknowledged, with nothing written, when its effects target another session
/// or when a carried message is not the session's own row.
pub async fn acknowledge_locked(
    tx: &Transaction<'_>,
    session: Uuid,
    receipt: Uuid,
    payload: &str,
) -> anyhow::Result<bool> {
    let payload: StagedEffects = serde_json::from_str(payload)?;
    let startup = payload.startup_context.as_ref();
    if !same_session(payload.session_id.as_ref(), session)
        || !same_session(startup.and_then(|value| value.get("session_id")), session)
    {
        // Cross-session effects require a transfer lock and separate authority proof.
        return Ok(false);
    }
    if !payload.step_transition_notice_ids.is_empty()
        && payload
            .session_id
            .as_ref()
            .and_then(Value::as_str)
            .and_then(|id| id.parse().ok())
            != Some(session)
    {
        return Ok(false);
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
                return Ok(false);
            }
            let Some(ids) = ids
                .iter()
                .map(|id| Uuid::parse_str(id.as_str()?).ok())
                .collect::<Option<Vec<_>>>()
            else {
                return Ok(false);
            };
            if !lock_represented_messages_in(tx, session, &ids).await? {
                return Ok(false);
            }
            acknowledge_in(tx, session, &ids).await?;
        }
        Some(_) => return Ok(false),
    }

    tx.execute(
        "UPDATE hook_receipt_effects SET state = 'acknowledged', transition_at = now()
         WHERE receipt_id = $1",
        &[&receipt],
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
    Ok(true)
}

/// Acknowledge `receipt` at `generation` for `machine`, the node whose verified key sent it
/// (Python `acknowledge_and_apply_receipt`). Returns the envelope ids that carried it once the
/// acknowledgment and its effects commit, or `None` when nothing was acknowledged.
///
/// A receipt is acknowledged while it is prepared, or within 24 hours of its retirement to
/// terminal-undelivered (Python `HOOK_RECEIPT_IDEMPOTENCY_WINDOW`, here
/// [`HOOK_RECEIPT_RETENTION`]): a node whose delivery landed just before the hub retired the
/// receipt, as its session ended, can still settle it. Past that, the receipt is refused even
/// while its row survives, because a node never holds one delivery that long.
pub(crate) async fn acknowledge_node_receipt(
    pool: &Pool,
    machine: Uuid,
    receipt: Uuid,
    generation: i32,
) -> anyhow::Result<Option<Vec<String>>> {
    let Some(session) = node_receipt_session(pool, machine, receipt).await? else {
        return Ok(None);
    };
    let window = HOOK_RECEIPT_RETENTION.num_seconds() as f64;
    let lock = SessionVariableMutation {
        session_id: session,
    };
    pool.transaction(Some(&lock), async |tx| {
        // The session row is locked before its receipt, the order receipt retirement takes
        // them in, and FOR UPDATE because the startup claim below updates that row.
        let owned = tx
            .query_opt(
                "SELECT 1 FROM sessions WHERE id = $1 AND machine_id = $2 FOR UPDATE",
                &[&session, &machine],
            )
            .await?;
        if owned.is_none() {
            return Ok(None);
        }
        let Some(row) = tx
            .query_opt(
                "SELECT staged_payload::text, original_envelope_id, current_envelope_id
                 FROM hook_receipt_effects
                 WHERE receipt_id = $1 AND session_id = $2 AND delivery_generation = $3
                   AND (state = 'prepared'
                        OR (state = 'terminal-undelivered'
                            AND transition_at > now() - make_interval(secs => $4)))
                 FOR UPDATE",
                &[&receipt, &session, &generation, &window],
            )
            .await?
        else {
            return Ok(None);
        };
        if !acknowledge_locked(tx, session, receipt, row.try_get(0)?).await? {
            return Ok(None);
        }
        let original: String = row.try_get(1)?;
        let current: String = row.try_get(2)?;
        let mut carrying = vec![original];
        if current != carrying[0] {
            carrying.push(current);
        }
        Ok(Some(carrying))
    })
    .await
}

/// Release `receipt` at `generation` for `machine` after a transport loss (Python
/// `release_receipt`). Only a prepared receipt at that generation is released, so a late
/// failure of an older delivery cannot release one a later hook carried forward.
///
/// The owning session is locked under the caller-machine predicate before the receipt is
/// updated, the order receipt retirement takes them in, and held to commit, so a session
/// reassigned to another machine first cannot have its receipt released by the machine that
/// held it.
pub(crate) async fn release_node_receipt(
    pool: &Pool,
    machine: Uuid,
    receipt: Uuid,
    generation: i32,
) -> anyhow::Result<bool> {
    let Some(session) = node_receipt_session(pool, machine, receipt).await? else {
        return Ok(false);
    };
    pool.transaction(None, async |tx| {
        let owned = tx
            .query_opt(
                "SELECT 1 FROM sessions WHERE id = $1 AND machine_id = $2 FOR SHARE",
                &[&session, &machine],
            )
            .await?;
        if owned.is_none() {
            return Ok(false);
        }
        let released = tx
            .execute(
                "UPDATE hook_receipt_effects SET state = 'released', transition_at = now()
                 WHERE receipt_id = $1 AND session_id = $2 AND delivery_generation = $3
                   AND state = 'prepared'",
                &[&receipt, &session, &generation],
            )
            .await?;
        Ok(released == 1)
    })
    .await
}

/// The session of `receipt` when `machine` owns it, read before its variable lock is taken.
async fn node_receipt_session(
    pool: &Pool,
    machine: Uuid,
    receipt: Uuid,
) -> anyhow::Result<Option<Uuid>> {
    let client = pool.get().await?;
    let row = client
        .query_opt(
            "SELECT r.session_id FROM hook_receipt_effects r JOIN sessions s ON s.id = r.session_id
             WHERE r.receipt_id = $1 AND s.machine_id = $2",
            &[&receipt, &machine],
        )
        .await?;
    Ok(row.map(|row| row.try_get(0)).transpose()?)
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
