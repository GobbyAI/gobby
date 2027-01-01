//! Shared mailbox row model and transactional storage.

use std::collections::HashSet;
use std::sync::Arc;

use chrono::{DateTime, TimeDelta, Utc};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::{FromRow, Pool, RowError, Transaction, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_sessions::events::StatusEffects;
use serde_json::{Value, json};
use tokio_postgres::Row;
use uuid::Uuid;

use super::admission::SendFailure;
use super::attachments::{self, AttachmentDraft};

mod completion;
mod coordination;
pub mod provider_resume;

const ZOMBIE_TTL_HOURS: i64 = 48;

#[derive(Clone, Debug, PartialEq)]
pub struct Message {
    pub id: Uuid,
    pub from_session: Uuid,
    pub to_session: Uuid,
    pub content: String,
    pub priority: String,
    pub sent_at: DateTime<Utc>,
    pub message_type: String,
    pub metadata: Option<Value>,
    pub delivered_at: Option<DateTime<Utc>>,
}

/// Direction of read-only mailbox history for an authorized session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HistoryDirection {
    Inbox,
    Sent,
    All,
}

impl HistoryDirection {
    pub fn parse(direction: &str) -> Result<Self, DomainError> {
        match direction.trim().to_ascii_lowercase().as_str() {
            "all" => Ok(Self::All),
            "inbox" | "received" => Ok(Self::Inbox),
            "sent" => Ok(Self::Sent),
            _ => Err(DomainError::new(
                DomainErrorClass::Validation,
                format!(
                    "Invalid direction '{direction}'. Expected one of: all, inbox, received, sent"
                ),
            )),
        }
    }
}

/// Page and filters for the storage-layer history query.
#[derive(Clone, Copy, Debug)]
pub struct HistoryQuery<'a> {
    pub direction: HistoryDirection,
    pub undelivered_only: bool,
    pub message_type: Option<&'a str>,
    pub limit: u64,
    pub offset: u64,
}

/// Trusted recovery facts from a daemon-held run, never a tool caller.
pub struct AgentRecoveryNotice<'a> {
    pub child_session_id: Uuid,
    pub parent_session_id: Uuid,
    pub run_id: Uuid,
    pub content: &'a str,
    pub event: &'a str,
    pub dedupe_key: Option<&'a str>,
}

/// Correlated live-wake result. The backend owns the channel-specific detail.
#[derive(Clone, Debug, PartialEq)]
pub struct WakeOutcome {
    pub message_id: Uuid,
    pub session_id: Uuid,
    pub delivered: bool,
    pub details: Value,
}

/// A committed notice row and whether mailbox delivery already satisfied its wake.
pub struct NoticeRecipient {
    pub message_id: Uuid,
    pub session_id: Uuid,
    pub mailbox_consumed: bool,
}

/// The parts of a notice send that remain known if its dispatch wait is cancelled.
#[derive(Default)]
pub struct NoticeWakeProgress {
    recipients: Vec<NoticeRecipient>,
}

impl NoticeWakeProgress {
    pub fn recipients(&self) -> &[NoticeRecipient] {
        &self.recipients
    }
}

/// The committed wake dispatch port, backed by the worker until terminal takeover.
pub trait WakeDispatcher: Send + Sync {
    fn dispatch<'a>(
        &'a self,
        messages: &'a [Message],
    ) -> BoxFut<'a, Result<Vec<WakeOutcome>, DomainError>>;
}

/// In-process mailbox service; external sender and recipient admission is separate.
pub struct Mailbox {
    pool: Arc<Pool>,
    dispatcher: Arc<dyn WakeDispatcher>,
}

#[derive(Clone, Copy)]
pub struct HandoffContinuationTarget<'a> {
    pub session_id: Uuid,
    pub machine_id: Uuid,
    pub project_id: Uuid,
    pub source: &'a str,
    pub external_id: &'a str,
}

pub(crate) struct BackFence<'a> {
    pub(crate) sender: Uuid,
    pub(crate) generation_started_at: DateTime<Utc>,
    pub(crate) hold_content: &'a str,
    pub(crate) is_stopping: &'a (dyn Fn() -> bool + Sync),
}

enum PersistError {
    Database(TransactionError),
    BackSuperseded,
}

impl From<TransactionError> for PersistError {
    fn from(error: TransactionError) -> Self {
        Self::Database(error)
    }
}

impl Mailbox {
    pub fn new(pool: Arc<Pool>, dispatcher: Arc<dyn WakeDispatcher>) -> Self {
        Self { pool, dispatcher }
    }

    pub(crate) fn pool(&self) -> &Pool {
        &self.pool
    }

    pub async fn get(&self, id: Uuid) -> Result<Option<Message>, DomainError> {
        self.pool
            .transaction(None, async |tx| get_in(tx, id).await)
            .await
            .map_err(DomainError::internal)
    }

    /// Read history for a daemon-validated session. Never acknowledges delivery.
    /// The caller must establish authorization to read this session's mailbox.
    pub async fn history(
        &self,
        session_id: Uuid,
        query: HistoryQuery<'_>,
    ) -> Result<Vec<Message>, DomainError> {
        let limit = i64::try_from(query.limit).map_err(|_| {
            DomainError::new(DomainErrorClass::Validation, "history limit exceeds i64")
        })?;
        let offset = i64::try_from(query.offset).map_err(|_| {
            DomainError::new(DomainErrorClass::Validation, "history offset exceeds i64")
        })?;
        let inbox = query.direction != HistoryDirection::Sent;
        let sent = query.direction != HistoryDirection::Inbox;
        self.pool
            .transaction(None, async |tx| {
                tx.query_as::<Message>(
                    "SELECT * FROM inter_session_messages
                     WHERE (($2 AND to_session = $1) OR ($3 AND from_session = $1))
                       AND (NOT $4 OR delivered_at IS NULL)
                       AND ($5::text IS NULL OR message_type = $5)
                     ORDER BY sent_at DESC LIMIT $6 OFFSET $7",
                    &[
                        &session_id,
                        &inbox,
                        &sent,
                        &query.undelivered_only,
                        &query.message_type,
                        &limit,
                        &offset,
                    ],
                )
                .await
            })
            .await
            .map_err(DomainError::internal)
    }

    pub async fn pending(&self, session_id: Uuid) -> Result<Vec<Message>, DomainError> {
        read_pending(&self.pool, session_id).await
    }

    pub async fn pending_count(&self, session_id: Uuid) -> Result<u64, DomainError> {
        let count = self
            .pool
            .transaction(None, async |tx| pending_count_in(tx, session_id).await)
            .await
            .map_err(DomainError::internal)?;
        u64::try_from(count).map_err(DomainError::internal)
    }

    pub async fn has_pending(&self, session_id: Uuid) -> Result<bool, DomainError> {
        self.pool
            .transaction(None, async |tx| has_pending_in(tx, session_id).await)
            .await
            .map_err(DomainError::internal)
    }

    pub async fn latest_from_sender(
        &self,
        session_id: Uuid,
    ) -> Result<Option<Message>, DomainError> {
        self.pool
            .transaction(None, async |tx| latest_from_sender_in(tx, session_id).await)
            .await
            .map_err(DomainError::internal)
    }

    pub async fn pending_wakes(&self, session_id: Uuid) -> Result<Vec<Message>, DomainError> {
        self.pool
            .transaction(None, async |tx| pending_wakes_in(tx, session_id).await)
            .await
            .map_err(DomainError::internal)
    }

    /// Replay wake intent from the native status writer's post-commit sink.
    /// The dispatcher must run its usual live eligibility checks. The session
    /// can change again after this read, and replay does not acknowledge messages.
    pub async fn replay_committed_status(
        &self,
        effects: &StatusEffects,
        dispatch_live_wake: impl AsyncFnOnce(Uuid) -> Result<(), DomainError>,
    ) -> Result<(), DomainError> {
        let Some(transition) = &effects.transition else {
            return Ok(());
        };
        if !matches!(transition.status.as_str(), "idle" | "paused" | "waiting") {
            return Ok(());
        }
        let recipient = transition.session_id;
        let has_wake = self
            .pool
            .transaction(None, async |tx| -> Result<bool, TransactionError> {
                Ok(tx
                    .query_opt(
                        "SELECT 1 FROM sessions
                         WHERE id = $1 AND status = $2 AND EXISTS (
                             SELECT 1 FROM inter_session_messages
                             WHERE to_session = $1 AND delivered_at IS NULL
                               AND metadata_json ->> 'wake_requested' = 'true'
                         )",
                        &[&recipient, &transition.status],
                    )
                    .await?
                    .is_some())
            })
            .await
            .map_err(DomainError::internal)?;
        if has_wake {
            dispatch_live_wake(recipient).await?;
        }
        Ok(())
    }

    pub async fn wake_recipients(&self) -> Result<Vec<Uuid>, DomainError> {
        self.pool
            .transaction(None, async |tx| wake_recipients_in(tx).await)
            .await
            .map_err(DomainError::internal)
    }

    pub async fn delete_delivered_before(
        &self,
        cutoff: DateTime<Utc>,
        limit: u64,
    ) -> Result<u64, DomainError> {
        let limit = i64::try_from(limit).map_err(|_| {
            DomainError::new(DomainErrorClass::Validation, "retention limit exceeds i64")
        })?;
        self.pool
            .transaction(None, async |tx| {
                delete_delivered_before_in(tx, cutoff, limit).await
            })
            .await
            .map_err(DomainError::internal)
    }

    pub async fn expire_zombies(
        &self,
        now: DateTime<Utc>,
        cutoff: DateTime<Utc>,
    ) -> Result<u64, DomainError> {
        self.pool
            .transaction(None, async |tx| expire_zombies_in(tx, now, cutoff).await)
            .await
            .map_err(DomainError::internal)
    }

    /// Queue a fallback only while the target still belongs to the settled terminal scope.
    pub async fn write_handoff_continuation(
        &self,
        target: HandoffContinuationTarget<'_>,
        prompt: &str,
        attempt_id: Option<&str>,
    ) -> Result<Option<Uuid>, DomainError> {
        let row = queued_self_message(
            target.session_id,
            prompt,
            "handoff_continuation",
            Some(json!({"attempt_id": attempt_id, "compact_continuation": true})),
        );
        self.pool
            .transaction(None, async |tx| -> Result<_, TransactionError> {
                let locked = tx
                    .query_opt(
                        "SELECT 1 FROM sessions
                          WHERE id = $1 AND machine_id = $2 AND project_id = $3 AND source = $4
                            AND external_id = $5 AND session_type = 'terminal'
                            AND status NOT IN ('deleted', 'expired') FOR UPDATE",
                        &[
                            &target.session_id,
                            &target.machine_id,
                            &target.project_id,
                            &target.source,
                            &target.external_id,
                        ],
                    )
                    .await?;
                if locked.is_none() {
                    return Ok(None);
                }
                insert_in(tx, &row).await?;
                Ok(Some(row.id))
            })
            .await
            .map_err(DomainError::internal)
    }

    pub async fn write_command_result(
        &self,
        session_id: Uuid,
        content: &str,
        metadata: Value,
    ) -> Result<Uuid, DomainError> {
        if metadata.get("wake_requested").is_some() {
            return Err(DomainError::new(
                DomainErrorClass::Validation,
                "command result metadata contains reserved wake_requested key",
            ));
        }
        self.write_queued_self_message(
            session_id,
            content,
            "command_result",
            (!metadata.is_null()).then_some(metadata),
        )
        .await
    }

    async fn write_queued_self_message(
        &self,
        session_id: Uuid,
        content: &str,
        message_type: &str,
        metadata: Option<Value>,
    ) -> Result<Uuid, DomainError> {
        let row = queued_self_message(session_id, content, message_type, metadata);
        self.pool
            .transaction(None, async |tx| insert_in(tx, &row).await)
            .await
            .map_err(DomainError::internal)?;
        Ok(row.id)
    }

    /// Queue a recovery notice from daemon-held run facts. Returns whether inserted.
    pub async fn write_agent_recovery(
        &self,
        notice: AgentRecoveryNotice<'_>,
    ) -> Result<bool, DomainError> {
        let mut payload = format!("{{\"child_session_id\": \"{}\", ", notice.child_session_id);
        if let Some(key) = notice.dedupe_key {
            payload.push_str(&format!("\"dedupe_key\": {}, ", python_json_string(key)?));
        }
        payload.push_str(&format!(
            "\"event\": {}, \"run_id\": \"{}\"}}",
            python_json_string(notice.event)?,
            notice.run_id
        ));
        let id = match notice.dedupe_key {
            Some(_) => Uuid::new_v5(
                &Uuid::NAMESPACE_URL,
                format!(
                    "gobby:agent-recovery:{}:{payload}",
                    notice.parent_session_id
                )
                .as_bytes(),
            ),
            None => Uuid::new_v4(),
        };
        let metadata: Value = serde_json::from_str(&payload).map_err(DomainError::internal)?;
        let row = Message {
            id,
            from_session: notice.child_session_id,
            to_session: notice.parent_session_id,
            content: notice.content.to_owned(),
            priority: "normal".to_owned(),
            sent_at: Utc::now(),
            message_type: "agent_recovery".to_owned(),
            metadata: Some(metadata),
            delivered_at: None,
        };
        self.pool
            .transaction(None, async |tx| {
                if notice.dedupe_key.is_none() {
                    insert_in(tx, &row).await?;
                    return Ok(true);
                }
                let inserted = tx
                    .execute(
                        "INSERT INTO inter_session_messages
                        (id, from_session, to_session, content, priority, sent_at,
                         message_type, metadata_json, delivered_at)
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
                     ON CONFLICT (id) DO NOTHING",
                        &[
                            &row.id,
                            &row.from_session,
                            &row.to_session,
                            &row.content,
                            &row.priority,
                            &row.sent_at,
                            &row.message_type,
                            &row.metadata,
                            &row.delivered_at,
                        ],
                    )
                    .await?;
                Ok::<_, TransactionError>(inserted == 1)
            })
            .await
            .map_err(DomainError::internal)
    }

    /// Queue an expiry notice using daemon-held run and expiry facts only.
    pub async fn write_capability_expiry(
        &self,
        child_session_id: Uuid,
        parent_session_id: Uuid,
        run_id: Uuid,
        expiry: i64,
    ) -> Result<bool, DomainError> {
        let content = format!(
            "Managed capability for run {run_id} expired at {expiry} and could not be renewed; \
             this seat cannot refresh its Gobby access."
        );
        let dedupe_key = expiry.to_string();
        self.write_agent_recovery(AgentRecoveryNotice {
            child_session_id,
            parent_session_id,
            run_id,
            content: &content,
            event: "capability_expired",
            dedupe_key: Some(&dedupe_key),
        })
        .await
    }

    /// Persist already-resolved rows atomically, then dispatch committed wakes.
    pub(crate) async fn persist_and_dispatch(
        &self,
        messages: &[Message],
    ) -> Result<Vec<WakeOutcome>, SendFailure> {
        self.persist_and_dispatch_with_attachment(messages, None)
            .await
    }

    /// Persist already admitted messages and their optional document before wake dispatch.
    pub(crate) async fn persist_and_dispatch_with_attachment(
        &self,
        messages: &[Message],
        attachment: Option<&AttachmentDraft<'_>>,
    ) -> Result<Vec<WakeOutcome>, SendFailure> {
        Ok(self
            .persist_and_dispatch_inner(messages, attachment, None)
            .await?
            .unwrap_or_default())
    }

    pub(crate) async fn persist_and_dispatch_inner(
        &self,
        messages: &[Message],
        attachment: Option<&AttachmentDraft<'_>>,
        back_fence: Option<BackFence<'_>>,
    ) -> Result<Option<Vec<WakeOutcome>>, SendFailure> {
        self.persist_and_dispatch_observed(messages, attachment, back_fence, None)
            .await
    }

    pub(crate) async fn persist_and_dispatch_observed(
        &self,
        messages: &[Message],
        attachment: Option<&AttachmentDraft<'_>>,
        back_fence: Option<BackFence<'_>>,
        mut notice: Option<&mut NoticeWakeProgress>,
    ) -> Result<Option<Vec<WakeOutcome>>, SendFailure> {
        let persisted = self
            .pool
            .transaction(None, async |tx| {
                if let Some(fence) = &back_fence {
                    // Fence HOLD before our inserts take the trigger's NO KEY UPDATE lock.
                    // Upgrading afterward could deadlock with HOLD's foreign-key KEY SHARE.
                    tx.query_one(
                        "SELECT id FROM sessions WHERE id = $1 FOR UPDATE",
                        &[&fence.sender],
                    )
                    .await?;
                }
                for message in messages {
                    insert_in(tx, message).await?;
                    if let Some(draft) = attachment {
                        attachments::insert_in(tx, message.id, draft).await?;
                    }
                }
                if let Some(fence) = back_fence {
                    // Python HOLD takes key-share on the same sender through its FK.
                    // A HOLD that won that lock is visible to this fresh statement.
                    let held = tx
                        .query_one(
                            "SELECT EXISTS (SELECT 1 FROM inter_session_messages
                         WHERE from_session = $1 AND message_type = 'daemon_notice'
                           AND sent_at >= $2 AND content = $3)",
                            &[
                                &fence.sender,
                                &fence.generation_started_at,
                                &fence.hold_content,
                            ],
                        )
                        .await?
                        .get::<_, bool>(0);
                    if held || (fence.is_stopping)() {
                        return Err(PersistError::BackSuperseded);
                    }
                }
                Ok::<_, PersistError>(())
            })
            .await;
        match persisted {
            Ok(()) => {
                if let Some(progress) = notice.as_deref_mut() {
                    progress.recipients = messages
                        .iter()
                        .map(|message| NoticeRecipient {
                            message_id: message.id,
                            session_id: message.to_session,
                            mailbox_consumed: false,
                        })
                        .collect();
                }
                Ok(Some(
                    self.dispatch_mailbox_wakes_observed(messages, notice)
                        .await?,
                ))
            }
            Err(PersistError::BackSuperseded) => Ok(None),
            Err(PersistError::Database(error)) => Err(SendFailure::Database(error)),
        }
    }

    /// Re-read authoritative committed rows before dispatching owed wakes.
    pub async fn dispatch_mailbox_wakes(
        &self,
        messages: &[Message],
    ) -> Result<Vec<WakeOutcome>, DomainError> {
        self.dispatch_mailbox_wakes_observed(messages, None).await
    }

    async fn dispatch_mailbox_wakes_observed(
        &self,
        messages: &[Message],
        notice: Option<&mut NoticeWakeProgress>,
    ) -> Result<Vec<WakeOutcome>, DomainError> {
        if messages.is_empty() {
            return Ok(Vec::new());
        }
        let ids: Vec<_> = messages.iter().map(|message| message.id).collect();
        let owed = self
            .pool
            .transaction(None, async |tx| {
                tx.query_as::<Message>(
                    "SELECT * FROM inter_session_messages
                     WHERE id = ANY($1) AND delivered_at IS NULL
                       AND metadata_json ->> 'wake_requested' = 'true'
                     ORDER BY array_position($1, id)",
                    &[&ids],
                )
                .await
            })
            .await
            .map_err(DomainError::internal)?;
        if let Some(progress) = notice {
            let owed_ids: HashSet<_> = owed.iter().map(|message| message.id).collect();
            for recipient in &mut progress.recipients {
                recipient.mailbox_consumed = !owed_ids.contains(&recipient.message_id);
            }
        }
        if owed.is_empty() {
            return Ok(Vec::new());
        }
        match self.dispatcher.dispatch(&owed).await {
            Ok(outcomes) => Ok(outcomes),
            Err(_) => Ok(owed
                .iter()
                .map(|message| WakeOutcome {
                    message_id: message.id,
                    session_id: message.to_session,
                    delivered: false,
                    details: json!({"error_code": "wake_dispatch_failed"}),
                })
                .collect()),
        }
    }
}

fn queued_self_message(
    session_id: Uuid,
    content: &str,
    message_type: &str,
    metadata: Option<Value>,
) -> Message {
    Message {
        id: Uuid::new_v4(),
        from_session: session_id,
        to_session: session_id,
        content: content.to_owned(),
        priority: "normal".to_owned(),
        sent_at: Utc::now(),
        message_type: message_type.to_owned(),
        metadata,
        delivered_at: None,
    }
}

// Python json.dumps defaults to ensure_ascii=True; UUID5 hashes these exact bytes.
fn python_json_string(value: &str) -> Result<String, DomainError> {
    let encoded = serde_json::to_string(value).map_err(DomainError::internal)?;
    let mut result = String::with_capacity(encoded.len());
    for ch in encoded.chars() {
        if ch.is_ascii() && ch != '\u{7f}' {
            result.push(ch);
        } else {
            let mut units = [0; 2];
            for unit in ch.encode_utf16(&mut units) {
                result.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    Ok(result)
}

impl FromRow for Message {
    fn from_row(row: &Row) -> Result<Self, RowError> {
        Ok(Self {
            id: row.try_get("id")?,
            from_session: row.try_get("from_session")?,
            to_session: row.try_get("to_session")?,
            content: row.try_get("content")?,
            priority: row.try_get("priority")?,
            sent_at: row.try_get("sent_at")?,
            message_type: row.try_get("message_type")?,
            metadata: row.try_get("metadata_json")?,
            delivered_at: row.try_get("delivered_at")?,
        })
    }
}

/// Queue an inter-session message under the active write fence without dispatching a wake.
pub async fn store_without_wake_fenced(
    pool: &Pool,
    from: Uuid,
    to: Uuid,
    content: &str,
) -> Result<(), TransactionError> {
    let message = Message {
        to_session: to,
        ..queued_self_message(from, content, "message", None)
    };
    let stored = pool
        .fenced_transaction(None, async |tx| insert_in(tx, &message).await)
        .await;
    if matches!(
        stored,
        Err(TransactionError::IndeterminateCommit(_) | TransactionError::IndeterminateCommitTimeout)
    ) {
        // The write may have committed. Probe the same ID and never repeat the insert.
        match pool
            .read_snapshot(async |tx| get_in(tx, message.id).await)
            .await
        {
            Ok(Some(_)) => return Ok(()),
            Ok(None) => {}
            Err(error) => tracing::warn!(
                class = error.log_class(),
                "could not confirm inter-session message storage"
            ),
        }
    }
    stored
}

/// Queue an admitted WebSocket message for delivery on a later hook.
pub async fn queue_web_chat_in(
    tx: &Transaction<'_>,
    from: Uuid,
    to: Uuid,
    content: &str,
) -> Result<Uuid, TransactionError> {
    let message = Message {
        to_session: to,
        ..queued_self_message(from, content, "web_chat", None)
    };
    insert_in(tx, &message).await?;
    Ok(message.id)
}

/// Insert one already-resolved mailbox row in the caller's transaction.
pub(crate) async fn insert_in(
    tx: &Transaction<'_>,
    message: &Message,
) -> Result<(), TransactionError> {
    tx.execute(
        "INSERT INTO inter_session_messages
            (id, from_session, to_session, content, priority, sent_at,
             message_type, metadata_json, delivered_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
        &[
            &message.id,
            &message.from_session,
            &message.to_session,
            &message.content,
            &message.priority,
            &message.sent_at,
            &message.message_type,
            &message.metadata,
            &message.delivered_at,
        ],
    )
    .await?;
    Ok(())
}

/// Read a stored row for trusted in-process callers. External admission is separate.
pub async fn get_in(tx: &Transaction<'_>, id: Uuid) -> Result<Option<Message>, TransactionError> {
    tx.query_opt_as::<Message>(
        "SELECT id, from_session, to_session, content, priority, sent_at,
                message_type, metadata_json, delivered_at
         FROM inter_session_messages WHERE id = $1",
        &[&id],
    )
    .await
}

/// Read the recipient's pending mailbox without acknowledging its messages.
pub async fn read_pending(pool: &Pool, session_id: Uuid) -> Result<Vec<Message>, DomainError> {
    pool.transaction(None, async |tx| pending_in(tx, session_id).await)
        .await
        .map_err(DomainError::internal)
}

/// Return the supplied IDs that still belong to the recipient's pending mailbox.
pub async fn pending_ids_in(
    tx: &Transaction<'_>,
    session_id: Uuid,
    ids: &[Uuid],
) -> Result<Vec<Uuid>, TransactionError> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let rows = tx
        .query(
            "SELECT id FROM inter_session_messages
             WHERE to_session = $1 AND delivered_at IS NULL AND id = ANY($2::uuid[])",
            &[&session_id, &ids],
        )
        .await?;
    Ok(rows.into_iter().map(|row| row.get(0)).collect())
}

/// Pending mailbox in send order, with ID breaking equal timestamps.
pub(crate) async fn pending_in(
    tx: &Transaction<'_>,
    session_id: Uuid,
) -> Result<Vec<Message>, TransactionError> {
    tx.query_as::<Message>(
        "SELECT * FROM inter_session_messages
         WHERE to_session = $1 AND delivered_at IS NULL
         ORDER BY sent_at ASC, id ASC",
        &[&session_id],
    )
    .await
}

/// The number of messages pending for the recipient.
pub async fn pending_count_in(
    tx: &Transaction<'_>,
    session_id: Uuid,
) -> Result<i64, TransactionError> {
    let row = tx
        .query_one(
            "SELECT COUNT(*) FROM inter_session_messages
             WHERE to_session = $1 AND delivered_at IS NULL",
            &[&session_id],
        )
        .await?;
    Ok(row.try_get(0).map_err(RowError::from)?)
}

/// Whether any message is pending for the recipient.
pub async fn has_pending_in(
    tx: &Transaction<'_>,
    session_id: Uuid,
) -> Result<bool, TransactionError> {
    Ok(tx
        .query_opt(
            "SELECT 1 FROM inter_session_messages
             WHERE to_session = $1 AND delivered_at IS NULL LIMIT 1",
            &[&session_id],
        )
        .await?
        .is_some())
}

pub(crate) async fn pending_wakes_in(
    tx: &Transaction<'_>,
    session_id: Uuid,
) -> Result<Vec<Message>, TransactionError> {
    tx.query_as::<Message>(
        "SELECT * FROM inter_session_messages
         WHERE to_session = $1 AND delivered_at IS NULL
           AND metadata_json ->> 'wake_requested' = 'true'
         ORDER BY sent_at ASC, id ASC",
        &[&session_id],
    )
    .await
}

pub(crate) async fn wake_recipients_in(
    tx: &Transaction<'_>,
) -> Result<Vec<Uuid>, TransactionError> {
    let rows = tx
        .query(
            "SELECT to_session, MIN(sent_at) AS first_sent_at
             FROM inter_session_messages
             WHERE delivered_at IS NULL
               AND metadata_json ->> 'wake_requested' = 'true'
             GROUP BY to_session ORDER BY first_sent_at ASC, to_session ASC",
            &[],
        )
        .await?;
    Ok(rows
        .iter()
        .map(|row| row.try_get("to_session").map_err(RowError::from))
        .collect::<Result<Vec<_>, _>>()?)
}

pub(crate) async fn latest_from_sender_in(
    tx: &Transaction<'_>,
    session_id: Uuid,
) -> Result<Option<Message>, TransactionError> {
    tx.query_opt_as::<Message>(
        "SELECT * FROM inter_session_messages WHERE from_session = $1
         ORDER BY sent_at DESC, id DESC LIMIT 1",
        &[&session_id],
    )
    .await
}

/// Delete a bounded, oldest-first batch of delivered messages under the active write fence.
pub async fn delete_delivered_before_fenced(
    pool: &Pool,
    cutoff: DateTime<Utc>,
    limit: i64,
) -> Result<u64, TransactionError> {
    pool.fenced_transaction(None, async |tx| {
        delete_delivered_before_in(tx, cutoff, limit).await
    })
    .await
}

/// Expire zombie messages under the active write fence using the transaction's clock.
pub async fn expire_zombies_fenced(pool: &Pool) -> Result<u64, TransactionError> {
    pool.fenced_transaction(None, async |tx| {
        let now: DateTime<Utc> = tx.query_one("SELECT CURRENT_TIMESTAMP", &[]).await?.get(0);
        expire_zombies_in(tx, now, now - TimeDelta::hours(ZOMBIE_TTL_HOURS)).await
    })
    .await
}

/// Remove a bounded oldest-first batch, never deleting pending messages.
pub(crate) async fn delete_delivered_before_in(
    tx: &Transaction<'_>,
    cutoff: DateTime<Utc>,
    limit: i64,
) -> Result<u64, TransactionError> {
    tx.execute(
        "DELETE FROM inter_session_messages WHERE id IN (
             SELECT id FROM inter_session_messages WHERE delivered_at < $1
             ORDER BY delivered_at ASC, id ASC LIMIT $2
         )",
        &[&cutoff, &limit],
    )
    .await
}

/// Mark old dead-recipient messages delivered; their normal retention follows.
pub(crate) async fn expire_zombies_in(
    tx: &Transaction<'_>,
    now: DateTime<Utc>,
    cutoff: DateTime<Utc>,
) -> Result<u64, TransactionError> {
    tx.execute(
        "UPDATE inter_session_messages SET delivered_at = $1
         WHERE delivered_at IS NULL AND to_session IN (
             SELECT id FROM sessions WHERE status IN ('closed', 'expired')
               AND COALESCE(updated_at, created_at) < $2
         )",
        &[&now, &cutoff],
    )
    .await
}

/// Read deliveries selected from the daemon caller's authorized communication rows.
/// This transaction-local helper is not a route or an authorization check.
pub async fn deliveries_in(
    tx: &Transaction<'_>,
    ids: &[Uuid],
) -> Result<Vec<Message>, TransactionError> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    tx.query_as::<Message>(
        "SELECT id, from_session, to_session, content, priority, sent_at,
                message_type, metadata_json, delivered_at
         FROM inter_session_messages WHERE id = ANY($1)",
        &[&ids],
    )
    .await
}

/// Close a delivery selected from the daemon caller's authorized communication rows.
/// The caller owns authorization and the surrounding transaction.
pub async fn close_delivery_in(tx: &Transaction<'_>, id: Uuid) -> Result<bool, TransactionError> {
    let changed = tx
        .execute(
            "UPDATE inter_session_messages SET delivered_at = now()
             WHERE id = $1 AND delivered_at IS NULL",
            &[&id],
        )
        .await?;
    Ok(changed == 1)
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod attachment_send_tests;
