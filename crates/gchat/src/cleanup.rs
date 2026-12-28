//! Owner attachment cleanup before a local history DELETE, as Python's
//! `cleanup_conversation_attachments(terminal=True)` runs it.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError, Weak};

use gobby_core::postgres_pool::{LockTarget, Pool, Transaction, TransactionError};
use gobby_projects::attachments::cleanup::{
    AttachmentOwner, CleanupError, CleanupScope, remove_owned_attachment,
};
use gobby_projects::attachments::namespace::AttachmentNamespace;
use tokio::sync::{Mutex as AsyncMutex, Notify, OwnedMutexGuard};
use uuid::Uuid;

/// A fixture can insert this request extension to observe an actual wait for another DELETE.
#[doc(hidden)]
#[derive(Clone)]
pub struct HistoryDeleteWaitObserver(pub Arc<Notify>);

/// Keep the two phases of local native history DELETE ordered for each conversation.
#[derive(Default)]
pub(crate) struct HistoryDeleteLocks(Mutex<HashMap<String, Weak<AsyncMutex<()>>>>);

impl HistoryDeleteLocks {
    pub(crate) async fn lock(
        &self,
        conversation: &str,
        observer: Option<&HistoryDeleteWaitObserver>,
    ) -> OwnedMutexGuard<()> {
        let lock = {
            let mut locks = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            locks.retain(|_, lock| lock.strong_count() > 0);
            if let Some(lock) = locks.get(conversation).and_then(Weak::upgrade) {
                lock
            } else {
                let lock = Arc::new(AsyncMutex::new(()));
                locks.insert(conversation.to_owned(), Arc::downgrade(&lock));
                lock
            }
        };
        if let Some(observer) = observer {
            match Arc::clone(&lock).try_lock_owned() {
                Ok(guard) => return guard,
                Err(_) => observer.0.notify_one(),
            }
        }
        lock.lock_owned().await
    }
}

/// Python's `ChatAttachmentMutation`: fence changes serialize with every attachment mutation.
pub struct ChatAttachmentMutation;

impl LockTarget for ChatAttachmentMutation {
    fn priority(&self) -> i32 {
        900
    }

    fn keys(&self) -> Vec<String> {
        vec!["chat_attachment_mutation".to_owned()]
    }
}

/// Clear history after the caller has taken the attachment mutation lock and
/// locked the authorized chat session. The fence row stays locked until commit.
pub async fn clear_history_in(
    tx: &Transaction<'_>,
    session: Uuid,
    project: Uuid,
) -> Result<Option<Vec<Uuid>>, TransactionError> {
    let conversation = session.to_string();
    tx.execute(
        "INSERT INTO chat_attachment_cleanup_fences (scope_kind, scope_id, state)
         VALUES ('conversation', $1, 'idle') ON CONFLICT (scope_kind, scope_id) DO NOTHING",
        &[&conversation],
    )
    .await?;
    let available = tx
        .execute(
            "UPDATE chat_attachment_cleanup_fences
         SET state = 'idle', token = NULL, owner = NULL, claimed_at = NULL
         WHERE scope_kind = 'conversation' AND scope_id = $1
           AND (state = 'idle' OR (state = 'active' AND
                claimed_at < clock_timestamp() - interval '60 seconds'))",
            &[&conversation],
        )
        .await?;
    if available == 0 {
        return Ok(None);
    }

    // Preserve the binding used by post-commit cleanup after the messages go away.
    tx.execute(
        "UPDATE chat_attachments SET conversation_id = $1
         WHERE project_id = $2 AND conversation_id IS NULL
           AND (target_session_id IS NULL OR target_session_id = $3)
           AND message_id IN (SELECT id::text FROM chat_messages WHERE conversation_id = $1)",
        &[&conversation, &project, &session],
    )
    .await?;
    let attachments = tx
        .query(
            "SELECT id FROM chat_attachments WHERE project_id = $2
           AND (target_session_id IS NULL OR target_session_id = $3)
           AND (conversation_id = $1 OR (conversation_id IS NULL AND target_session_id = $3))",
            &[&conversation, &project, &session],
        )
        .await?;
    tx.execute(
        "DELETE FROM chat_messages WHERE conversation_id = $1",
        &[&conversation],
    )
    .await?;
    Ok(Some(
        attachments
            .iter()
            .map(|row| row.try_get(0))
            .collect::<Result<_, _>>()?,
    ))
}

/// Remove the conversation's bound and message-linked attachments under its cleanup fence,
/// then leave the fence terminal. Nothing is touched without a files home, or when the fence
/// is already active or terminal. Each candidate is tried once; one whose files cannot be
/// opened keeps its row and bytes, its claim released, and the others continue.
pub(crate) async fn conversation(
    pool: &Pool,
    files_home: Option<&Path>,
    namespace: AttachmentNamespace,
    conversation_id: &str,
) -> Result<(), CleanupError> {
    if files_home.is_none() {
        return Ok(());
    }
    let token = Uuid::new_v4();
    if !acquire(pool, conversation_id, token).await? {
        return Ok(());
    }
    let owner = AttachmentOwner {
        pool,
        files_home,
        namespace,
    };
    for (id, project_id) in candidates(pool, conversation_id).await? {
        let scope = CleanupScope::Conversation { conversation_id };
        match remove_owned_attachment(&owner, id, project_id, scope).await {
            Ok(_) | Err(CleanupError::Files(_)) => {}
            Err(error) => return Err(error),
        }
    }
    finish(pool, conversation_id, token).await?;
    Ok(())
}

/// `acquire_cleanup_fence` without expired-fence reclaim: only an idle fence is taken.
async fn acquire(pool: &Pool, conversation: &str, token: Uuid) -> Result<bool, TransactionError> {
    pool.transaction(Some(&ChatAttachmentMutation), async |txn| {
        txn.execute(
            "INSERT INTO chat_attachment_cleanup_fences (scope_kind, scope_id, state)
             VALUES ('conversation', $1, 'idle') ON CONFLICT (scope_kind, scope_id) DO NOTHING",
            &[&conversation],
        )
        .await?;
        let state: String = txn
            .query_one(
                "SELECT state FROM chat_attachment_cleanup_fences
                 WHERE scope_kind = 'conversation' AND scope_id = $1 FOR UPDATE",
                &[&conversation],
            )
            .await?
            .try_get(0)
            .map_err(TransactionError::from)?;
        if state != "idle" {
            return Ok(false);
        }
        txn.execute(
            "UPDATE chat_attachment_cleanup_fences
             SET token = $2, owner = 'cleanup', claimed_at = clock_timestamp(), state = 'active'
             WHERE scope_kind = 'conversation' AND scope_id = $1",
            &[&conversation, &token],
        )
        .await?;
        Ok(true)
    })
    .await
}

/// `list_attachments_for_conversations` for one conversation.
async fn candidates(
    pool: &Pool,
    conversation: &str,
) -> Result<Vec<(Uuid, Uuid)>, TransactionError> {
    pool.transaction(None, async |txn| {
        let rows = txn
            .query(
                "SELECT id, project_id FROM chat_attachments
                 WHERE conversation_id = $1 OR message_id IN (
                     SELECT id::text FROM chat_messages WHERE conversation_id = $1
                 )",
                &[&conversation],
            )
            .await?;
        rows.iter()
            .map(|row| -> Result<(Uuid, Uuid), TransactionError> {
                Ok((row.try_get(0)?, row.try_get(1)?))
            })
            .collect()
    })
    .await
}

/// `finish_cleanup_fence(terminal=True)`, limited to the fence this request acquired.
async fn finish(pool: &Pool, conversation: &str, token: Uuid) -> Result<(), TransactionError> {
    pool.transaction(Some(&ChatAttachmentMutation), async |txn| {
        txn.execute(
            "UPDATE chat_attachment_cleanup_fences
             SET token = NULL, owner = NULL, claimed_at = NULL, state = 'terminal'
             WHERE scope_kind = 'conversation' AND scope_id = $1 AND token = $2",
            &[&conversation, &token],
        )
        .await?;
        Ok(())
    })
    .await
}
