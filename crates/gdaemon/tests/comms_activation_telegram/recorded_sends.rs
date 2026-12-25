//! Row 12, questions: a question the platform refuses fails and leaves a failed row.

use std::sync::Arc;

use anyhow::{Context, Result};
use gobby_comms::adapter::{AdapterError, ChannelAdapter};
use serde_json::Value;
use uuid::Uuid;

use super::fixtures::{Adapter, Rig, channel};
use super::{CHANNEL, CHAT, PROMPT, question_metadata};

#[tokio::test]
async fn a_refused_question_leaves_a_failed_row() -> Result<()> {
    let adapter = Arc::new(Adapter::default());
    let rig = Rig::new([adapter.clone() as Arc<dyn ChannelAdapter>])?;
    let telegram = channel(CHANNEL, "telegram");
    let session = Uuid::new_v4();
    rig.seed_session(session, 23, "active").await?;
    rig.seed_channel(&telegram).await?;
    rig.activation.runtime().activate(&telegram).await?;
    let port = rig
        .activation
        .question_comms()
        .context("published question port")?;
    *adapter.refusal.lock().unwrap() = Some(AdapterError::Platform("A8-PLATFORM-MARKER".into()));
    let refused = port
        .send_message(
            CHANNEL,
            PROMPT,
            Some(session),
            question_metadata(CHAT, None),
        )
        .await
        .expect_err("the platform refused the question");
    assert!(!format!("{refused:?}").contains("MARKER"));
    let rows: Vec<Value> = rig
        .pool
        .get()
        .await?
        .query(
            "SELECT to_jsonb(m) FROM comms_messages m WHERE channel_id = $1",
            &[&telegram.id],
        )
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect();
    let [row] = rows.as_slice() else {
        panic!("one question row: {rows:?}");
    };
    assert_eq!(row["status"], "failed");
    assert_eq!(row["error"], "platform call failed");
    // The daemon's own caller keeps the keys that an agent may not set.
    assert_eq!(
        row["metadata_json"]["pending_question_id"],
        question_metadata(CHAT, None)["pending_question_id"]
    );
    rig.activation.runtime().stop().await;
    Ok(())
}
