//! The native transcript delivery reservation boundary.

use gobby_core::postgres_pool::{Pool, Transaction};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::model::CommsMessage;
use crate::store::{self, StoreError};

const MAX_ATTEMPTS: i64 = 3;
const LEASE_SECONDS: f64 = 900.0;
const ATTEMPT: &str = "transcript_delivery_attempt";
const LEASE: &str = "transcript_lease_until";
const RETRY: &str = "transcript_retry_at";
const CLAIM: &str = "transcript_claim_id";

#[derive(Debug)]
pub enum Reservation {
    Acquired(CommsMessage, Uuid),
    Existing(CommsMessage),
    ContentChanged,
    Blocked,
}

/// Matches the delivery key shared with the worker-backed transcript mirror.
pub fn delivery_id(session: Uuid, message_key: &str) -> Uuid {
    Uuid::new_v5(
        &Uuid::NAMESPACE_URL,
        format!("gobby:transcript:{session}:{message_key}").as_bytes(),
    )
}

pub async fn reserve(pool: &Pool, reply: &CommsMessage) -> Result<Reservation, StoreError> {
    if reply.session_id.is_none() || !reply.metadata_json["transcript_message_id"].is_string() {
        return Ok(Reservation::Blocked);
    }
    pool.fenced_transaction(None, async |tx| {
        if let Some(row) = lock_reply(tx, reply.id).await? {
            return reclaim(tx, reply, row).await;
        }
        let now = hub_time(tx).await?;
        if !previous_block_finished(tx, reply, now).await? {
            return Ok(Reservation::Blocked);
        }
        let claim = Uuid::new_v4();
        let mut metadata = reply.metadata_json.clone();
        claim_attempt(&mut metadata, 1, claim, now);
        let inserted = tx
            .query_opt(
                "INSERT INTO comms_messages (id, channel_id, direction, content, content_type, \
                    platform_thread_id, session_id, status, metadata_json) \
                 VALUES ($1, $2, 'outbound', $3, 'text', $4, $5, 'pending', $6) \
                 ON CONFLICT (id) DO NOTHING RETURNING *",
                &[
                    &reply.id,
                    &reply.channel_id,
                    &reply.content,
                    &reply.platform_thread_id,
                    &reply.session_id,
                    &metadata,
                ],
            )
            .await?;
        if let Some(row) = inserted {
            return Ok(Reservation::Acquired(store::message(&row)?, claim));
        }
        match lock_reply(tx, reply.id).await? {
            Some(row) => reclaim(tx, reply, row).await,
            None => Ok(Reservation::Blocked),
        }
    })
    .await
}

async fn lock_reply(tx: &Transaction<'_>, id: Uuid) -> Result<Option<CommsMessage>, StoreError> {
    tx.query_opt(
        "SELECT * FROM comms_messages WHERE id = $1 AND direction = 'outbound' \
         AND jsonb_typeof(metadata_json->'transcript_message_id') = 'string' FOR UPDATE",
        &[&id],
    )
    .await?
    .as_ref()
    .map(store::message)
    .transpose()
}

async fn hub_time(tx: &Transaction<'_>) -> Result<f64, StoreError> {
    Ok(tx
        .query_one(
            "SELECT extract(epoch FROM clock_timestamp())::double precision",
            &[],
        )
        .await?
        .try_get(0)?)
}

fn attempt(reply: &CommsMessage) -> i64 {
    reply.metadata_json[ATTEMPT].as_i64().unwrap_or_default()
}

fn due(reply: &CommsMessage, key: &str, now: f64) -> bool {
    reply.metadata_json[key].as_f64().unwrap_or_default() <= now
}

fn claim_attempt(metadata: &mut Value, attempt: i64, claim: Uuid, now: f64) {
    metadata[ATTEMPT] = json!(attempt);
    metadata[CLAIM] = json!(claim);
    metadata[LEASE] = json!(now + LEASE_SECONDS);
    metadata[RETRY] = json!(0);
}

async fn reclaim(
    tx: &Transaction<'_>,
    requested: &CommsMessage,
    mut stored: CommsMessage,
) -> Result<Reservation, StoreError> {
    if stored.session_id != requested.session_id
        || stored.metadata_json["transcript_message_id"]
            != requested.metadata_json["transcript_message_id"]
    {
        return Ok(Reservation::Blocked);
    }
    if stored.content != requested.content {
        return Ok(Reservation::ContentChanged);
    }
    if stored.status == "sent" {
        return Ok(Reservation::Existing(stored));
    }
    if stored.channel_id != requested.channel_id
        || stored.platform_thread_id != requested.platform_thread_id
        || stored.metadata_json.get("platform_destination")
            != requested.metadata_json.get("platform_destination")
    {
        return Ok(Reservation::Blocked);
    }
    let now = hub_time(tx).await?;
    let ready = match stored.status.as_str() {
        "pending" => due(&stored, LEASE, now),
        "failed" => due(&stored, RETRY, now),
        _ => false,
    };
    let spent = attempt(&stored);
    if !ready || !(0..MAX_ATTEMPTS).contains(&spent) {
        return Ok(Reservation::Existing(stored));
    }
    if !previous_block_finished(tx, &stored, now).await? {
        return Ok(Reservation::Blocked);
    }
    let claim = Uuid::new_v4();
    claim_attempt(&mut stored.metadata_json, spent + 1, claim, now);
    let row = tx
        .query_one(
            "UPDATE comms_messages SET status = 'pending', error = NULL, metadata_json = $2 \
             WHERE id = $1 RETURNING *",
            &[&stored.id, &stored.metadata_json],
        )
        .await?;
    Ok(Reservation::Acquired(store::message(&row)?, claim))
}

async fn previous_block_finished(
    tx: &Transaction<'_>,
    reply: &CommsMessage,
    now: f64,
) -> Result<bool, StoreError> {
    let Some(index) = reply.metadata_json["transcript_block_index"]
        .as_u64()
        .and_then(|value| u32::try_from(value).ok())
    else {
        return Ok(reply.metadata_json.get("transcript_block_index").is_none());
    };
    let Some(previous) = index.checked_sub(1) else {
        return Ok(true);
    };
    let (Some(session), Some(turn)) = (
        reply.session_id,
        reply.metadata_json["transcript_turn_id"].as_str(),
    ) else {
        return Ok(false);
    };
    let key = format!("{turn}#{previous}");
    let previous = tx
        .query_opt(
            "SELECT * FROM comms_messages WHERE id = $1 AND session_id = $2 AND direction = 'outbound' \
             AND metadata_json->>'transcript_message_id' = $3",
            &[&delivery_id(session, &key), &session, &key],
        )
        .await?
        .as_ref()
        .map(store::message)
        .transpose()?;
    Ok(previous.is_some_and(|row| match row.status.as_str() {
        "sent" | "cancelled" => true,
        "failed" => attempt(&row) >= MAX_ATTEMPTS,
        "pending" => attempt(&row) >= MAX_ATTEMPTS && due(&row, LEASE, now),
        _ => false,
    }))
}

pub async fn release(pool: &Pool, id: Uuid, claim: Uuid) -> Result<bool, StoreError> {
    pool.fenced_transaction(None, async |tx| {
        let Some(row) = lock_reply(tx, id).await? else {
            return Ok(false);
        };
        let spent = attempt(&row);
        if row.status != "pending"
            || row.metadata_json[CLAIM] != json!(claim)
            || !(1..=MAX_ATTEMPTS).contains(&spent)
            || due(&row, LEASE, hub_time(tx).await?)
        {
            return Ok(false);
        }
        tx.execute(
            "UPDATE comms_messages SET status = 'failed', error = 'Transcript delivery deferred', \
                metadata_json = (metadata_json - 'transcript_claim_id') || jsonb_build_object(\
                    'transcript_delivery_attempt', $2::bigint, 'transcript_lease_until', 0, \
                    'transcript_retry_at', 0) \
             WHERE id = $1",
            &[&id, &(spent - 1)],
        )
        .await?;
        Ok(true)
    })
    .await
}

/// Identity and length of the ordered Telegram payloads belonging to a delivery.
#[derive(Clone, Copy)]
pub struct RenderManifest {
    pub digest: [u8; 32],
    pub part_count: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub enum PartProgress {
    Unavailable,
    Incompatible,
    Ready { confirmed: usize },
}

/// Renew the current claim for this route and check its rendered payloads.
pub async fn renew_parts(
    _: &Pool,
    _: &CommsMessage,
    _: Uuid,
    _: RenderManifest,
) -> Result<PartProgress, StoreError> {
    Ok(PartProgress::Unavailable)
}

/// Record one confirmed Telegram part at the end of the durable prefix.
pub async fn checkpoint_part(
    _: &Pool,
    _: &CommsMessage,
    _: Uuid,
    _: usize,
    _: &str,
) -> Result<bool, StoreError> {
    Ok(false)
}

/// Publish the original root once every part is confirmed.
pub async fn finish_parts(_: &Pool, _: &CommsMessage, _: Uuid) -> Result<bool, StoreError> {
    Ok(false)
}

pub async fn retryable(pool: &Pool, session: Uuid) -> Result<Vec<CommsMessage>, StoreError> {
    let rows = pool
        .get()
        .await?
        .query(RETRYABLE, &[&session, &MAX_ATTEMPTS])
        .await?;
    rows.iter().map(store::message).collect()
}

const RETRYABLE: &str = "
WITH transcript AS (
    SELECT m.*, extract(epoch FROM statement_timestamp()) AS now,
           CASE WHEN jsonb_typeof(metadata_json->'transcript_delivery_attempt') = 'number'
                THEN (metadata_json->>'transcript_delivery_attempt')::numeric ELSE 0 END AS attempt,
           CASE WHEN jsonb_typeof(metadata_json->'transcript_lease_until') = 'number'
                THEN (metadata_json->>'transcript_lease_until')::numeric ELSE 0 END AS lease,
           CASE WHEN jsonb_typeof(metadata_json->'transcript_retry_at') = 'number'
                THEN (metadata_json->>'transcript_retry_at')::numeric ELSE 0 END AS retry_after,
           CASE WHEN jsonb_typeof(metadata_json->'transcript_block_index') = 'number'
                THEN (metadata_json->>'transcript_block_index')::numeric END AS block_index
      FROM comms_messages m
     WHERE session_id = $1 AND direction = 'outbound' AND metadata_json ? 'transcript_message_id'
)
SELECT reply.* FROM transcript reply
 WHERE reply.attempt >= 0 AND reply.attempt < $2::bigint
   AND reply.created_at > statement_timestamp() - interval '24 hours'
   AND ((reply.status = 'failed' AND reply.retry_after <= reply.now)
        OR (reply.status = 'pending' AND reply.lease <= reply.now))
   AND (
       NOT (reply.metadata_json ? 'transcript_block_index') OR reply.block_index = 0
       OR EXISTS (
           SELECT 1 FROM transcript predecessor
            WHERE predecessor.metadata_json->>'transcript_message_id' = CASE
                      WHEN reply.block_index BETWEEN 1 AND 4294967295
                       AND reply.block_index = trunc(reply.block_index)
                      THEN (reply.metadata_json->>'transcript_turn_id') || '#'
                           || (reply.block_index - 1)::bigint::text END
              AND (predecessor.status IN ('sent', 'cancelled')
                   OR (predecessor.attempt >= $2::bigint AND (predecessor.status = 'failed'
                       OR (predecessor.status = 'pending' AND predecessor.lease <= reply.now))))
        )
   )
 ORDER BY reply.created_at, reply.id LIMIT 10";

pub async fn expire_waiting(pool: &Pool, session: Uuid) -> Result<u64, StoreError> {
    pool.fenced_transaction(None, async |tx| {
        Ok(tx
            .execute(
                "UPDATE comms_messages SET status = 'failed', \
                   error = 'Transcript delivery expired while waiting', \
                   metadata_json = (metadata_json - 'transcript_claim_id') || jsonb_build_object(\
                       'transcript_delivery_attempt', $2::bigint, 'transcript_lease_until', 0, \
                       'transcript_retry_at', 0) \
                 WHERE session_id = $1 AND direction = 'outbound' \
                   AND metadata_json ? 'transcript_message_id' \
                   AND created_at <= statement_timestamp() - interval '24 hours' \
                   AND ((status = 'pending' AND extract(epoch FROM statement_timestamp()) >= \
                         CASE WHEN jsonb_typeof(metadata_json->'transcript_lease_until') = 'number' \
                         THEN (metadata_json->>'transcript_lease_until')::numeric ELSE 0 END) \
                        OR (status = 'failed' AND $2::bigint > \
                         CASE WHEN jsonb_typeof(metadata_json->'transcript_delivery_attempt') = 'number' \
                         THEN (metadata_json->>'transcript_delivery_attempt')::numeric ELSE 0 END))",
                &[&session, &MAX_ATTEMPTS],
            )
            .await?)
    })
    .await
}
