use chrono::{DateTime, SecondsFormat, Utc};
use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::TransactionError;
use serde_json::json;
use uuid::Uuid;

use super::{Mailbox, Message, insert_in, queued_self_message};

impl Mailbox {
    /// Persist the completion for an unacknowledged terminal wait owned by the
    /// given waiter on the daemon's trusted machine. Returns the durable notice
    /// ID, including an exact notice already read from the mailbox.
    pub async fn write_coordination_completion(
        &self,
        wait_id: &str,
        waiter: Uuid,
        machine: Uuid,
    ) -> Result<Option<Uuid>, DomainError> {
        self.pool
            .transaction_with_local(
                Some("SET TRANSACTION ISOLATION LEVEL READ COMMITTED"),
                None,
                async |tx| -> Result<_, TransactionError> {
                    // Fence concurrent writers on the waiter before reading its wait
                    // and mailbox. A queued retry sees the previous committed notice.
                    let recipient = tx
                        .query_opt(
                            "SELECT id FROM sessions WHERE id = $1 AND machine_id = $2 FOR UPDATE",
                            &[&waiter, &machine],
                        )
                        .await?;
                    if recipient.is_none() {
                        return Ok(None);
                    }
                    let Some(wait) = tx
                        .query_opt(
                            "SELECT owner_session_id, outcome, expires_at, matched_status, message_id
                             FROM coordination_waits WHERE id = $1 AND waiter_session_id = $2
                               AND outcome <> 'waiting' AND delivered_at IS NULL FOR UPDATE",
                            &[&wait_id, &waiter],
                        )
                        .await?
                    else {
                        return Ok(None);
                    };
                    let owner: Uuid = wait.try_get("owner_session_id")?;
                    let outcome: &str = wait.try_get("outcome")?;
                    let expires_at: DateTime<Utc> = wait.try_get("expires_at")?;
                    let matched_status: Option<&str> = wait.try_get("matched_status")?;
                    let message_id: Option<&str> = wait.try_get("message_id")?;
                    let precision = if expires_at.timestamp_subsec_micros() == 0 {
                        SecondsFormat::Secs
                    } else {
                        SecondsFormat::Micros
                    };
                    let content = format!("Coordination wait {wait_id}: {outcome}");
                    let notice = queued_self_message(
                        waiter,
                        &content,
                        "completion_notification",
                        Some(json!({
                            "success": true,
                            "wait_id": wait_id,
                            "owner_session_id": owner,
                            "outcome": outcome,
                            "completed": true,
                            "notification_registered": false,
                            "expires_at": expires_at.to_rfc3339_opts(precision, false),
                            "matched_status": matched_status,
                            "message_id": message_id,
                            "completion_id": wait_id,
                            "completion_message": content,
                        })),
                    );
                    if let Some(existing) = tx
                        .query_opt(
                            "SELECT id FROM inter_session_messages
                             WHERE to_session = $1 AND from_session = $1 AND content = $2
                               AND priority = $3 AND message_type = $4 AND metadata_json = $5
                             ORDER BY sent_at, id LIMIT 1",
                            &[
                                &waiter,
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
}

impl Mailbox {
    /// Persist the coordination notice, then wake the current local waiter if
    /// that exact notice is still unread. Success confirms durable delivery.
    /// The owning worker acknowledges the wait separately.
    pub async fn deliver_coordination_completion(
        &self,
        wait_id: &str,
        waiter: Uuid,
        machine: Uuid,
    ) -> Result<bool, DomainError> {
        let Some(id) = self
            .write_coordination_completion(wait_id, waiter, machine)
            .await?
        else {
            return Ok(false);
        };

        let unread = self
            .pool
            .transaction(None, async |tx| {
                tx.query_opt_as::<Message>(
                    "SELECT message.* FROM inter_session_messages message
                     JOIN sessions recipient ON recipient.id = message.to_session
                     WHERE message.id = $1 AND recipient.id = $2 AND recipient.machine_id = $3
                       AND message.delivered_at IS NULL",
                    &[&id, &waiter, &machine],
                )
                .await
            })
            .await
            .map_err(DomainError::internal)?;

        if let Some(message) = unread
            && let Err(error) = self.dispatcher.dispatch(&[message]).await
        {
            tracing::warn!(
                target: "gobby",
                %waiter,
                error_class = error.class().as_str(),
                "Live wake failed after the coordination notice was persisted"
            );
        }
        Ok(true)
    }
}
