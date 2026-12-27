//! Completion notices for the sessions subscribed to an agent or pipeline run.

use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::{Transaction, TransactionError};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::{Mailbox, Message, insert_in, queued_self_message};

const NOTICE_TYPE: &str = "completion_notification";
const DEFAULT_CONTENT: &str = "Completion available";

impl Mailbox {
    /// Store an agent completion under the caller's fenced subscriber transaction.
    /// A legacy self-origin notice for the same recipient and run settles the subscription.
    /// The caller holds the subscriber lock, so this only protects the recipient's existence.
    pub async fn write_agent_completion_notice_in(
        tx: &Transaction<'_>,
        session: Uuid,
        run_id: Uuid,
        mut result: Map<String, Value>,
        message: &str,
    ) -> Result<(), TransactionError> {
        if tx
            .query_opt(
                "SELECT id FROM sessions WHERE id = $1 FOR KEY SHARE",
                &[&session],
            )
            .await?
            .is_none()
        {
            return Ok(());
        }
        if tx
            .query_opt(
                "SELECT 1 FROM inter_session_messages
                 WHERE to_session = $1 AND message_type = $2
                   AND from_session = to_session
                   AND COALESCE(metadata_json->>'completion_id', metadata_json->>'run_id') = $3
                 LIMIT 1",
                &[&session, &NOTICE_TYPE, &run_id.to_string()],
            )
            .await?
            .is_some()
        {
            return Ok(());
        }
        result.insert("completion_id".into(), json!(run_id));
        result.insert("completion_message".into(), json!(message));
        result.insert("wake_requested".into(), Value::Bool(true));
        let content = ["signoff_message", "continuation_prompt"]
            .into_iter()
            .filter_map(|key| result.get(key).and_then(Value::as_str))
            .chain([message])
            .find(|text| !text.is_empty())
            .unwrap_or(DEFAULT_CONTENT)
            .to_owned();
        let notice =
            queued_self_message(session, &content, NOTICE_TYPE, Some(Value::Object(result)));
        insert_in(tx, &notice).await
    }

    /// Persist the notice of one ending for one subscribed session, and return its id. An
    /// exact notice already in the mailbox, read or not, is returned and not repeated. `None`
    /// means that the session no longer exists, and nothing is written.
    ///
    /// The content is the result's `continuation_prompt`, else `message`, else a fixed text.
    /// The metadata is the result with `completion_id` and `completion_message`. The whole
    /// metadata is compared, so a resumed run's second ending is a new notice. Python matches
    /// the completion id alone (`src/gobby/storage/inter_session_messages.py:262-287`).
    pub async fn write_completion_notice(
        &self,
        session: Uuid,
        completion_id: Uuid,
        result: &Map<String, Value>,
        message: &str,
    ) -> Result<Option<Uuid>, DomainError> {
        let content = match result.get("continuation_prompt") {
            Some(Value::String(prompt)) if !prompt.is_empty() => prompt.as_str(),
            _ if !message.is_empty() => message,
            _ => DEFAULT_CONTENT,
        };
        let mut metadata = result.clone();
        metadata.insert("completion_id".to_owned(), json!(completion_id));
        metadata.insert("completion_message".to_owned(), json!(message));
        let notice =
            queued_self_message(session, content, NOTICE_TYPE, Some(Value::Object(metadata)));
        self.pool
            .transaction_with_local(
                Some("SET TRANSACTION ISOLATION LEVEL READ COMMITTED"),
                None,
                async |tx| -> Result<_, TransactionError> {
                    // Concurrent writers queue on the session row, so the second one sees the
                    // first one's committed notice.
                    let recipient = tx
                        .query_opt(
                            "SELECT id FROM sessions WHERE id = $1 FOR UPDATE",
                            &[&session],
                        )
                        .await?;
                    if recipient.is_none() {
                        return Ok(None);
                    }
                    if let Some(existing) = tx
                        .query_opt(
                            "SELECT id FROM inter_session_messages
                             WHERE to_session = $1 AND from_session = $1 AND content = $2
                               AND priority = $3 AND message_type = $4 AND metadata_json = $5
                             ORDER BY sent_at, id LIMIT 1",
                            &[
                                &session,
                                &notice.content,
                                &notice.priority,
                                &notice.message_type,
                                &notice.metadata,
                            ],
                        )
                        .await?
                    {
                        return Ok(Some(existing.try_get(0)?));
                    }
                    insert_in(tx, &notice).await?;
                    Ok(Some(notice.id))
                },
            )
            .await
            .map_err(DomainError::internal)
    }

    /// Wake the sessions of the named notices that are still unread, in one dispatch. A
    /// failure is logged and leaves the notices stored.
    pub async fn wake_completion_notices(&self, notices: &[Uuid]) {
        if notices.is_empty() {
            return;
        }
        let unread = self
            .pool
            .transaction(None, async |tx| {
                tx.query_as::<Message>(
                    "SELECT * FROM inter_session_messages
                     WHERE id = ANY($1) AND delivered_at IS NULL AND message_type = $2
                     ORDER BY array_position($1, id)",
                    &[&notices, &NOTICE_TYPE],
                )
                .await
            })
            .await
            .map_err(DomainError::internal);
        let unread = match unread {
            Ok(unread) => unread,
            Err(error) => {
                tracing::warn!(
                    target: "gobby",
                    notices = notices.len(),
                    error_class = error.class().as_str(),
                    "Completion notices could not be read for their wake"
                );
                return;
            }
        };
        if unread.is_empty() {
            return;
        }
        if let Err(error) = self.dispatcher.dispatch(&unread).await {
            tracing::warn!(
                target: "gobby",
                notices = unread.len(),
                error_class = error.class().as_str(),
                "Live wake failed after the completion notices were persisted"
            );
        }
    }
}
