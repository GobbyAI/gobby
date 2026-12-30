//! A final refusal of a held message, and the start of a chat that left its session and came
//! back without one.

use gobby_comms::channels::{ChannelUpdate, CommsChannels};
use gobby_comms::model::ChannelConfig;
use gobby_daemon::comms_activation::channel_owner::{NativeChannelParts, NativeChannels};
use gobby_sessions::transcript_mirror::MirrorError;

use super::*;

/// Row 20: a hold is refused for good only when the stored row was read and belongs to
/// another session or key. An unavailable store keeps the retryable error.
#[tokio::test]
async fn a_hold_is_refused_for_good_only_by_another_messages_row() -> Result<()> {
    let (rig, _telegram, session) = rig_with_channel(true).await?;
    let project = rig.project().await?;
    let other = rig.session(project, "active", "codex", None).await?;
    let mirror = rig.activation.new_transcript_mirror();
    let session_id = session.to_string();
    let foreign_session = format!("session_id = '{other}'");
    let foreign_key =
        "metadata_json = jsonb_set(metadata_json, '{transcript_message_id}', '\"another\"')";
    for (key, index, change) in [
        ("turn-b#0", 0, foreign_session.as_str()),
        ("turn-b", 1, foreign_key),
    ] {
        let order = block_order(index);
        mirror
            .hold_transcript_message(&session_id, key, "synthetic", &order)
            .await?;
        // No product writer gives a stored row to another session or key.
        let changed = rig
            .pool
            .get()
            .await?
            .execute(
                &format!(
                    "UPDATE comms_messages SET {change} \
                     WHERE metadata_json->>'transcript_message_id' = $1"
                ),
                &[&key],
            )
            .await?;
        assert_eq!(changed, 1, "the held row of {key}");
        assert_eq!(
            mirror
                .hold_transcript_message(&session_id, key, "synthetic", &order)
                .await,
            Err(MirrorError::Refused),
            "{key}"
        );
    }

    fixture_schema_change(
        &rig,
        "ALTER TABLE comms_messages RENAME TO comms_messages_away".to_owned(),
    )
    .await?;
    let unavailable = mirror
        .hold_transcript_message(&session_id, "turn-b#2", "synthetic", &block_order(2))
        .await;
    assert!(
        matches!(unavailable, Err(MirrorError::Failed(_))),
        "{unavailable:?}"
    );
    rig.activation.runtime().stop().await;
    Ok(())
}

/// A session attached to the chat while its transcript has `size` bytes, and its channel.
async fn attached_at_size(size: usize) -> Result<(Rig, TelegramLoopback, Uuid, ChannelConfig)> {
    let (rig, telegram, session) = rig_with_channel(false).await?;
    let transcript = rig.home.path().canonicalize()?.join("attached.jsonl");
    std::fs::write(&transcript, vec![b'x'; size])?;
    rig.set_transcript(session, &transcript).await?;
    let channel = store::channel_by_name(&rig.pool, "native-transcript")
        .await?
        .context("stored transcript channel")?;
    let project = serde_json::from_value(channel.config_json["operator_project_id"].clone())?;
    let operator = rig.activation.operator_io().context("native operator")?;
    bind_session(
        &binding_registry(operator)?,
        binding_context(&rig, project, session),
        &channel,
        session,
    )
    .await?;
    Ok((rig, telegram, session, channel))
}

/// Row 24: byte 0 is a known start, which an unknown one is not.
#[tokio::test]
async fn an_attachment_to_an_empty_transcript_has_a_known_start() -> Result<()> {
    let (rig, _telegram, session, _channel) = attached_at_size(0).await?;
    let known = rig
        .activation
        .new_transcript_mirror()
        .transcript_mirror_start_offset(&session.to_string())
        .await?
        .context("the attachment has a start")?;
    assert_eq!((known.offset, known.expired), (0, false));
    rig.activation.runtime().stop().await;
    Ok(())
}

/// Row 25: until a new owner has restored a chat, the session its stored target names answers a
/// retryable error, so no pass moves past its replies. A session without a target, and one
/// whose channel is disabled, go on.
#[tokio::test]
async fn a_new_owner_reads_no_start_before_it_restored_the_chat() -> Result<()> {
    let (rig, telegram, session, channel) = attached_at_size(500).await?;
    let project = rig.project().await?;
    let unattached = rig.session(project, "active", "codex", None).await?;
    rig.activation.runtime().stop().await;

    let restarted = restart_transcript_owner(&rig, &telegram)?;
    let mirror = restarted.new_transcript_mirror();
    let session_id = session.to_string();
    let early = mirror.transcript_mirror_start_offset(&session_id).await;
    assert!(matches!(early, Err(MirrorError::Failed(_))), "{early:?}");
    let other = mirror
        .transcript_mirror_start_offset(&unattached.to_string())
        .await?;
    assert_eq!(other, None, "a session no target names");

    for (enabled, waits) in [(false, false), (true, true)] {
        rig.pool
            .get()
            .await?
            .execute(
                "UPDATE comms_channels SET enabled = $2 WHERE id = $1",
                &[&channel.id, &enabled],
            )
            .await?;
        let answer = mirror.transcript_mirror_start_offset(&session_id).await;
        assert_eq!(answer.is_err(), waits, "enabled {enabled}: {answer:?}");
    }

    let stored = store::channel_by_name(&rig.pool, &channel.name)
        .await?
        .context("enabled transcript channel")?;
    restarted
        .operator_io()
        .context("restarted native operator")?
        .start_channel(&stored)
        .await
        .map_err(sink_failure)?;
    let known = mirror
        .transcript_mirror_start_offset(&session_id)
        .await?
        .context("the restored holder has a start")?;
    assert_eq!((known.offset, known.expired), (500, false));
    restarted.runtime().stop().await;
    Ok(())
}

/// Row 23: the chat goes from A to B and back to A by settings updates, which know no start.
/// The next owner begins A at the end of its transcript and stores that start.
#[tokio::test]
async fn a_chat_that_returns_without_a_start_begins_at_the_end() -> Result<()> {
    let (rig, telegram, session) = rig_with_channel(false).await?;
    let transcript = rig.home.path().canonicalize()?.join("returning.jsonl");
    std::fs::write(&transcript, vec![b'x'; 500])?;
    rig.set_transcript(session, &transcript).await?;
    let channel = store::channel_by_name(&rig.pool, "native-transcript")
        .await?
        .context("stored transcript channel")?;
    let project = serde_json::from_value(channel.config_json["operator_project_id"].clone())?;
    let successor = rig.session(project, "active", "codex", None).await?;
    let conversation = format!("dm:{CHAT}");
    let operator = rig.activation.operator_io().context("native operator")?;
    bind_session(
        &binding_registry(operator)?,
        binding_context(&rig, project, session),
        &channel,
        session,
    )
    .await?;
    let start = rig.config(&channel).await?["telegram_agent_target_starts"][&conversation].clone();
    assert_eq!(start["session"], json!(session));
    assert_eq!(start["offset"], 500, "the attachment's own start");

    std::fs::write(&transcript, vec![b'x'; 900])?;
    let root = rig.home.path().canonicalize()?;
    let owner = NativeChannels::new(NativeChannelParts {
        pool: rig.pool.clone(),
        machine_id: rig.machine,
        secrets: Arc::new(SecretStore::new(rig.pool.clone(), root)),
        runtime: rig.activation.runtime().clone(),
    });
    for holder in [successor, session] {
        let mut config = channel.config_json.clone();
        config.remove("bot_token");
        config.insert(
            "telegram_agent_targets".to_owned(),
            json!({conversation.as_str(): holder}),
        );
        let update = ChannelUpdate {
            name: None,
            config: Some(config),
            enabled: None,
            secrets: None,
        };
        owner
            .update(channel.id, update)
            .await
            .map_err(|error| anyhow::anyhow!("settings update: {error:?}"))?;
        assert_eq!(
            rig.config(&channel).await?["telegram_agent_targets"][&conversation],
            json!(holder)
        );
    }
    rig.activation.runtime().stop().await;

    let restarted = restart_transcript_owner(&rig, &telegram)?;
    let stored = store::channel_by_name(&rig.pool, &channel.name)
        .await?
        .context("updated transcript channel")?;
    restarted
        .operator_io()
        .context("restarted native operator")?
        .start_channel(&stored)
        .await
        .map_err(sink_failure)?;
    let known = restarted
        .new_transcript_mirror()
        .transcript_mirror_start_offset(&session.to_string())
        .await?
        .context("the returning holder has a start")?;
    assert_eq!((known.offset, known.expired), (900, false));
    let start = rig.config(&channel).await?["telegram_agent_target_starts"][&conversation].clone();
    assert_eq!(start["session"], json!(session));
    assert_eq!(start["offset"], 900, "the new start is stored at once");
    restarted.runtime().stop().await;
    Ok(())
}
