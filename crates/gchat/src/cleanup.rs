//! Owner attachment cleanup before a local history DELETE, as Python's
//! `cleanup_conversation_attachments(terminal=True)` runs it.

use std::path::Path;

use gobby_core::postgres_pool::{LockTarget, Pool, TransactionError};
use gobby_projects::attachments::cleanup::{
    AttachmentOwner, CleanupError, CleanupScope, remove_owned_attachment,
};
use gobby_projects::attachments::namespace::AttachmentNamespace;
use uuid::Uuid;

/// Python's `ChatAttachmentMutation`: fence changes serialize with every attachment mutation.
struct ChatAttachmentMutation;

impl LockTarget for ChatAttachmentMutation {
    fn priority(&self) -> i32 {
        900
    }

    fn keys(&self) -> Vec<String> {
        vec!["chat_attachment_mutation".to_owned()]
    }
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
