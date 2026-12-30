//! Native attention storage and event ordering. Dormant until activation.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, NaiveDate, NaiveDateTime, SecondsFormat, Utc};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::family::FramePublisher;
use gobby_core::postgres_pool::{
    FenceCapture, FromRow, Pool, RowError, Transaction, TransactionError,
};
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value, json};
use tokio::sync::{Mutex, OwnedMutexGuard};
use tokio_postgres::Row;
use uuid::Uuid;

mod roster;
mod subject;

pub use roster::{AttentionRoster, RosterEntry, RosterScope, RosterTask};
pub use subject::AttentionSubject;

/// Read the stored turn start for the exact session, including legacy UTC timestamps.
pub async fn turn_started_at(
    pool: &Pool,
    session_id: Uuid,
) -> Result<Option<DateTime<Utc>>, DomainError> {
    pool.read_snapshot(async |tx| turn_started_at_in(tx, session_id).await)
        .await
        .map_err(DomainError::internal)
}

/// Read the exact session's stored turn start within the caller's snapshot.
pub async fn turn_started_at_in(
    tx: &Transaction<'_>,
    session_id: Uuid,
) -> Result<Option<DateTime<Utc>>, TransactionError> {
    let entry_id = format!("session:{session_id}");
    let Some(row) = tx
        .query_opt(
            "SELECT payload #> '{turn_lifecycle,started_at}'
             FROM attention_states WHERE entry_id = $1",
            &[&entry_id],
        )
        .await?
    else {
        return Ok(None);
    };
    let timestamp: Option<Value> = row.try_get(0)?;
    Ok(timestamp
        .as_ref()
        .and_then(Value::as_str)
        .and_then(parse_turn_start))
}

pub(crate) fn parse_turn_start(timestamp: &str) -> Option<DateTime<Utc>> {
    if let Ok(aware) = DateTime::parse_from_rfc3339(timestamp) {
        return Some(aware.to_utc());
    }
    for format in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d %H:%M",
    ] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(timestamp, format) {
            return Some(naive.and_utc());
        }
    }
    Some(
        NaiveDate::parse_from_str(timestamp, "%Y-%m-%d")
            .ok()?
            .and_hms_opt(0, 0, 0)?
            .and_utc(),
    )
}

#[derive(Clone, Debug, PartialEq)]
pub struct AttentionState {
    pub entry_id: String,
    pub run_id: Option<String>,
    pub session_id: Option<String>,
    pub attention_id: String,
    pub state: Option<String>,
    pub reason: Option<String>,
    pub kind: Option<String>,
    pub fingerprint: Option<String>,
    pub payload: Value,
    pub since: Option<DateTime<Utc>>,
    pub seen_at: Option<DateTime<Utc>>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Default)]
pub struct AttentionTransition<'a> {
    pub entry_id: &'a str,
    pub run_id: Option<&'a str>,
    pub session_id: Option<&'a str>,
    pub state: Option<&'a str>,
    pub reason: Option<&'a str>,
    pub kind: Option<&'a str>,
    pub fingerprint: Option<&'a str>,
    pub payload: Option<&'a Value>,
    pub expected_attention_id: Option<&'a str>,
    pub expected_fingerprint: Option<&'a str>,
    pub expected_payload: Option<&'a Value>,
    pub mark_seen: bool,
}

struct PendingTransition {
    entry_id: String,
    run_id: Option<String>,
    session_id: Option<String>,
    state: Option<String>,
    reason: Option<String>,
    kind: Option<String>,
    fingerprint: Option<String>,
    expected_attention_id: Option<String>,
    expected_fingerprint: Option<String>,
    expected_payload: Option<Value>,
    mark_seen: bool,
}

impl From<AttentionTransition<'_>> for PendingTransition {
    fn from(request: AttentionTransition<'_>) -> Self {
        Self {
            entry_id: request.entry_id.to_owned(),
            run_id: request.run_id.map(str::to_owned),
            session_id: request.session_id.map(str::to_owned),
            state: request.state.map(str::to_owned),
            reason: request.reason.map(str::to_owned),
            kind: request.kind.map(str::to_owned),
            fingerprint: request.fingerprint.map(str::to_owned),
            expected_attention_id: request.expected_attention_id.map(str::to_owned),
            expected_fingerprint: request.expected_fingerprint.map(str::to_owned),
            expected_payload: request.expected_payload.cloned(),
            mark_seen: request.mark_seen,
        }
    }
}

#[derive(Debug, PartialEq)]
pub struct AttentionTransitionResult {
    pub applied: bool,
    pub current: Option<AttentionState>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum AttentionEpisodeResult {
    Missing,
    Stale {
        attention_id: String,
        fingerprint: Option<String>,
    },
    AlreadySeen,
    Applied,
}

enum EpisodeMutation {
    Seen,
    Clear {
        fingerprint: String,
        expected: Option<Box<AttentionState>>,
    },
}

#[derive(Debug)]
pub struct AttentionSnapshot {
    pub epoch: Uuid,
    pub seq: u64,
    pub states: Vec<AttentionState>,
    pub metadata: BTreeMap<String, AttentionMetadata>,
}

#[derive(Debug, PartialEq)]
pub struct AttentionMetadata {
    pub text: String,
    pub expires_at: String,
}

impl AttentionMetadata {
    fn event_payload(&self) -> Value {
        json!({"text": self.text, "expires_at": self.expires_at})
    }
}

struct MetadataEntry {
    text: String,
    deadline: Instant,
}

impl MetadataEntry {
    fn view(&self, now: DateTime<Utc>, instant: Instant) -> AttentionMetadata {
        AttentionMetadata {
            text: self.text.clone(),
            expires_at: timestamp(now + self.deadline.saturating_duration_since(instant)),
        }
    }
}

const MAX_METADATA_TEXT_CHARS: usize = 120;
const MAX_METADATA_TTL_MS: u64 = 600_000;
const SWEEP_LIMIT: i64 = 256;
const SWEEP_INTERVAL: Duration = Duration::from_secs(60);

type Clock = dyn Fn() -> (DateTime<Utc>, Instant) + Send + Sync;
type Publisher = dyn Fn(Value) -> BoxFut<'static, ()> + Send + Sync;

struct Cursor {
    epoch: Uuid,
    seq: u64,
    next_sweep_at: Option<Instant>,
    metadata: BTreeMap<String, MetadataEntry>,
}

impl Cursor {
    fn live_metadata(
        &mut self,
        entry_id: &str,
        now: DateTime<Utc>,
        instant: Instant,
    ) -> Option<AttentionMetadata> {
        let entry = self.metadata.get(entry_id)?;
        if entry.deadline <= instant {
            self.metadata.remove(entry_id);
            return None;
        }
        Some(entry.view(now, instant))
    }

    fn next_agent_event(
        &mut self,
        event: &str,
        entry_id: &str,
        run_id: Option<&str>,
        session_id: Option<&str>,
        now: DateTime<Utc>,
    ) -> Map<String, Value> {
        self.seq += 1;
        Map::from_iter([
            ("type".into(), json!("agent_event")),
            ("event".into(), json!(event)),
            ("entry_id".into(), json!(entry_id)),
            ("run_id".into(), json!(run_id.unwrap_or(entry_id))),
            ("session_id".into(), json!(session_id)),
            ("parent_session_id".into(), json!("")),
            ("timestamp".into(), json!(timestamp(now))),
            ("mode".into(), Value::Null),
            ("provider".into(), Value::Null),
            ("pid".into(), Value::Null),
            ("epoch".into(), json!(self.epoch)),
            ("seq".into(), json!(self.seq)),
        ])
    }
}

pub struct AttentionStore {
    inner: Arc<StoreInner>,
}

struct StoreInner {
    pool: Arc<Pool>,
    clock: Box<Clock>,
    publish: Box<Publisher>,
    cursor: Arc<Mutex<Cursor>>,
}

impl AttentionStore {
    /// Clear only the named reason alongside the caller's durable settlement.
    pub async fn clear_reason_in(
        tx: &Transaction<'_>,
        store: Option<&Self>,
        entry_id: &str,
        reason: &str,
    ) -> Result<(), TransactionError> {
        let Some(existing) = lock_attention_row(tx, entry_id).await? else {
            return Ok(());
        };
        if existing.reason.as_deref() != Some(reason) {
            return Ok(());
        }
        let request = PendingTransition::from(AttentionTransition {
            entry_id,
            ..AttentionTransition::default()
        });
        let current = update_existing(tx, &request, &existing, Map::new(), Utc::now()).await?;
        if let (Some(store), Some(current)) = (store, current) {
            let store = Arc::clone(&store.inner);
            tx.after_commit(Box::new(move || {
                tokio::spawn(async move { store.publish_if_current(current).await });
                Ok(())
            }));
        }
        Ok(())
    }

    /// Build attention storage for a runtime that supplies a frame publisher.
    pub fn with_frame_publisher(
        pool: impl Into<Arc<Pool>>,
        clock: impl Fn() -> (DateTime<Utc>, Instant) + Send + Sync + 'static,
        publisher: Arc<dyn FramePublisher>,
    ) -> Self {
        Self::new(pool, clock, move |event| {
            let publisher = Arc::clone(&publisher);
            Box::pin(async move {
                let frame = event.to_string();
                if publisher.publish_frames(&event, vec![frame]).is_err() {
                    tracing::warn!("attention frame publication refused");
                }
            })
        })
    }

    /// `publish` receives complete agent-event frames in cursor order.
    pub fn new(
        pool: impl Into<Arc<Pool>>,
        clock: impl Fn() -> (DateTime<Utc>, Instant) + Send + Sync + 'static,
        publish: impl Fn(Value) -> BoxFut<'static, ()> + Send + Sync + 'static,
    ) -> Self {
        Self {
            inner: Arc::new(StoreInner {
                pool: pool.into(),
                clock: Box::new(clock),
                publish: Box::new(publish),
                cursor: Arc::new(Mutex::new(Cursor {
                    epoch: Uuid::new_v4(),
                    seq: 0,
                    next_sweep_at: None,
                    metadata: BTreeMap::new(),
                })),
            }),
        }
    }

    pub async fn transition(
        &self,
        request: AttentionTransition<'_>,
    ) -> Result<AttentionTransitionResult, DomainError> {
        validate_entry_id(request.entry_id)?;
        if request.state == Some("blocked")
            && (request.reason.is_none() || request.kind.is_none() || request.fingerprint.is_none())
        {
            return Err(DomainError::new(
                DomainErrorClass::Validation,
                "blocked transitions require reason, kind, and fingerprint",
            ));
        }
        let payload = match request.payload {
            None => Map::new(),
            Some(value) => value.as_object().cloned().ok_or_else(|| {
                DomainError::new(DomainErrorClass::Validation, "payload must be an object")
            })?,
        };

        // Cancellation while waiting here starts no work. Once admitted, the
        // task owns the cursor through commit and publication even if the
        // requester's join handle is dropped.
        let cursor = Arc::clone(&self.inner.cursor).lock_owned().await;
        let store = Arc::clone(&self.inner);
        let request = PendingTransition::from(request);
        tokio::spawn(FenceCapture::carry(async move {
            store.apply(cursor, request, payload).await
        }))
        .await
        .map_err(DomainError::internal)?
    }

    /// Mark a matching blocked episode seen while preserving the locked row's facts.
    pub async fn mark_episode_seen(
        &self,
        entry_id: &str,
        attention_id: &str,
    ) -> Result<AttentionEpisodeResult, DomainError> {
        self.mutate_episode(entry_id, attention_id, EpisodeMutation::Seen, None)
            .await
    }

    /// Clear a matching blocked episode without creating or replacing a row.
    pub async fn clear_episode(
        &self,
        entry_id: &str,
        attention_id: &str,
        fingerprint: &str,
    ) -> Result<AttentionEpisodeResult, DomainError> {
        self.mutate_episode(
            entry_id,
            attention_id,
            EpisodeMutation::Clear {
                fingerprint: fingerprint.to_owned(),
                expected: None,
            },
            None,
        )
        .await
    }

    async fn mutate_episode(
        &self,
        entry_id: &str,
        attention_id: &str,
        action: EpisodeMutation,
        subject: Option<AttentionSubject>,
    ) -> Result<AttentionEpisodeResult, DomainError> {
        validate_entry_id(entry_id)?;
        let cursor = Arc::clone(&self.inner.cursor).lock_owned().await;
        let store = Arc::clone(&self.inner);
        let entry_id = entry_id.to_owned();
        let attention_id = attention_id.to_owned();
        // The admitted task owns the cursor through commit and publication.
        tokio::spawn(FenceCapture::carry(async move {
            store
                .apply_episode(cursor, &entry_id, &attention_id, action, subject)
                .await
        }))
        .await
        .map_err(DomainError::internal)?
    }

    pub async fn set_metadata(
        &self,
        entry_id: &str,
        text: &Value,
        ttl_ms: &Value,
    ) -> Result<AttentionMetadata, DomainError> {
        validate_entry_id(entry_id)?;
        let text = metadata_text(text)?;
        let ttl = metadata_ttl(ttl_ms)?;
        let mut cursor = Arc::clone(&self.inner.cursor).lock_owned().await;
        let store = Arc::clone(&self.inner);
        let entry_id = entry_id.to_owned();
        let text = text.to_owned();
        // As with durable transitions, the accepted mutation retains the cursor
        // through publication if its caller stops waiting.
        tokio::spawn(FenceCapture::carry(async move {
            store.require_lease().await?;
            let (now, instant) = (store.clock)();
            let entry = MetadataEntry {
                text,
                deadline: instant + ttl,
            };
            let metadata = entry.view(now, instant);
            cursor.metadata.insert(entry_id.clone(), entry);
            store
                .publish_metadata(&mut cursor, &entry_id, Some(&metadata), now)
                .await;
            Ok(metadata)
        }))
        .await
        .map_err(DomainError::internal)?
    }

    pub async fn get_metadata(&self, entry_id: &str) -> Option<AttentionMetadata> {
        let mut cursor = self.inner.cursor.lock().await;
        let (now, instant) = (self.inner.clock)();
        cursor.live_metadata(entry_id, now, instant)
    }

    pub async fn clear_metadata(&self, entry_id: &str) -> Result<bool, DomainError> {
        validate_entry_id(entry_id)?;
        let mut cursor = Arc::clone(&self.inner.cursor).lock_owned().await;
        let store = Arc::clone(&self.inner);
        let entry_id = entry_id.to_owned();
        tokio::spawn(FenceCapture::carry(async move {
            store.require_lease().await?;
            if cursor.metadata.remove(&entry_id).is_none() {
                return Ok(false);
            }
            let (now, _) = (store.clock)();
            store
                .publish_metadata(&mut cursor, &entry_id, None, now)
                .await;
            Ok(true)
        }))
        .await
        .map_err(DomainError::internal)?
    }

    pub async fn snapshot(&self) -> Result<AttentionSnapshot, DomainError> {
        let mut cursor = self.inner.cursor.lock().await;
        let (now, instant) = (self.inner.clock)();
        let sweep_due = cursor.next_sweep_at.is_none_or(|next| instant >= next);
        let states = self
            .inner
            .pool
            .transaction(None, async |tx| {
                if sweep_due {
                    sweep_empty_rows(tx, now).await?;
                }
                load_snapshot_states(tx, None).await
            })
            .await
            .map_err(DomainError::internal)?;
        if sweep_due {
            cursor.next_sweep_at = Some((self.inner.clock)().1 + SWEEP_INTERVAL);
        }
        Ok(cursor.snapshot_view(states, None, (self.inner.clock)()))
    }
}

impl Cursor {
    fn snapshot_view(
        &mut self,
        states: Vec<AttentionState>,
        roster_ids: Option<&[String]>,
        (now, instant): (DateTime<Utc>, Instant),
    ) -> AttentionSnapshot {
        self.metadata.retain(|_, entry| entry.deadline > instant);
        let metadata = self
            .metadata
            .iter()
            .filter(|(id, _)| roster_ids.is_none_or(|ids| ids.binary_search(id).is_ok()))
            .map(|(id, entry)| (id.clone(), entry.view(now, instant)))
            .collect();
        AttentionSnapshot {
            epoch: self.epoch,
            seq: self.seq,
            states,
            metadata,
        }
    }
}

async fn load_snapshot_states(
    tx: &Transaction<'_>,
    roster_ids: Option<&[String]>,
) -> Result<Vec<AttentionState>, TransactionError> {
    tx.query_as(
        "SELECT * FROM attention_states
         WHERE ($1::text[] IS NULL OR entry_id = ANY($1))
           AND (state IS NOT NULL
             OR jsonb_typeof(payload->'turn_lifecycle'->'provider_error') = 'object')
         ORDER BY entry_id",
        &[&roster_ids],
    )
    .await
}

impl StoreInner {
    async fn publish_if_current(&self, expected: AttentionState) {
        let mut cursor = self.cursor.lock().await;
        let current = self
            .pool
            .read_snapshot(async |tx| {
                tx.query_opt_as::<AttentionState>(
                    "SELECT * FROM attention_states WHERE entry_id = $1",
                    &[&expected.entry_id],
                )
                .await
            })
            .await;
        if current.ok().flatten().as_ref() == Some(&expected) {
            let (now, instant) = (self.clock)();
            (self.publish)(expected.event(&mut cursor, now, instant)).await;
        }
    }

    /// Metadata is kept in memory, so an empty guarded transaction proves the daemon's lease
    /// before any of it changes.
    async fn require_lease(&self) -> Result<(), DomainError> {
        self.pool
            .transaction::<_, TransactionError, _>(None, async |_| Ok(()))
            .await
            .map_err(DomainError::internal)
    }

    async fn apply_episode(
        &self,
        mut cursor: OwnedMutexGuard<Cursor>,
        entry_id: &str,
        attention_id: &str,
        action: EpisodeMutation,
        subject: Option<AttentionSubject>,
    ) -> Result<AttentionEpisodeResult, DomainError> {
        let (result, updated) = self
            .pool
            .transaction::<_, TransactionError, _>(None, async |tx| {
                let Some(current) = lock_attention_row(tx, entry_id).await? else {
                    return Ok((AttentionEpisodeResult::Missing, None));
                };
                if let Some(subject) = subject
                    && !subject.lock(tx, &current).await?
                {
                    return Ok((AttentionEpisodeResult::Missing, None));
                }
                let stale = current.state.as_deref() != Some("blocked")
                    || current.attention_id != attention_id
                    || matches!(&action, EpisodeMutation::Clear { fingerprint, expected }
                    if current.fingerprint.as_deref() != Some(fingerprint.as_str())
                       || expected.as_deref().is_some_and(|expected| !current.same_response(expected)));
                if stale {
                    return Ok((stale_episode(current), None));
                }
                if matches!(action, EpisodeMutation::Seen) && current.seen_at.is_some() {
                    return Ok((AttentionEpisodeResult::AlreadySeen, None));
                }
                let (now, _) = (self.clock)();
                let updated = match action {
                    EpisodeMutation::Seen => {
                        tx.query_opt_as(
                            "UPDATE attention_states SET seen_at = $2, updated_at = $2
                     WHERE entry_id = $1 RETURNING *",
                            &[&entry_id, &now],
                        )
                        .await?
                    }
                    EpisodeMutation::Clear { .. } => {
                        let request = PendingTransition::from(AttentionTransition {
                            entry_id,
                            ..AttentionTransition::default()
                        });
                        update_existing(tx, &request, &current, Map::new(), now).await?
                    }
                };
                Ok(match updated {
                    Some(updated) => (AttentionEpisodeResult::Applied, Some(updated)),
                    None => (stale_episode(current), None),
                })
            })
            .await
            .map_err(DomainError::internal)?;
        if let Some(updated) = updated {
            let (now, instant) = (self.clock)();
            (self.publish)(updated.event(&mut cursor, now, instant)).await;
        }
        Ok(result)
    }

    async fn publish_metadata(
        &self,
        cursor: &mut Cursor,
        entry_id: &str,
        metadata: Option<&AttentionMetadata>,
        now: DateTime<Utc>,
    ) {
        let mut event =
            cursor.next_agent_event("attention_metadata_changed", entry_id, None, None, now);
        let metadata = metadata.map_or(Value::Null, AttentionMetadata::event_payload);
        event.insert("metadata".into(), metadata);
        (self.publish)(Value::Object(event)).await;
    }

    async fn apply(
        &self,
        mut cursor: OwnedMutexGuard<Cursor>,
        request: PendingTransition,
        payload: Map<String, Value>,
    ) -> Result<AttentionTransitionResult, DomainError> {
        let (now, instant) = (self.clock)();
        let sweep_due = cursor.next_sweep_at.is_none_or(|next| instant >= next);
        let result = self
            .pool
            .transaction(None, async |tx| {
                if sweep_due {
                    sweep_empty_rows(tx, now).await?;
                }
                apply_transition(tx, &request, payload, now).await
            })
            .await
            .map_err(DomainError::internal)?;
        let (now, instant) = (self.clock)();
        if sweep_due {
            cursor.next_sweep_at = Some(instant + SWEEP_INTERVAL);
        }
        if let (true, Some(current)) = (result.applied, &result.current) {
            (self.publish)(current.event(&mut cursor, now, instant)).await;
        }
        Ok(result)
    }
}

impl FromRow for AttentionState {
    fn from_row(row: &Row) -> Result<Self, RowError> {
        Ok(Self {
            entry_id: row.try_get("entry_id")?,
            run_id: row.try_get("run_id")?,
            session_id: row.try_get("session_id")?,
            attention_id: row.try_get("attention_id")?,
            state: row.try_get("state")?,
            reason: row.try_get("reason")?,
            kind: row.try_get("kind")?,
            fingerprint: row.try_get("fingerprint")?,
            payload: row.try_get("payload")?,
            since: row.try_get("since")?,
            seen_at: row.try_get("seen_at")?,
            updated_at: row.try_get("updated_at")?,
        })
    }
}

impl AttentionState {
    fn event(&self, cursor: &mut Cursor, now: DateTime<Utc>, instant: Instant) -> Value {
        let mut event = cursor.next_agent_event(
            "attention_changed",
            &self.entry_id,
            self.run_id.as_deref(),
            self.session_id.as_deref(),
            now,
        );
        event.extend([
            ("attention_id".into(), json!(self.attention_id)),
            ("state".into(), json!(self.state)),
            ("reason".into(), json!(self.reason)),
            ("kind".into(), json!(self.kind)),
            ("fingerprint".into(), json!(self.fingerprint)),
            ("payload".into(), json!(self.payload)),
            ("since".into(), json!(self.since.map(timestamp))),
            ("seen_at".into(), json!(self.seen_at.map(timestamp))),
        ]);
        if let Some(metadata) = cursor.live_metadata(&self.entry_id, now, instant) {
            event.insert("metadata".into(), metadata.event_payload());
        }
        Value::Object(event)
    }
}

fn timestamp(time: DateTime<Utc>) -> String {
    let precision = if time.timestamp_subsec_micros() == 0 {
        SecondsFormat::Secs
    } else {
        SecondsFormat::Micros
    };
    time.to_rfc3339_opts(precision, false)
}

fn validate_entry_id(entry_id: &str) -> Result<(), DomainError> {
    if entry_id.is_empty() {
        return Err(DomainError::new(
            DomainErrorClass::Validation,
            "entry_id is required",
        ));
    }
    Ok(())
}

pub(crate) fn metadata_text(value: &Value) -> Result<&str, DomainError> {
    let text = value
        .as_str()
        .filter(|text| !text.is_empty() && text.chars().count() <= MAX_METADATA_TEXT_CHARS)
        .ok_or_else(|| {
            DomainError::new(
                DomainErrorClass::Validation,
                format!("text must contain 1-{MAX_METADATA_TEXT_CHARS} characters"),
            )
        })?;
    if text.chars().any(char::is_control) {
        return Err(DomainError::new(
            DomainErrorClass::Validation,
            "text must not contain control characters",
        ));
    }
    Ok(text)
}

pub(crate) fn metadata_ttl(value: &Value) -> Result<Duration, DomainError> {
    value
        .as_u64()
        .filter(|ttl| (1..=MAX_METADATA_TTL_MS).contains(ttl))
        .map(Duration::from_millis)
        .ok_or_else(|| {
            DomainError::new(
                DomainErrorClass::Validation,
                format!("ttl_ms must be an integer from 1 to {MAX_METADATA_TTL_MS}"),
            )
        })
}

async fn sweep_empty_rows(
    tx: &Transaction<'_>,
    now: DateTime<Utc>,
) -> Result<(), TransactionError> {
    // Keep recent clear identities for stale responses. Recheck the predicate
    // after locking each candidate in case a shared-row writer changed it.
    tx.execute(
        "DELETE FROM attention_states
         WHERE entry_id IN (
             SELECT entry_id FROM attention_states
             WHERE state IS NULL AND payload = '{}'::jsonb
               AND updated_at < $1::timestamptz - interval '1 hour'
             ORDER BY entry_id LIMIT $2
         )
           AND state IS NULL AND payload = '{}'::jsonb
           AND updated_at < $1::timestamptz - interval '1 hour'",
        &[&now, &SWEEP_LIMIT],
    )
    .await?;
    Ok(())
}

async fn apply_transition(
    tx: &Transaction<'_>,
    request: &PendingTransition,
    payload: Map<String, Value>,
    now: DateTime<Utc>,
) -> Result<AttentionTransitionResult, TransactionError> {
    let Some(existing) = lock_attention_row(tx, &request.entry_id).await? else {
        return insert_missing(tx, request, payload, now).await;
    };
    let updated = update_existing(tx, request, &existing, payload, now).await?;
    Ok(AttentionTransitionResult {
        applied: updated.is_some(),
        current: updated.or(Some(existing)),
    })
}

async fn lock_attention_row(
    tx: &Transaction<'_>,
    entry_id: &str,
) -> Result<Option<AttentionState>, TransactionError> {
    tx.query_opt_as(
        "SELECT * FROM attention_states WHERE entry_id = $1 FOR UPDATE",
        &[&entry_id],
    )
    .await
}

fn stale_episode(current: AttentionState) -> AttentionEpisodeResult {
    AttentionEpisodeResult::Stale {
        attention_id: current.attention_id,
        fingerprint: current.fingerprint,
    }
}

async fn insert_missing(
    tx: &Transaction<'_>,
    request: &PendingTransition,
    payload: Map<String, Value>,
    now: DateTime<Utc>,
) -> Result<AttentionTransitionResult, TransactionError> {
    // See transition_insert_ignores_expected_identity in
    // tests/contracts/turn_attention/cases/transition.json. An absent row
    // compares only its empty payload.
    let expected_empty = request
        .expected_payload
        .as_ref()
        .is_none_or(|value| value.as_object().is_some_and(Map::is_empty));
    if !expected_empty || (request.state.is_none() && payload.is_empty()) {
        return Ok(AttentionTransitionResult {
            applied: false,
            current: None,
        });
    }

    let current = tx
        .query_opt_as(
            "INSERT INTO attention_states
                (entry_id, run_id, session_id, attention_id, state, reason, kind,
                 fingerprint, payload, since, seen_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $10)
             ON CONFLICT (entry_id) DO NOTHING
             RETURNING *",
            &[
                &request.entry_id,
                &request.run_id,
                &request.session_id,
                &Uuid::new_v4().to_string(),
                &request.state,
                &request.reason,
                &request.kind,
                &request.fingerprint,
                &Value::Object(payload),
                &now,
                &request.mark_seen.then_some(now),
            ],
        )
        .await?;
    if current.is_some() {
        return Ok(AttentionTransitionResult {
            applied: true,
            current,
        });
    }
    // A shared-row writer can insert after the locked lookup missed.
    let current = tx
        .query_opt_as(
            "SELECT * FROM attention_states WHERE entry_id = $1",
            &[&request.entry_id],
        )
        .await?;
    Ok(AttentionTransitionResult {
        applied: false,
        current,
    })
}

async fn update_existing(
    tx: &Transaction<'_>,
    request: &PendingTransition,
    existing: &AttentionState,
    mut payload: Map<String, Value>,
    now: DateTime<Utc>,
) -> Result<Option<AttentionState>, TransactionError> {
    let blocked = request.state.as_deref() == Some("blocked");
    let lifecycle_key = "turn_lifecycle";
    if let Some(lifecycle) = existing
        .payload
        .get(lifecycle_key)
        .filter(|item| !item.is_null())
    {
        payload
            .entry(lifecycle_key)
            .or_insert_with(|| lifecycle.clone());
    }
    if request.state.is_none() {
        payload.retain(|key, value| key == lifecycle_key && !value.is_null());
    }
    let payload = Value::Object(payload);

    let same_episode = blocked
        && existing.state.as_deref() == Some("blocked")
        && existing.reason == request.reason
        && existing.kind == request.kind
        && existing.fingerprint == request.fingerprint;
    let unchanged_block = same_episode
        && request
            .run_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .is_none_or(|id| existing.run_id.as_deref() == Some(id))
        && request
            .session_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .is_none_or(|id| existing.session_id.as_deref() == Some(id))
        && (!request.mark_seen || existing.seen_at.is_some());
    let unchanged_clear = request.state.is_none() && existing.state.is_none() && !request.mark_seen;
    if existing.payload == payload && (unchanged_block || unchanged_clear) {
        return Ok(None);
    }

    let new_episode = (blocked && !same_episode).then(|| Uuid::new_v4().to_string());
    let attention_id = new_episode.as_deref().unwrap_or(&existing.attention_id);
    let since = if new_episode.is_some() {
        Some(now)
    } else {
        existing.since.filter(|_| blocked)
    };
    let seen_at = if request.mark_seen {
        Some(now)
    } else {
        existing.seen_at.filter(|_| blocked)
    };
    let fingerprint = if blocked {
        request.fingerprint.as_deref()
    } else {
        existing.fingerprint.as_deref()
    };

    tx.query_opt_as(
        "UPDATE attention_states
         SET run_id = $2, session_id = $3, attention_id = $4, state = $5,
             reason = $6, kind = $7, fingerprint = $8, payload = $9,
             since = $10, seen_at = $11, updated_at = $12
         WHERE entry_id = $1
           AND ($13::text IS NULL OR attention_id = $13)
           AND ($14::text IS NULL OR fingerprint = $14)
           AND ($15::jsonb IS NULL OR payload = $15)
         RETURNING *",
        &[
            &request.entry_id,
            &request.run_id.as_deref().or(existing.run_id.as_deref()),
            &request
                .session_id
                .as_deref()
                .or(existing.session_id.as_deref()),
            &attention_id,
            &request.state,
            &request.reason.as_deref().filter(|_| blocked),
            &request.kind.as_deref().filter(|_| blocked),
            &fingerprint,
            &payload,
            &since,
            &seen_at,
            &now,
            &request.expected_attention_id,
            &request.expected_fingerprint,
            &request.expected_payload,
        ],
    )
    .await
}
