//! Notices that a pipeline run ended, in the mailboxes of its subscribers.
//!
//! Mirrors `persist_completion_notification` (`src/gobby/events/wake_notifications.py:70-115`).

mod mailbox_support;

use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use gobby_agents::messaging::{Mailbox, Message, WakeDispatcher, WakeOutcome};
use gobby_core::postgres_pool::Pool;
use mailbox_support::{Fixture, RecordingWake};
use serde_json::{Map, Value, json};
use tokio::time::sleep;
use tokio_postgres::Client;
use uuid::Uuid;

const RUN: Uuid = Uuid::from_u128(0x7b01);

/// A mailbox whose wakes check that `committed` is stored, and the wakes it made.
fn mailbox(pool: &Arc<Pool>, committed: Vec<Uuid>, fail: bool) -> (Mailbox, Arc<RecordingWake>) {
    let wake = RecordingWake::new(Arc::clone(pool), committed, fail);
    (Mailbox::new(Arc::clone(pool), wake.clone()), wake)
}

fn result(error: &str) -> Map<String, Value> {
    Map::from_iter([
        ("status".to_owned(), json!("failed")),
        ("error".to_owned(), json!(error)),
    ])
}

async fn stored(client: &Client) -> Result<i64> {
    Ok(client
        .query_one("SELECT count(*) FROM inter_session_messages", &[])
        .await?
        .get(0))
}

#[tokio::test]
async fn notice_content_prefers_the_prompt_then_the_message_then_the_default() -> Result<()> {
    let fixture = Fixture::open().await?;
    let session = fixture.message().await?.to_session;
    let pool = Arc::new(fixture.pool);
    let (mailbox, _) = mailbox(&pool, vec![], false);
    for (prompt, message, content) in [
        (Some("then continue"), "it ended", "then continue"),
        (Some(""), "it ended", "it ended"),
        (None, "it ended", "it ended"),
        (None, "", "Completion available"),
    ] {
        let mut result = result("synthetic");
        if let Some(prompt) = prompt {
            result.insert("continuation_prompt".to_owned(), json!(prompt));
        }
        let id = mailbox
            .write_completion_notice(session, RUN, &result, message)
            .await?;
        assert!(id.is_some(), "no notice for {prompt:?} and {message:?}");
        let notice = mailbox.get(id.unwrap()).await?.expect("the stored notice");
        assert_eq!(notice.content, content);
    }
    Ok(())
}

#[tokio::test]
async fn notice_metadata_carries_the_result_id_and_message() -> Result<()> {
    let fixture = Fixture::open().await?;
    let session = fixture.message().await?.to_session;
    let pool = Arc::new(fixture.pool);
    let (mailbox, wake) = mailbox(&pool, vec![], false);
    mailbox
        .write_completion_notice(session, RUN, &result("synthetic"), "it ended")
        .await?;
    let pending = mailbox.pending(session).await?;
    assert_eq!(pending.len(), 1);
    let notice = &pending[0];
    assert_eq!((notice.from_session, notice.to_session), (session, session));
    assert_eq!(notice.message_type, "completion_notification");
    assert_eq!(notice.priority, "normal");
    assert_eq!(
        notice.metadata,
        Some(json!({
            "status": "failed",
            "error": "synthetic",
            "completion_id": RUN,
            "completion_message": "it ended",
        }))
    );
    assert!(
        wake.seen.lock().unwrap().is_empty(),
        "the write never wakes"
    );
    Ok(())
}

#[tokio::test]
async fn an_unknown_session_writes_nothing() -> Result<()> {
    let fixture = Fixture::open().await?;
    let session = fixture.message().await?.to_session;
    let pool = Arc::new(fixture.pool);
    let (mailbox, _) = mailbox(&pool, vec![], false);
    let known = mailbox
        .write_completion_notice(session, RUN, &result("synthetic"), "")
        .await?;
    assert!(known.is_some(), "the known session got no notice");
    let unknown = mailbox
        .write_completion_notice(Uuid::new_v4(), RUN, &result("synthetic"), "")
        .await?;
    assert_eq!(unknown, None);
    assert_eq!(stored(&fixture.client).await?, 1);
    Ok(())
}

#[tokio::test]
async fn concurrent_writers_store_one_notice() -> Result<()> {
    let fixture = Fixture::open().await?;
    let session = fixture.message().await?.to_session;
    let pool = Arc::new(fixture.pool);
    let (mailbox, _) = mailbox(&pool, vec![], false);
    let result = result("synthetic");
    // Both writers queue behind this lock, so neither can finish before the other starts.
    fixture
        .client
        .batch_execute(&format!(
            "BEGIN; SELECT id FROM sessions WHERE id = '{session}' FOR UPDATE"
        ))
        .await?;
    let (first, second, released) = tokio::join!(
        mailbox.write_completion_notice(session, RUN, &result, ""),
        mailbox.write_completion_notice(session, RUN, &result, ""),
        async {
            sleep(Duration::from_millis(300)).await;
            fixture.client.batch_execute("COMMIT").await
        }
    );
    released?;
    let first = first?;
    assert!(first.is_some(), "the first writer stored no notice");
    assert_eq!(second?, first);
    assert_eq!(stored(&fixture.client).await?, 1);
    Ok(())
}

/// The dispatcher double fails when a notice of the batch is not committed yet.
#[tokio::test]
async fn the_wake_follows_the_commit_and_skips_read_notices() -> Result<()> {
    let fixture = Fixture::open().await?;
    let sessions = fixture.message().await?;
    let pool = Arc::new(fixture.pool);
    let (writer, _) = mailbox(&pool, vec![], false);
    let mut notices = Vec::new();
    for (session, error) in [
        (sessions.to_session, "one"),
        (sessions.from_session, "two"),
        (sessions.to_session, "read"),
    ] {
        let notice = writer
            .write_completion_notice(session, RUN, &result(error), "")
            .await?;
        assert!(notice.is_some(), "no notice for {error}");
        notices.extend(notice);
    }
    fixture
        .client
        .execute(
            "UPDATE inter_session_messages SET delivered_at = now() WHERE id = $1",
            &[&notices[2]],
        )
        .await?;

    let (waker, wake) = mailbox(&pool, notices.clone(), false);
    waker.wake_completion_notices(&notices).await;
    assert_eq!(*wake.seen.lock().unwrap(), notices[..2]);
    waker.wake_completion_notices(&notices[2..]).await;
    assert_eq!(*wake.seen.lock().unwrap(), notices[..2]);
    Ok(())
}

#[tokio::test]
async fn a_wake_failure_keeps_the_stored_notice() -> Result<()> {
    let fixture = Fixture::open().await?;
    let session = fixture.message().await?.to_session;
    let pool = Arc::new(fixture.pool);
    let (mailbox, wake) = mailbox(&pool, vec![], true);
    let notice = mailbox
        .write_completion_notice(session, RUN, &result("synthetic"), "")
        .await?;
    assert!(notice.is_some(), "no notice was stored");
    mailbox.wake_completion_notices(notice.as_slice()).await;
    assert_eq!(*wake.seen.lock().unwrap(), notice.as_slice());
    let pending = mailbox.pending(session).await?;
    let pending: Vec<_> = pending.iter().map(|message| message.id).collect();
    assert_eq!(pending, notice.as_slice());
    Ok(())
}
