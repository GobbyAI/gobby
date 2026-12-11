#[path = "../../../tests/mailbox_support/mod.rs"]
mod mailbox_support;

use std::sync::Arc;

use anyhow::Result;
use chrono::TimeDelta;
use gobby_core::postgres_pool::TransactionError;
use mailbox_support::{Fixture, RecordingWake};
use serde_json::json;

use crate::messaging::mailbox::{
    Mailbox, Message, WakeDispatcher, WakeOutcome, delete_delivered_before_in, get_in, insert_in,
};

#[tokio::test]
async fn attachment_insert_persists_draft_with_message() -> Result<()> {
    use crate::messaging::attachments::{self, AttachmentDraft};

    let fixture = Fixture::open().await?;
    let message = fixture.message().await?;
    let draft =
        AttachmentDraft::build("review.md", "text/markdown", "Café ☕").expect("valid document");
    fixture
        .pool
        .transaction(None, async |tx| {
            insert_in(tx, &message).await?;
            attachments::insert_in(tx, message.id, &draft).await
        })
        .await?;
    let row = fixture
        .client
        .query_opt(
            "SELECT filename, media_type, content, size_bytes, sha256
             FROM inter_session_attachments WHERE message_id = $1",
            &[&message.id],
        )
        .await?;
    assert!(row.is_some());
    let row = row.unwrap();
    assert_eq!(row.get::<_, String>("content"), draft.content());
    assert_eq!(
        json!({
            "filename": row.get::<_, String>("filename"),
            "media_type": row.get::<_, String>("media_type"),
            "size_bytes": row.get::<_, i32>("size_bytes"),
            "sha256": row.get::<_, String>("sha256"),
        }),
        draft.summary()
    );
    let pool = Arc::new(fixture.pool);
    let wake = RecordingWake::new(pool.clone(), vec![], false);
    let mailbox = Mailbox::new(pool, wake);
    assert_eq!(mailbox.get(message.id).await?, Some(message));
    Ok(())
}

#[tokio::test]
async fn attachment_rolls_back_with_message_transaction() -> Result<()> {
    use crate::messaging::attachments::{self, AttachmentDraft};

    let fixture = Fixture::open().await?;
    let message = fixture.message().await?;
    let draft = AttachmentDraft::build("review.txt", "text/plain", "body").expect("valid document");
    let aborted: Result<(), TransactionError> = fixture
        .pool
        .transaction(None, async |tx| {
            insert_in(tx, &message).await?;
            attachments::insert_in(tx, message.id, &draft).await?;
            assert!(
                tx.query_opt(
                    "SELECT message_id FROM inter_session_attachments WHERE message_id = $1",
                    &[&message.id],
                )
                .await?
                .is_some()
            );
            Err(TransactionError::Aborted)
        })
        .await;
    assert!(matches!(aborted, Err(TransactionError::Aborted)));
    assert!(
        fixture
            .client
            .query_opt(
                "SELECT message_id FROM inter_session_attachments WHERE message_id = $1",
                &[&message.id],
            )
            .await?
            .is_none()
    );
    assert!(
        fixture
            .client
            .query_opt(
                "SELECT id FROM inter_session_messages WHERE id = $1",
                &[&message.id],
            )
            .await?
            .is_none()
    );
    Ok(())
}

#[tokio::test]
async fn attachment_insert_requires_existing_message() -> Result<()> {
    use crate::messaging::attachments::{self, AttachmentDraft};

    let fixture = Fixture::open().await?;
    let message = fixture.message().await?;
    let draft = AttachmentDraft::build("review.txt", "text/plain", "body").expect("valid document");
    let outcome = fixture
        .pool
        .transaction(None, async |tx| {
            attachments::insert_in(tx, message.id, &draft).await
        })
        .await;
    assert!(outcome.is_err());
    Ok(())
}

#[tokio::test]
async fn attachment_duplicate_aborts_message_transaction() -> Result<()> {
    use crate::messaging::attachments::{self, AttachmentDraft};

    let fixture = Fixture::open().await?;
    let message = fixture.message().await?;
    let draft = AttachmentDraft::build("review.txt", "text/plain", "body").expect("valid document");
    let outcome = fixture
        .pool
        .transaction(None, async |tx| {
            insert_in(tx, &message).await?;
            attachments::insert_in(tx, message.id, &draft).await?;
            attachments::insert_in(tx, message.id, &draft).await
        })
        .await;
    assert!(outcome.is_err());
    assert!(
        fixture
            .client
            .query_opt(
                "SELECT id FROM inter_session_messages WHERE id = $1",
                &[&message.id],
            )
            .await?
            .is_none()
    );
    Ok(())
}

#[tokio::test]
async fn attachment_retention_cascades_with_delivered_message() -> Result<()> {
    use crate::messaging::attachments::{self, AttachmentDraft};

    let fixture = Fixture::open().await?;
    let mut message = fixture.message().await?;
    message.delivered_at = Some(message.sent_at);
    let cutoff = message.sent_at + TimeDelta::seconds(1);
    let draft = AttachmentDraft::build("review.txt", "text/plain", "body").expect("valid document");
    fixture
        .pool
        .transaction(None, async |tx| {
            insert_in(tx, &message).await?;
            attachments::insert_in(tx, message.id, &draft).await?;
            assert!(
                tx.query_opt(
                    "SELECT message_id FROM inter_session_attachments WHERE message_id = $1",
                    &[&message.id],
                )
                .await?
                .is_some()
            );
            assert_eq!(delete_delivered_before_in(tx, cutoff, 1).await?, 1);
            assert!(
                tx.query_opt(
                    "SELECT message_id FROM inter_session_attachments WHERE message_id = $1",
                    &[&message.id],
                )
                .await?
                .is_none()
            );
            assert!(get_in(tx, message.id).await?.is_none());
            Ok::<_, TransactionError>(())
        })
        .await?;
    Ok(())
}
