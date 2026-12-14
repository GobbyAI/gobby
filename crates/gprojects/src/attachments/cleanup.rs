//! Owner-side removal of a single attachment selected by chat cleanup.

use std::fmt;
use std::path::Path;

use chrono::{DateTime, Utc};
use gobby_core::files_home::FilesHomeError;
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use tokio::task::JoinError;
use uuid::Uuid;

use super::delete::OpenFiles;
use super::namespace::AttachmentNamespace;
use super::repository::{self, ChatAttachmentMutation, StoredAttachment};

/// Local attachment storage and its namespace, supplied by the admitted owner.
pub struct AttachmentOwner<'a> {
    pub pool: &'a Pool,
    pub files_home: Option<&'a Path>,
    pub namespace: AttachmentNamespace,
}

/// The binding or stale-upload predicate the row must satisfy when it is claimed.
pub enum CleanupScope<'a> {
    Conversation {
        conversation_id: &'a str,
    },
    Clear {
        conversation_id: &'a str,
        target_session_id: Option<Uuid>,
    },
    StaleUpload {
        cutoff: DateTime<Utc>,
    },
}

/// The result of trying to remove one attachment.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CleanupOutcome {
    Removed,
    Missing,
    Ineligible,
    Refused,
}

/// An owner cleanup operation failed.
#[derive(Debug)]
pub enum CleanupError {
    Database(TransactionError),
    Files(FilesHomeError),
    Worker(JoinError),
}

impl fmt::Display for CleanupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Database(error) => write!(f, "attachment cleanup database operation: {error}"),
            Self::Files(error) => write!(f, "opening attachment files for cleanup: {error}"),
            Self::Worker(error) => write!(f, "attachment cleanup file worker: {error}"),
        }
    }
}

impl std::error::Error for CleanupError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Database(error) => Some(error),
            Self::Files(error) => Some(error),
            Self::Worker(error) => Some(error),
        }
    }
}

impl From<TransactionError> for CleanupError {
    fn from(error: TransactionError) -> Self {
        Self::Database(error)
    }
}

/// Attempts a single removal on the owner after the caller has admitted the cleanup.
pub async fn remove_owned_attachment(
    owner: &AttachmentOwner<'_>,
    id: Uuid,
    project_id: Uuid,
    scope: CleanupScope<'_>,
) -> Result<CleanupOutcome, CleanupError> {
    let Some(root) = owner.files_home else {
        return Ok(CleanupOutcome::Refused);
    };
    let scope = ScopePredicate::from(scope);
    let token = Uuid::new_v4();
    let row = match claim(owner.pool, id, project_id, &scope, token).await? {
        Ok(row) => row,
        Err(outcome) => return Ok(outcome),
    };
    let attachment = &row.attachment;
    let mut locators = [attachment.locator(), attachment.temporary_locator()];
    if owner.namespace == AttachmentNamespace::Canonical {
        for locator in &mut locators {
            if let Some(canonical) = locator.strip_prefix("_personal/") {
                *locator = canonical.to_owned();
            }
        }
    }
    let root = root.to_path_buf();
    let removed = async {
        let files = tokio::task::spawn_blocking(move || OpenFiles::open(Some(&root), &locators))
            .await
            .map_err(CleanupError::Worker)?
            .map_err(CleanupError::Files)?;
        if !renew(owner.pool, &row, &scope, token).await? {
            return Ok(false);
        }
        tokio::task::spawn_blocking(move || files.unlink())
            .await
            .map_err(CleanupError::Worker)
    }
    .await;

    if matches!(removed, Ok(true)) {
        return Ok(
            if repository::delete_claimed(owner.pool, attachment, token).await? {
                CleanupOutcome::Removed
            } else {
                CleanupOutcome::Refused
            },
        );
    }
    if let Err(error) = release(owner.pool, &row, token).await {
        if removed.is_ok() {
            return Err(error.into());
        }
        log::warn!("attachment {id} cleanup could not release its lease: {error}");
    }
    removed.map(|_| CleanupOutcome::Refused)
}

struct ScopePredicate<'a> {
    conversation: Option<&'a str>,
    target_session: Option<Uuid>,
    stale_cutoff: Option<String>,
}

impl<'a> From<CleanupScope<'a>> for ScopePredicate<'a> {
    fn from(scope: CleanupScope<'a>) -> Self {
        let (conversation, target_session, stale_cutoff) = match scope {
            CleanupScope::Conversation { conversation_id } => (Some(conversation_id), None, None),
            CleanupScope::Clear {
                conversation_id,
                target_session_id,
            } => (Some(conversation_id), target_session_id, None),
            CleanupScope::StaleUpload { cutoff } => (None, None, Some(cutoff.to_rfc3339())),
        };
        Self {
            conversation,
            target_session,
            stale_cutoff,
        }
    }
}

struct CleanupRow {
    attachment: StoredAttachment,
    local_path: String,
    published: bool,
    token: Option<Uuid>,
    claimed_at: Option<String>,
    eligible: bool,
    lease_available: bool,
}

async fn claim(
    pool: &Pool,
    id: Uuid,
    project_id: Uuid,
    scope: &ScopePredicate<'_>,
    token: Uuid,
) -> Result<Result<CleanupRow, CleanupOutcome>, TransactionError> {
    pool.transaction(Some(&ChatAttachmentMutation), async |transaction| {
        let Some(row) = scoped_row(transaction, id, project_id, scope, false).await? else {
            return Ok(Err(CleanupOutcome::Missing));
        };
        if !row.eligible {
            return Ok(Err(CleanupOutcome::Ineligible));
        }
        if !row.lease_available {
            return Ok(Err(CleanupOutcome::Refused));
        }
        let changed = transaction
            .execute(
                "UPDATE chat_attachments SET claim_token = $3, claimed_at = clock_timestamp(), \
                 updated_at = clock_timestamp() WHERE id = $1 AND project_id = $2 \
                 AND claim_token IS NOT DISTINCT FROM $4",
                &[&id, &project_id, &token, &row.token],
            )
            .await?;
        Ok(if changed == 1 {
            Ok(row)
        } else {
            Err(CleanupOutcome::Refused)
        })
    })
    .await
}

async fn renew(
    pool: &Pool,
    claim: &CleanupRow,
    scope: &ScopePredicate<'_>,
    token: Uuid,
) -> Result<bool, TransactionError> {
    let id = claim.attachment.id;
    let project_id = claim.attachment.project_id;
    pool.transaction(Some(&ChatAttachmentMutation), async |transaction| {
        let Some(row) = scoped_row(transaction, id, project_id, scope, true).await? else {
            return Ok(false);
        };
        if !row.eligible
            || row.token != Some(token)
            || row.attachment.filename != claim.attachment.filename
            || row.local_path != claim.local_path
            || row.published != claim.published
        {
            return Ok(false);
        }
        let changed = transaction
            .execute(
                "UPDATE chat_attachments SET claimed_at = clock_timestamp(), \
                 updated_at = clock_timestamp() WHERE id = $1 AND project_id = $2 AND claim_token = $3",
                &[&id, &project_id, &token],
            )
            .await?;
        Ok(changed == 1)
    })
    .await
}

async fn release(pool: &Pool, claim: &CleanupRow, token: Uuid) -> Result<(), TransactionError> {
    if claim.published {
        repository::release(pool, &claim.attachment, token).await?;
        return Ok(());
    }

    // Keep the age of an abandoned upload so a later cleanup can retry it.
    // The former upload token stays revoked.
    pool.transaction(Some(&ChatAttachmentMutation), async |transaction| {
        transaction
            .execute(
                "UPDATE chat_attachments SET claim_token = NULL, \
                 claimed_at = COALESCE($4::text::timestamptz, claimed_at), \
                 updated_at = clock_timestamp() WHERE id = $1 AND project_id = $2 AND claim_token = $3",
                &[&claim.attachment.id, &claim.attachment.project_id, &token, &claim.claimed_at],
            )
            .await?;
        Ok(())
    })
    .await
}

async fn scoped_row(
    transaction: &Transaction<'_>,
    id: Uuid,
    project_id: Uuid,
    scope: &ScopePredicate<'_>,
    renewing: bool,
) -> Result<Option<CleanupRow>, TransactionError> {
    // Renewals verify the same token. The stale cutoff applies to its previous
    // timestamp at acquisition, before the cleanup takes over the lease.
    let row = transaction
        .query_opt(
            "SELECT a.filename, a.mime_type, a.local_path, a.published, a.claim_token, a.claimed_at::text,
                COALESCE(CASE WHEN $5::text IS NULL THEN (
                    a.conversation_id = $3 OR a.target_session_id = $4 OR EXISTS (
                        SELECT 1 FROM chat_messages m
                        WHERE m.id::text = a.message_id AND m.conversation_id = $3
                    )
                ) WHEN a.published THEN (
                    a.conversation_id IS NULL AND a.message_id IS NULL
                    AND a.target_session_id IS NULL AND a.bound_at IS NULL
                    AND a.created_at < $5::text::timestamptz
                    AND ($6 OR a.claim_token IS NULL OR a.claimed_at < $5::text::timestamptz)
                ) ELSE ($6 OR a.claimed_at < $5::text::timestamptz) END, FALSE),
                COALESCE(CASE WHEN $5::text IS NOT NULL AND NOT a.published THEN (
                    a.claimed_at < clock_timestamp() - interval '900 seconds'
                ) ELSE (
                    a.claim_token IS NULL OR a.claimed_at < clock_timestamp() - interval '60 seconds'
                ) END, FALSE)
             FROM chat_attachments a WHERE a.id = $1 AND a.project_id = $2 FOR UPDATE OF a",
            &[&id, &project_id, &scope.conversation, &scope.target_session, &scope.stale_cutoff, &renewing],
        )
        .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    Ok(Some(CleanupRow {
        attachment: StoredAttachment {
            id,
            project_id,
            filename: row.try_get(0)?,
            mime_type: row.try_get(1)?,
        },
        local_path: row.try_get(2)?,
        published: row.try_get(3)?,
        token: row.try_get(4)?,
        claimed_at: row.try_get(5)?,
        eligible: row.try_get(6)?,
        lease_available: row.try_get(7)?,
    }))
}
