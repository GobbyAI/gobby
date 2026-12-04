//! The `chat_attachments` rows an upload writes.

use gobby_core::postgres_pool::{LockTarget, Pool, TransactionError};
use uuid::Uuid;

/// Serializes attachment mutations with the Python daemon's.
struct ChatAttachmentMutation;

impl LockTarget for ChatAttachmentMutation {
    /// Python's `ChatAttachmentMutation.PRIORITY`.
    fn priority(&self) -> i32 {
        900
    }

    fn keys(&self) -> Vec<String> {
        vec!["chat_attachment_mutation".to_owned()]
    }
}

/// An attachment as its row is first inserted: unpublished, and claimed by its upload.
pub struct NewAttachment {
    pub id: Uuid,
    pub machine_id: Uuid,
    pub project_id: Uuid,
    pub draft_id: Option<String>,
    pub filename: String,
    pub mime_type: String,
    pub size_bytes: i32,
    pub claim_token: Uuid,
}

impl NewAttachment {
    /// The directory below `files_home` that holds the attachment's one file.
    pub fn directory(&self) -> String {
        let id = self.id.to_string();
        format!(
            "_personal/attachments/{}/{}/{id}",
            self.project_id,
            &id[..2]
        )
    }

    /// The file's path below `files_home`.
    pub fn locator(&self) -> String {
        format!("{}/{}", self.directory(), self.filename)
    }
}

/// The JSON record a response carries, with each time as Pydantic writes it: UTC, and without
/// microseconds when they are zero.
fn record() -> String {
    let time = |column: &str| {
        format!(
            "replace(to_char({column} AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US'), \
             '.000000', '') || 'Z'"
        )
    };
    format!(
        "json_build_object('id', id, 'project_id', project_id, 'draft_id', draft_id, \
         'conversation_id', conversation_id, 'message_id', message_id, \
         'target_session_id', target_session_id, 'filename', filename, \
         'mime_type', mime_type, 'size_bytes', size_bytes, \
         'content_url', '{}/' || id || '/content', \
         'created_at', {}, 'updated_at', {}, 'bound_at', {})::text",
        super::PATH,
        time("created_at"),
        time("updated_at"),
        time("bound_at"),
    )
}

/// Whether the project exists and is not deleted.
pub async fn is_live_project(pool: &Pool, project_id: Uuid) -> Result<bool, TransactionError> {
    let row = pool
        .get()
        .await?
        .query_opt(
            "SELECT FROM projects WHERE id = $1 AND deleted_at IS NULL",
            &[&project_id],
        )
        .await?;
    Ok(row.is_some())
}

/// Inserts the unpublished row and returns its JSON record.
pub async fn insert(pool: &Pool, new: &NewAttachment) -> Result<String, TransactionError> {
    let statement = format!(
        "INSERT INTO chat_attachments (id, machine_id, project_id, draft_id, filename, \
         mime_type, size_bytes, local_path, published, claim_token, claimed_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, FALSE, $9, now()) RETURNING {}",
        record()
    );
    pool.transaction(None, async |transaction| {
        let row = transaction
            .query_one(
                &statement,
                &[
                    &new.id,
                    &new.machine_id,
                    &new.project_id,
                    &new.draft_id,
                    &new.filename,
                    &new.mime_type,
                    &new.size_bytes,
                    &new.locator(),
                    &new.claim_token,
                ],
            )
            .await?;
        Ok(row.try_get(0)?)
    })
    .await
}

/// Publishes the row while this upload still holds its claim. False when it no longer does.
pub async fn mark_published(pool: &Pool, new: &NewAttachment) -> Result<bool, TransactionError> {
    pool.transaction(Some(&ChatAttachmentMutation), async |transaction| {
        let updated = transaction
            .execute(
                "UPDATE chat_attachments SET published = TRUE, claim_token = NULL, \
                 claimed_at = NULL, updated_at = clock_timestamp() \
                 WHERE id = $1 AND project_id = $2 AND published IS FALSE AND claim_token = $3",
                &[&new.id, &new.project_id, &new.claim_token],
            )
            .await?;
        Ok(updated == 1)
    })
    .await
}

/// The row's JSON record, when it is published. The lock waits out a publication whose commit was not
/// observed.
pub async fn published_record(pool: &Pool, id: Uuid) -> Result<Option<String>, TransactionError> {
    let statement = format!(
        "SELECT {} FROM chat_attachments WHERE id = $1 AND published IS TRUE",
        record()
    );
    pool.transaction(Some(&ChatAttachmentMutation), async |transaction| {
        let row = transaction.query_opt(&statement, &[&id]).await?;
        Ok(row.map(|row| row.try_get(0)).transpose()?)
    })
    .await
}

/// Deletes the row of an upload whose bytes were not stored.
pub async fn delete(pool: &Pool, new: &NewAttachment) -> Result<(), TransactionError> {
    pool.transaction(Some(&ChatAttachmentMutation), async |transaction| {
        transaction
            .execute(
                "DELETE FROM chat_attachments WHERE id = $1 AND project_id = $2",
                &[&new.id, &new.project_id],
            )
            .await?;
        Ok(())
    })
    .await
}
