use std::sync::Arc;

use anyhow::{Context, Result};
use gobby_comms::adapter::ChannelAdapter;
use gobby_comms::model::Direction;
use gobby_comms::runtime::ActiveChannels;
use gobby_comms::store::{self, StoreError};
use gobby_comms::telegram_decisions::{ChunkRecorder, EditError, StoredEdit};
use gobby_core::route_family::BoxFut;
use serde_json::{Value, json};

use super::fixtures::{Adapter, Rig, channel};
use super::{CHANNEL, CHAT};

const REFUSAL: &str = "stored message edits are unsupported";

struct NoChunkWrites;

impl ChunkRecorder for NoChunkWrites {
    fn record(&self, _: Vec<String>) -> BoxFut<'_, Result<(), StoreError>> {
        panic!("a refused edit must not record chunks")
    }
}

#[tokio::test]
async fn keyboard_edit_refusal_leaves_adapter_and_row_unchanged() -> Result<()> {
    let recorder = Arc::new(Adapter::default());
    let selected: Arc<dyn ChannelAdapter> = recorder.clone();
    let rig = Rig::new([selected.clone()])?;
    let telegram = channel(CHANNEL, "telegram");
    rig.seed_channel(&telegram).await?;
    let id = rig.seed_outbound(telegram.id, "4215", CHAT).await?;
    let runtime = rig.activation.runtime();
    runtime.activate(&telegram).await?;
    let active = runtime
        .active_channel(CHANNEL)
        .context("live recording adapter")?;
    assert_eq!(active.config.id, telegram.id);
    assert!(Arc::ptr_eq(&active.adapter, &selected));
    let original_keyboard = json!([[{"text": "Original", "value": "original"}]]);
    let replacement_keyboard = json!([[{"text": "Replacement", "value": "replacement"}]]);
    let connection = rig.pool.get().await?;
    connection
        .execute(
            "UPDATE comms_messages SET metadata_json = metadata_json || $2 WHERE id = $1",
            &[
                &id,
                &json!({"inline_keyboard": original_keyboard, "callback_generation": 3}),
            ],
        )
        .await?;
    drop(connection);
    let row = store::get_message(&rig.pool, id)
        .await?
        .context("seeded source")?;
    assert_eq!(row.channel_id, telegram.id);
    assert_eq!(row.direction, Direction::Outbound);
    assert_eq!(row.metadata_json["platform_destination"], CHAT);
    assert_eq!(row.metadata_json["inline_keyboard"], original_keyboard);
    assert_eq!(row.metadata_json["callback_generation"], 3);
    let query = "SELECT to_jsonb(source) FROM comms_messages AS source WHERE id = $1";
    let connection = rig.pool.get().await?;
    let before: Value = connection.query_one(query, &[&id]).await?.get(0);
    drop(connection);

    let publisher = rig
        .activation
        .decision_publisher()
        .expect("A2.11: daemon publishes a typed refusal for an adapter without stored edits");
    let refusal = publisher
        .edit_stored_message(StoredEdit {
            source: &row,
            content: "fixture edited question",
            chat_id: CHAT,
            sender_label: None,
            inline_keyboard: Some(&replacement_keyboard),
            callback_generation: 3,
            record_chunk_ids: &NoChunkWrites,
        })
        .await;
    assert!(matches!(&refusal, Err(EditError::NotApplied(reason)) if reason == REFUSAL));
    assert!(recorder.messages.lock().unwrap().is_empty());
    let connection = rig.pool.get().await?;
    let after_direct: Value = connection.query_one(query, &[&id]).await?.get(0);
    assert_eq!(after_direct, before);
    drop(connection);

    let port = rig
        .activation
        .question_comms()
        .context("question edit port")?;
    let refusal = port
        .edit_keyboard_message(
            CHANNEL,
            id,
            "fixture edited question",
            CHAT,
            Some(replacement_keyboard),
        )
        .await
        .expect_err("an adapter without stored edits refuses the question edit");
    assert!(refusal.to_string().contains(REFUSAL));
    let connection = rig.pool.get().await?;
    let after: Value = connection.query_one(query, &[&id]).await?.get(0);
    assert_eq!(after, before);
    assert!(recorder.messages.lock().unwrap().is_empty());
    drop(connection);
    runtime.stop().await;
    Ok(())
}
