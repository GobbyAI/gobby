//! The native transcript delivery reservation boundary.

use std::time::Duration;

use gobby_core::postgres_pool::{Pool, Transaction};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::model::{ChannelConfig, CommsMessage};
use crate::store::{self, StoreError};

const MAX_ATTEMPTS: i64 = 3;
pub const LEASE_DURATION: Duration = Duration::from_secs(900);
const LEASE_SECONDS: f64 = LEASE_DURATION.as_secs() as f64;
const ATTEMPT: &str = "transcript_delivery_attempt";
const LEASE: &str = "transcript_lease_until";
const RETRY: &str = "transcript_retry_at";
const CLAIM: &str = "transcript_claim_id";
const MANIFEST: &str = "transcript_render_manifest";
/// Effective preview options used by the first authorized render, including null.
pub const LINK_PREVIEWS: &str = "transcript_link_preview_options";
const MANIFEST_VERSION: u64 = 1;
const PART_IDS: &str = "platform_message_ids";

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

/// Queues a later block without changing a row that another delivery already owns.
pub async fn hold(pool: &Pool, reply: &CommsMessage) -> Result<(), StoreError> {
    let mut metadata = reply.metadata_json.clone();
    metadata[ATTEMPT] = json!(0);
    metadata[LEASE] = json!(0);
    metadata[RETRY] = json!(0);
    pool.fenced_transaction(None, async |tx| {
        tx.execute(
            "INSERT INTO comms_messages (id, channel_id, direction, content, content_type, \
                platform_thread_id, session_id, status, error, metadata_json) \
             VALUES ($1, $2, 'outbound', $3, 'text', $4, $5, 'failed', \
                'Transcript delivery held for an earlier block', $6) ON CONFLICT (id) DO NOTHING",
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
        Ok(())
    })
    .await
}

/// Retires pending work for this session whose stored route has been replaced.
pub async fn cancel_other_routes(
    pool: &Pool,
    session_id: Uuid,
    channel_id: Uuid,
    destination: &str,
    thread: Option<&str>,
) -> Result<(), StoreError> {
    pool.fenced_transaction(None, async |tx| {
        tx.execute(
            "UPDATE comms_messages SET status = 'cancelled', \
                error = 'Transcript attachment changed before delivery' \
             WHERE session_id = $1 AND direction = 'outbound' AND status IN ('pending', 'failed') \
               AND metadata_json ? 'transcript_message_id' \
               AND (channel_id <> $2 OR platform_thread_id IS DISTINCT FROM $3 \
                   OR metadata_json->'platform_destination' IS DISTINCT FROM to_jsonb($4::text))",
            &[&session_id, &channel_id, &thread, &destination],
        )
        .await?;
        Ok(())
    })
    .await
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
    if stored.status == "pending" && ready && spent == MAX_ATTEMPTS {
        stored.metadata_json[LEASE] = json!(0);
        stored.metadata_json[RETRY] = json!(0);
        if let Some(metadata) = stored.metadata_json.as_object_mut() {
            metadata.remove(CLAIM);
        }
        let row = tx.query_one(
            "UPDATE comms_messages SET status = 'failed', error = 'Transcript delivery failed', \
                metadata_json = $2 WHERE id = $1 RETURNING *",
            &[&stored.id, &stored.metadata_json],
        ).await?;
        return Ok(Reservation::Existing(store::message(&row)?));
    }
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
    pool: &Pool,
    reply: &CommsMessage,
    claim: Uuid,
    manifest: RenderManifest,
) -> Result<PartProgress, StoreError> {
    renew_render(pool, reply, claim, manifest, None).await
}

/// Checks the stored channel and pins the effective options in the same fenced renewal.
pub async fn renew_for_channel(
    pool: &Pool,
    reply: &CommsMessage,
    claim: Uuid,
    manifest: RenderManifest,
    channel: &ChannelConfig,
    previews: &Value,
) -> Result<PartProgress, StoreError> {
    renew_render(pool, reply, claim, manifest, Some((channel, previews))).await
}

async fn renew_render(
    pool: &Pool,
    reply: &CommsMessage,
    claim: Uuid,
    manifest: RenderManifest,
    render: Option<(&ChannelConfig, &Value)>,
) -> Result<PartProgress, StoreError> {
    pool.fenced_transaction(None, async |tx| {
        if let Some((channel, _)) = render
            && (channel.id != reply.channel_id
                || !super::stored_channel_matches(tx, channel).await?)
        {
            return Ok(PartProgress::Unavailable);
        }
        let Some(mut stored) = lock_reply(tx, reply.id).await? else {
            return Ok(PartProgress::Unavailable);
        };
        let encoded = json!({
            "version": MANIFEST_VERSION,
            "digest": hex::encode(manifest.digest),
            "part_count": manifest.part_count,
        });
        let confirmed = confirmed_prefix(&stored, manifest.part_count)
            .filter(|ids| ids.is_empty() || stored.metadata_json.get(MANIFEST) == Some(&encoded))
            .filter(|_| {
                render.is_none_or(|(_, previews)| {
                    stored
                        .metadata_json
                        .get(LINK_PREVIEWS)
                        .is_none_or(|saved| saved == previews)
                })
            })
            .map(<[Value]>::len);
        let (write, progress) = if let Some(confirmed) = confirmed {
            stored.metadata_json[MANIFEST] = encoded;
            if let Some((_, previews)) = render {
                stored.metadata_json[LINK_PREVIEWS] = previews.clone();
            }
            (PartWrite::Pending, PartProgress::Ready { confirmed })
        } else {
            (PartWrite::Incompatible, PartProgress::Incompatible)
        };
        let updated = write_parts(tx, reply, claim, stored.metadata_json, write).await?;
        Ok(if updated {
            progress
        } else {
            PartProgress::Unavailable
        })
    })
    .await
}

/// Record one confirmed Telegram part at the end of the durable prefix.
pub async fn checkpoint_part(
    pool: &Pool,
    reply: &CommsMessage,
    claim: Uuid,
    index: usize,
    part_id: &str,
) -> Result<bool, StoreError> {
    if !valid_part_id(part_id) {
        return Ok(false);
    }
    pool.fenced_transaction(None, async |tx| {
        let Some(mut stored) = lock_reply(tx, reply.id).await? else {
            return Ok(false);
        };
        let Some(part_count) = stored_part_count(&stored) else {
            return Ok(false);
        };
        let Some(prefix) = confirmed_prefix(&stored, part_count) else {
            return Ok(false);
        };
        if prefix.len() != index || index >= part_count {
            return Ok(false);
        }
        let mut ids = prefix.to_vec();
        ids.push(json!(part_id));
        stored.metadata_json[PART_IDS] = Value::Array(ids);
        write_parts(tx, reply, claim, stored.metadata_json, PartWrite::Pending).await
    })
    .await
}

/// Publish the original root once every part is confirmed.
pub async fn finish_parts(
    pool: &Pool,
    reply: &CommsMessage,
    claim: Uuid,
) -> Result<bool, StoreError> {
    pool.fenced_transaction(None, async |tx| {
        let Some(stored) = lock_reply(tx, reply.id).await? else {
            return Ok(false);
        };
        let Some(part_count) = stored_part_count(&stored) else {
            return Ok(false);
        };
        let Some(root) = confirmed_prefix(&stored, part_count)
            .filter(|ids| ids.len() == part_count)
            .and_then(|ids| ids.first())
            .and_then(Value::as_str)
        else {
            return Ok(false);
        };
        let root = root.to_owned();
        write_parts(
            tx,
            reply,
            claim,
            stored.metadata_json,
            PartWrite::Sent(&root),
        )
        .await
    })
    .await
}

fn stored_part_count(row: &CommsMessage) -> Option<usize> {
    let manifest = &row.metadata_json[MANIFEST];
    if manifest["version"].as_u64()? != MANIFEST_VERSION {
        return None;
    }
    hex::decode_to_slice(manifest["digest"].as_str()?, &mut [0; 32]).ok()?;
    usize::try_from(manifest["part_count"].as_u64()?).ok()
}

fn confirmed_prefix(row: &CommsMessage, part_count: usize) -> Option<&[Value]> {
    if part_count == 0 || row.platform_message_id.is_some() {
        return None;
    }
    let ids = match row.metadata_json.get(PART_IDS) {
        None => return Some(&[]),
        Some(ids) => ids.as_array()?,
    };
    (ids.len() <= part_count && ids.iter().all(|id| id.as_str().is_some_and(valid_part_id)))
        .then_some(ids.as_slice())
}

fn valid_part_id(id: &str) -> bool {
    id.bytes().all(|byte| byte.is_ascii_digit()) && id.parse::<i64>().is_ok_and(|id| id > 0)
}

#[derive(Clone, Copy)]
enum PartWrite<'a> {
    Pending,
    Sent(&'a str),
    Incompatible,
    Cancelled,
    Failed { retry_at: f64, deferred: bool },
}

/// How the current attempt ended, with its minimum channel/provider delay.
pub enum AttemptEnd {
    Failed(Duration),
    Deferred(Duration),
    Retired,
    Incompatible,
}

/// Ends the current claim without discarding confirmed parts. Only a skipped request
/// can return the attempt to the available provider-failure budget.
pub async fn end_attempt(
    pool: &Pool,
    reply: &CommsMessage,
    claim: Uuid,
    end: AttemptEnd,
) -> Result<bool, StoreError> {
    let spent = attempt(reply);
    if !(1..=MAX_ATTEMPTS).contains(&spent) {
        return Ok(false);
    }
    pool.fenced_transaction(None, async |tx| {
        let Some(stored) = lock_reply(tx, reply.id).await? else {
            return Ok(false);
        };
        let write = match end {
            AttemptEnd::Deferred(wait) => PartWrite::Failed {
                retry_at: hub_time(tx).await? + wait.as_secs_f64(),
                deferred: true,
            },
            AttemptEnd::Failed(wait) => PartWrite::Failed {
                retry_at: if spent == MAX_ATTEMPTS {
                    0.0
                } else {
                    hub_time(tx).await? + wait.as_secs_f64().max(10.0 * spent as f64)
                },
                deferred: false,
            },
            AttemptEnd::Retired => PartWrite::Cancelled,
            AttemptEnd::Incompatible => PartWrite::Incompatible,
        };
        write_parts(tx, reply, claim, stored.metadata_json, write).await
    })
    .await
}

/// Apply a change computed from the locked row, with the live claim and route checked by the write.
async fn write_parts(
    tx: &Transaction<'_>,
    reply: &CommsMessage,
    claim: Uuid,
    mut metadata: Value,
    write: PartWrite<'_>,
) -> Result<bool, StoreError> {
    let (status, error, root) = match write {
        PartWrite::Pending => ("pending", None, None),
        PartWrite::Sent(root) => ("sent", None, Some(root)),
        PartWrite::Incompatible => {
            metadata[ATTEMPT] = json!(MAX_ATTEMPTS);
            (
                "failed",
                Some("Transcript render does not match its confirmed parts"),
                None,
            )
        }
        PartWrite::Cancelled => ("cancelled", Some("Transcript attachment changed"), None),
        PartWrite::Failed { deferred, .. } => {
            let error = if deferred {
                metadata[ATTEMPT] = json!(attempt(reply) - 1);
                "Transcript delivery deferred"
            } else {
                "Transcript delivery failed"
            };
            ("failed", Some(error), None)
        }
    };
    if status != "pending" {
        metadata[LEASE] = json!(0);
        metadata[RETRY] = json!(match write {
            PartWrite::Failed { retry_at, .. } => retry_at,
            _ => 0.0,
        });
        if let Some(metadata) = metadata.as_object_mut() {
            metadata.remove(CLAIM);
        }
    }
    let changed = tx.execute(
        "UPDATE comms_messages SET status = $10, error = $11, \
            platform_message_id = COALESCE($12::text, platform_message_id), \
            metadata_json = CASE WHEN $10 = 'pending' THEN $9::jsonb || jsonb_build_object(\
                'transcript_lease_until', extract(epoch FROM clock_timestamp())::double precision \
                    + $13::double precision) \
              ELSE $9::jsonb END \
         WHERE id = $1 AND channel_id = $2 AND platform_thread_id IS NOT DISTINCT FROM $3 \
           AND session_id IS NOT DISTINCT FROM $4 AND direction = 'outbound' AND status = 'pending' \
           AND metadata_json->'platform_destination' IS NOT DISTINCT FROM $5::jsonb \
           AND metadata_json->'transcript_claim_id' = to_jsonb($6::uuid) \
           AND metadata_json->'transcript_delivery_attempt' = to_jsonb($7::bigint) \
           AND metadata_json->'transcript_message_id' = $8::jsonb \
           AND CASE WHEN jsonb_typeof(metadata_json->'transcript_lease_until') = 'number' \
                THEN (metadata_json->>'transcript_lease_until')::numeric > extract(epoch FROM clock_timestamp()) \
                ELSE FALSE END",
        &[
            &reply.id, &reply.channel_id, &reply.platform_thread_id, &reply.session_id,
            &reply.metadata_json.get("platform_destination"), &claim, &attempt(reply),
            &reply.metadata_json["transcript_message_id"], &metadata, &status, &error, &root, &LEASE_SECONDS,
        ],
    ).await?;
    Ok(changed == 1)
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
    expire_waiting_except(pool, session, &[]).await
}

/// Excludes rows whose local worker could still be settling an admitted request.
pub async fn expire_waiting_except(
    pool: &Pool,
    session: Uuid,
    protected: &[Uuid],
) -> Result<u64, StoreError> {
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
                   AND NOT (id = ANY($3::uuid[])) \
                   AND created_at <= statement_timestamp() - interval '24 hours' \
                   AND ((status = 'pending' AND extract(epoch FROM statement_timestamp()) >= \
                         CASE WHEN jsonb_typeof(metadata_json->'transcript_lease_until') = 'number' \
                         THEN (metadata_json->>'transcript_lease_until')::numeric ELSE 0 END) \
                        OR (status = 'failed' AND $2::bigint > \
                         CASE WHEN jsonb_typeof(metadata_json->'transcript_delivery_attempt') = 'number' \
                         THEN (metadata_json->>'transcript_delivery_attempt')::numeric ELSE 0 END))",
                &[&session, &MAX_ATTEMPTS, &protected],
            )
            .await?)
    })
    .await
}
