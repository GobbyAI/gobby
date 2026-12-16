//! The `chat_attachments` rows the attachment routes read and write.

use gobby_core::postgres_pool::{LockTarget, Pool, Transaction, TransactionError};
use uuid::Uuid;

use super::{safe_name, safe_part};

/// Serializes attachment mutations with the Python daemon's.
pub(crate) struct ChatAttachmentMutation;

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
    pub namespace: super::namespace::AttachmentNamespace,
}

impl NewAttachment {
    /// The directory below `files_home` that holds the attachment's one file.
    pub fn directory(&self) -> String {
        self.namespace
            .storage_path(directory(self.project_id, self.id))
    }

    /// The file's path below `files_home`.
    pub fn locator(&self) -> String {
        format!("{}/{}", self.directory(), self.filename)
    }
}

fn directory(project_id: Uuid, id: Uuid) -> String {
    let id = id.to_string();
    format!("_personal/attachments/{project_id}/{}/{id}", &id[..2])
}

/// A stored attachment. Its file is found from these fields and never from `local_path`.
pub struct StoredAttachment {
    pub id: Uuid,
    pub project_id: Uuid,
    pub filename: String,
    pub mime_type: String,
}

impl StoredAttachment {
    /// The file's path below `files_home`.
    pub fn locator(&self) -> String {
        let directory = directory(self.project_id, self.id);
        format!("{directory}/{}", safe_name(&self.filename))
    }

    /// The path the Python daemon's unfinished upload leaves beside the file.
    pub fn temporary_locator(&self) -> String {
        let directory = directory(self.project_id, self.id);
        let name = format!("{}.tmp", safe_name(&self.filename));
        format!("{directory}/{}", safe_part(&name, "attachment.tmp"))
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

pub(super) struct UploadProof {
    pub record: String,
    pub project_id: Uuid,
    pub locator: String,
    pub legacy_locator: String,
}

pub(super) async fn published_upload(
    pool: &Pool,
    id: Uuid,
    machine_id: Uuid,
) -> Result<Option<UploadProof>, TransactionError> {
    let statement = format!(
        "SELECT {}, project_id, filename, local_path FROM chat_attachments \
         WHERE id = $1 AND machine_id = $2 AND published IS TRUE \
         AND claim_token IS NULL AND claimed_at IS NULL",
        record()
    );
    pool.transaction(None, async |transaction| {
        let Some(row) = transaction
            .query_opt(&statement, &[&id, &machine_id])
            .await?
        else {
            return Ok(None);
        };
        let project_id = row.try_get(1)?;
        let filename: String = row.try_get(2)?;
        let directory = directory(project_id, id);
        Ok(Some(UploadProof {
            record: row.try_get(0)?,
            project_id,
            locator: row.try_get(3)?,
            legacy_locator: format!("{directory}/{}", safe_name(&filename)),
        }))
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

/// The attachment, when it is published.
pub async fn published(
    pool: &Pool,
    id: Uuid,
) -> Result<Option<StoredAttachment>, TransactionError> {
    let filter = "published IS TRUE";
    pool.transaction(None, async |transaction| {
        stored(transaction, id, filter).await
    })
    .await
}

pub(super) async fn exists(pool: &Pool, id: Uuid) -> Result<bool, TransactionError> {
    pool.transaction(None, async |transaction| {
        let row = transaction
            .query_one(
                "SELECT EXISTS(SELECT 1 FROM chat_attachments WHERE id = $1)",
                &[&id],
            )
            .await?;
        Ok(row.try_get(0)?)
    })
    .await
}

/// The attachment, when `filter` holds for its row.
async fn stored(
    transaction: &Transaction<'_>,
    id: Uuid,
    filter: &str,
) -> Result<Option<StoredAttachment>, TransactionError> {
    let statement = format!(
        "SELECT project_id, filename, mime_type FROM chat_attachments WHERE id = $1 AND {filter}"
    );
    let Some(row) = transaction.query_opt(&statement, &[&id]).await? else {
        return Ok(None);
    };
    Ok(Some(StoredAttachment {
        id,
        project_id: row.try_get(0)?,
        filename: row.try_get(1)?,
        mime_type: row.try_get(2)?,
    }))
}

/// What claiming an attachment for deletion found.
pub enum Claimed {
    Held(StoredAttachment),
    /// The attachment is bound, or someone else holds a live claim on it.
    Refused,
    Missing,
}

/// Claims the attachment for deletion under `token`. A claim older than 60 seconds
/// (`DELETION_LEASE_SECONDS` in Python) is taken over, an upload's too.
pub async fn claim(pool: &Pool, id: Uuid, token: Uuid) -> Result<Claimed, TransactionError> {
    pool.transaction(Some(&ChatAttachmentMutation), async |transaction| {
        let Some(attachment) = stored(transaction, id, "TRUE").await? else {
            return Ok(Claimed::Missing);
        };
        let claimed = transaction
            .execute(
                "UPDATE chat_attachments SET claim_token = $2, claimed_at = clock_timestamp(), \
                 updated_at = clock_timestamp() \
                 WHERE id = $1 AND conversation_id IS NULL AND message_id IS NULL \
                 AND target_session_id IS NULL AND (claim_token IS NULL \
                 OR claimed_at < clock_timestamp() - interval '60 seconds')",
                &[&id, &token],
            )
            .await?;
        Ok(if claimed == 1 {
            Claimed::Held(attachment)
        } else {
            Claimed::Refused
        })
    })
    .await
}

/// Restarts the claim's 60 seconds. False when `token` no longer holds it.
pub async fn renew(
    pool: &Pool,
    claimed: &StoredAttachment,
    token: Uuid,
) -> Result<bool, TransactionError> {
    let statement = "UPDATE chat_attachments SET claimed_at = clock_timestamp(), \
                     updated_at = clock_timestamp() \
                     WHERE id = $1 AND project_id = $2 AND claim_token = $3";
    settle(pool, statement, claimed, token).await
}

/// Gives the claim up. False when `token` no longer holds it.
pub async fn release(
    pool: &Pool,
    claimed: &StoredAttachment,
    token: Uuid,
) -> Result<bool, TransactionError> {
    let statement = "UPDATE chat_attachments SET claim_token = NULL, claimed_at = NULL, \
                     updated_at = clock_timestamp() \
                     WHERE id = $1 AND project_id = $2 AND claim_token = $3";
    settle(pool, statement, claimed, token).await
}

/// Deletes the claimed row. False when `token` no longer holds it.
pub async fn delete_claimed(
    pool: &Pool,
    claimed: &StoredAttachment,
    token: Uuid,
) -> Result<bool, TransactionError> {
    let statement = "DELETE FROM chat_attachments \
                     WHERE id = $1 AND project_id = $2 AND claim_token = $3";
    settle(pool, statement, claimed, token).await
}

/// Runs one statement on the row `token` claimed. False when it changed no row.
async fn settle(
    pool: &Pool,
    statement: &str,
    claimed: &StoredAttachment,
    token: Uuid,
) -> Result<bool, TransactionError> {
    pool.transaction(Some(&ChatAttachmentMutation), async |transaction| {
        let changed = transaction
            .execute(statement, &[&claimed.id, &claimed.project_id, &token])
            .await?;
        Ok(changed == 1)
    })
    .await
}
