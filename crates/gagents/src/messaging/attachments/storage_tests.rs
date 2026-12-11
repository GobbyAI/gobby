#[path = "../../../tests/mailbox_support/mod.rs"]
mod mailbox_support;

use std::sync::Arc;

use anyhow::Result;
use chrono::TimeDelta;
use gobby_core::postgres_pool::TransactionError;
use mailbox_support::{Fixture, RecordingWake};
use serde_json::json;
use uuid::Uuid;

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

/// Store `message` and its attachment in one transaction.
async fn store(
    fixture: &Fixture,
    message: &Message,
    draft: &crate::messaging::attachments::AttachmentDraft<'_>,
) -> Result<()> {
    fixture
        .pool
        .transaction(None, async |tx| {
            insert_in(tx, message).await?;
            crate::messaging::attachments::insert_in(tx, message.id, draft).await
        })
        .await?;
    Ok(())
}

/// The sender and the recipient each read back the stored document in full (Python
/// `tests/storage/test_inter_session_attachments.py:143-161`; reply shape
/// `storage/inter_session_attachments.py:113-114`).
#[tokio::test]
async fn participants_read_back_the_stored_document() -> Result<()> {
    use crate::messaging::attachments::{AttachmentDraft, StoredAttachment, get_for_caller};

    let fixture = Fixture::open().await?;
    let message = fixture.message().await?;
    let draft = AttachmentDraft::build("review.md", "text/markdown", "# Review\n\nLGTM")
        .expect("valid document");
    store(&fixture, &message, &draft).await?;
    let summary = draft.summary();
    let expected = StoredAttachment {
        message_id: message.id,
        filename: "review.md".into(),
        media_type: "text/markdown".into(),
        size_bytes: 14,
        sha256: summary["sha256"].as_str().expect("digest").into(),
        content: draft.content().into(),
    };
    for reader in [message.from_session, message.to_session] {
        let stored = get_for_caller(&fixture.pool, message.id, reader).await?;
        assert_eq!(stored.as_ref(), Some(&expected));
        assert_eq!(
            stored.expect("participant reads the attachment").to_dict(),
            json!({
                "message_id": message.id.to_string(),
                "filename": "review.md",
                "media_type": "text/markdown",
                "size_bytes": 14,
                "sha256": summary["sha256"],
                "content": "# Review\n\nLGTM",
            })
        );
    }
    Ok(())
}

/// A participant's read-back summary carries the digest but not the contents (Python
/// `tests/storage/test_inter_session_attachments.py:184-196`).
#[tokio::test]
async fn stored_summary_omits_the_content() -> Result<()> {
    use crate::messaging::attachments::{AttachmentDraft, get_for_caller};

    let fixture = Fixture::open().await?;
    let message = fixture.message().await?;
    let draft = AttachmentDraft::build("review.md", "text/markdown", "# Review\n\nLGTM")
        .expect("valid document");
    store(&fixture, &message, &draft).await?;
    let stored = get_for_caller(&fixture.pool, message.id, message.to_session).await?;
    assert_eq!(stored.map(|stored| stored.summary()), Some(draft.summary()));
    Ok(())
}

/// Control: a session outside the message and a missing message both read as absent, so a
/// caller cannot tell them apart (Python
/// `tests/storage/test_inter_session_attachments.py:163-173,175-182`). Malformed ids are
/// refused where the route parses them.
#[tokio::test]
async fn outsiders_and_missing_messages_read_as_absent() -> Result<()> {
    use crate::messaging::attachments::{AttachmentDraft, get_for_caller};

    let fixture = Fixture::open().await?;
    let message = fixture.message().await?;
    let draft = AttachmentDraft::build("review.md", "text/markdown", "# Review\n\nLGTM")
        .expect("valid document");
    store(&fixture, &message, &draft).await?;
    let stranger = Uuid::new_v4();
    assert_eq!(
        get_for_caller(&fixture.pool, message.id, stranger).await?,
        None
    );
    let missing = Uuid::new_v4();
    assert_eq!(
        get_for_caller(&fixture.pool, missing, message.from_session).await?,
        None
    );
    Ok(())
}
