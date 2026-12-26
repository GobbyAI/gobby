use std::sync::Arc;

use anyhow::{Context, Result};
use gobby_comms::store::{self, MessageQuery};
use gobby_core::write_fence::WriteFence;
use serde_json::{Map, json};
use uuid::Uuid;

use super::{
    BuilderAdmission, CHAT, OperatorIoInputs, Rig, TelegramAdapter, TelegramLoopback, bind_session,
    binding_context, binding_registry, sink_failure, telegram_channel,
};

#[tokio::test]
async fn attached_reply_is_reserved_sent_and_replayed_once() -> Result<()> {
    let (rig, telegram, session) = rig_with_channel(true).await?;
    let mirror = rig.activation.new_transcript_mirror();
    let session_id = session.to_string();
    let order = Map::from_iter([
        ("transcript_turn_id".to_owned(), json!("turn-a")),
        ("transcript_block_index".to_owned(), json!(0)),
        ("callback_action".to_owned(), json!("foreign-marker")),
    ]);
    for _ in 0..2 {
        let mirrored = mirror
            .mirror_session_message(&session_id, "turn-a", "synthetic transcript", Some(&order))
            .await;
        assert_eq!(mirrored, Ok(()), "one attached reply must send or replay");
    }

    let provider_calls = telegram.calls("sendMessage");
    assert_eq!(provider_calls.len(), 1);
    assert_eq!(provider_calls[0]["chat_id"], CHAT);
    assert!(
        provider_calls[0]["text"]
            .as_str()
            .is_some_and(|text| text.contains("synthetic transcript"))
    );
    let rows = store::list_messages(&rig.pool, &MessageQuery::default()).await?;
    let stored: Vec<_> = rows
        .iter()
        .filter(|row| row.session_id == Some(session))
        .collect();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].status, "sent");
    assert_eq!(stored[0].metadata_json["transcript_message_id"], "turn-a");
    assert!(stored[0].metadata_json.get("callback_action").is_none());
    rig.activation.runtime().stop().await;
    Ok(())
}

#[tokio::test]
async fn an_unattached_session_never_falls_back_to_the_active_channel() -> Result<()> {
    let (rig, telegram, session) = rig_with_channel(false).await?;
    let session_id = session.to_string();
    let mirror = rig.activation.new_transcript_mirror();
    let order = block_order(0);
    assert_eq!(
        mirror
            .mirror_session_message(&session_id, "turn-b", "unattached text", Some(&order))
            .await,
        Ok(())
    );
    assert!(telegram.calls("sendMessage").is_empty());
    assert!(
        !mirror
            .get_transcript_delivery(&session_id, "turn-b")
            .await?
    );
    rig.activation.runtime().stop().await;
    Ok(())
}

#[tokio::test]
async fn later_block_waits_after_a_refused_send() -> Result<()> {
    let (rig, telegram, session) = rig_with_channel(true).await?;
    telegram
        .requests
        .lock()
        .expect("loopback requests")
        .refuse_sends = true;
    let session_id = session.to_string();
    let mirror = rig.activation.new_transcript_mirror();
    let first_order = block_order(0);
    let final_order = block_order(1);
    assert!(
        mirror
            .mirror_session_message(&session_id, "turn-b#0", "part one", Some(&first_order))
            .await
            .is_err()
    );
    assert_eq!(
        telegram.calls("sendMessage").len(),
        1,
        "the provider refused the first block"
    );
    mirror
        .hold_transcript_message(&session_id, "turn-b", "part two", &final_order)
        .await?;

    let rows = store::list_messages(&rig.pool, &MessageQuery::default()).await?;
    let first = rows
        .iter()
        .find(|row| row.metadata_json["transcript_message_id"] == "turn-b#0")
        .context("first block reservation")?;
    let second = rows
        .iter()
        .find(|row| row.metadata_json["transcript_message_id"] == "turn-b")
        .context("held final block reservation")?;
    assert_eq!(first.status, "failed");
    assert_eq!(first.metadata_json["transcript_delivery_attempt"], 1);
    assert_eq!(second.status, "failed");
    assert_eq!(second.metadata_json["transcript_delivery_attempt"], 0);
    assert_eq!(telegram.calls("sendMessage").len(), 1);
    rig.activation.runtime().stop().await;
    Ok(())
}

fn block_order(index: u32) -> Map<String, serde_json::Value> {
    Map::from_iter([
        ("transcript_turn_id".to_owned(), json!("turn-b")),
        ("transcript_block_index".to_owned(), json!(index)),
    ])
}

async fn rig_with_channel(attach: bool) -> Result<(Rig, TelegramLoopback, Uuid)> {
    let telegram = TelegramLoopback::new().await?;
    let root = telegram.root.clone();
    let rig = Rig::with_operator_inputs(
        [],
        telegram.config(),
        OperatorIoInputs {
            stt_engine: None,
            transcript_roots: Vec::new(),
            telegram_adapter: Some(Arc::new(move |writer| {
                TelegramAdapter::with_api_root(&root, writer)
                    .with_callback_admission(Arc::new(BuilderAdmission))
            })),
        },
    )
    .await?;
    let deployment = "native-transcript-fixture";
    rig.pool
        .get()
        .await?
        .execute(
            "INSERT INTO deployment_runtime \
             (deployment_token, fencing_epoch, grant_signing_secret) VALUES ($1, 1, 'synthetic')",
            &[&deployment],
        )
        .await?;
    rig.pool.rebind_fence(WriteFence::new(deployment, 1));
    let project = rig.project().await?;
    let session = rig.session(project, "active", "codex", None).await?;
    let channel = telegram_channel("native-transcript", project);
    rig.seed_channel(&channel).await?;
    let operator = rig.activation.operator_io().context("native operator")?;
    operator
        .start_channel(&channel)
        .await
        .map_err(sink_failure)?;
    if attach {
        let tools = binding_registry(operator)?;
        bind_session(
            &tools,
            binding_context(&rig, project, session),
            &channel,
            session,
        )
        .await?;
    }
    Ok((rig, telegram, session))
}
