mod mailbox_replay;
mod mailbox_support;

use std::sync::Arc;

use anyhow::Result;
use gobby_agents::messaging::{Mailbox, Message, WakeDispatcher, WakeOutcome};
use mailbox_support::{Fixture, RecordingWake};

#[tokio::test]
async fn mailbox_service_reads_committed_rows_with_pinned_types() -> Result<()> {
    let fixture = Fixture::open().await?;
    let message = fixture.message().await?;
    fixture
        .client
        .execute(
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
    let pool = Arc::new(fixture.pool);
    let wake = RecordingWake::new(pool.clone(), vec![], false);
    let mailbox = Mailbox::new(pool, wake);
    assert_eq!(mailbox.get(message.id).await?, Some(message.clone()));
    assert_eq!(
        mailbox.pending(message.to_session).await?,
        vec![message.clone()]
    );
    let count: u64 = mailbox.pending_count(message.to_session).await?;
    assert_eq!(count, 1);
    assert!(mailbox.has_pending(message.to_session).await?);
    assert!(!mailbox.has_pending(message.from_session).await?);
    assert_eq!(
        mailbox.latest_from_sender(message.from_session).await?,
        Some(message)
    );
    Ok(())
}
