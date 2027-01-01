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

/// Starts the channel as it is stored, which restores its chats.
async fn start_stored_channel(rig: &Rig, owner: &CommsActivation, name: &str) -> Result<()> {
    let stored = store::channel_by_name(&rig.pool, name)
        .await?
        .context("stored transcript channel")?;
    owner
        .operator_io()
        .context("restarted native operator")?
        .start_channel(&stored)
        .await
        .map_err(sink_failure)
}

/// Leaves the stored target without a start, as a writer that knows none does.
async fn forget_start(rig: &Rig, channel: &ChannelConfig) -> Result<()> {
    let changed = rig
        .pool
        .get()
        .await?
        .execute(
            "UPDATE comms_channels SET config_json = config_json - 'telegram_agent_target_starts' \
             WHERE id = $1",
            &[&channel.id],
        )
        .await?;
    assert_eq!(changed, 1, "the stored channel");
    Ok(())
}

/// Row 25: a new owner that has not restored a chat yet answers the start from the stored
/// target, so a channel that never comes up holds no pass. A session without a target, and
/// one whose channel is disabled, have no start.
#[tokio::test]
async fn a_new_owner_answers_a_start_before_it_restored_the_chat() -> Result<()> {
    let (rig, telegram, session, channel) = attached_at_size(500).await?;
    let project = rig.project().await?;
    let unattached = rig.session(project, "active", "codex", None).await?;
    rig.activation.runtime().stop().await;

    let restarted = restart_transcript_owner(&rig, &telegram)?;
    let mirror = restarted.new_transcript_mirror();
    let session_id = session.to_string();
    let early = mirror
        .transcript_mirror_start_offset(&session_id)
        .await?
        .context("the stored target has a start")?;
    assert_eq!((early.offset, early.expired), (500, false));
    let other = mirror
        .transcript_mirror_start_offset(&unattached.to_string())
        .await?;
    assert_eq!(other, None, "a session no target names");

    for (enabled, start) in [(false, None), (true, Some(500))] {
        rig.pool
            .get()
            .await?
            .execute(
                "UPDATE comms_channels SET enabled = $2 WHERE id = $1",
                &[&channel.id, &enabled],
            )
            .await?;
        let answer = mirror.transcript_mirror_start_offset(&session_id).await?;
        assert_eq!(answer.map(|known| known.offset), start, "enabled {enabled}");
    }

    start_stored_channel(&rig, &restarted, &channel.name).await?;
    let known = mirror
        .transcript_mirror_start_offset(&session_id)
        .await?
        .context("the restored holder has a start")?;
    assert_eq!((known.offset, known.expired), (500, false));
    restarted.runtime().stop().await;
    Ok(())
}

/// While the chat is not restored, a reply reaches no owner: the answer says so, which keeps
/// the later replies of the pass behind it. Once the channel is up it is sent once.
#[tokio::test]
async fn a_reply_to_a_chat_that_is_not_restored_yet_reaches_no_owner() -> Result<()> {
    let (rig, telegram, session, channel) = attached_at_size(500).await?;
    rig.activation.runtime().stop().await;

    let restarted = restart_transcript_owner(&rig, &telegram)?;
    let mirror = restarted.new_transcript_mirror();
    let session_id = session.to_string();
    let order = block_order(0);
    let sent = mirror
        .mirror_session_message(&session_id, "turn-b#0", "synthetic", Some(&order))
        .await;
    assert_eq!(sent, Err(MirrorError::SeamUnavailable), "send");
    let held = mirror
        .hold_transcript_message(&session_id, "turn-b#0", "synthetic", &order)
        .await;
    assert_eq!(held, Err(MirrorError::SeamUnavailable), "hold");
    assert!(telegram.calls("sendMessage").is_empty());

    start_stored_channel(&rig, &restarted, &channel.name).await?;
    for _ in 0..2 {
        mirror
            .mirror_session_message(&session_id, "turn-b#0", "synthetic", Some(&order))
            .await?;
    }
    assert_eq!(telegram.calls("sendMessage").len(), 1);
    restarted.runtime().stop().await;
    Ok(())
}

/// A stored target without a start begins at the end of the transcript, which is stored at
/// once, so a later read and the restore keep it although the transcript has grown.
#[tokio::test]
async fn a_stored_target_without_a_start_keeps_the_first_end_it_is_given() -> Result<()> {
    let (rig, telegram, session, channel) = attached_at_size(500).await?;
    rig.activation.runtime().stop().await;
    forget_start(&rig, &channel).await?;

    let restarted = restart_transcript_owner(&rig, &telegram)?;
    let mirror = restarted.new_transcript_mirror();
    let session_id = session.to_string();
    let first = mirror
        .transcript_mirror_start_offset(&session_id)
        .await?
        .context("the stored target has a start")?;
    assert_eq!((first.offset, first.expired), (500, false));
    let conversation = format!("dm:{CHAT}");
    let start = rig.config(&channel).await?["telegram_agent_target_starts"][&conversation].clone();
    assert_eq!(start["session"], json!(session));
    assert_eq!(start["offset"], 500, "the new start is stored at once");

    let transcript = rig.home.path().canonicalize()?.join("attached.jsonl");
    std::fs::write(&transcript, vec![b'x'; 900])?;
    let again = mirror.transcript_mirror_start_offset(&session_id).await?;
    assert_eq!(again.map(|known| known.offset), Some(500), "before");
    start_stored_channel(&rig, &restarted, &channel.name).await?;
    let restored = mirror.transcript_mirror_start_offset(&session_id).await?;
    assert_eq!(restored.map(|known| known.offset), Some(500), "restored");
    restarted.runtime().stop().await;
    Ok(())
}

/// A start that cannot be read or stored fails the read, which the next pass repeats. It is
/// never answered as "no attachment".
#[tokio::test]
async fn a_start_that_cannot_be_read_or_stored_fails_the_read() -> Result<()> {
    let (rig, telegram, session, channel) = attached_at_size(500).await?;
    rig.activation.runtime().stop().await;

    let restarted = restart_transcript_owner(&rig, &telegram)?;
    let mirror = restarted.new_transcript_mirror();
    let session_id = session.to_string();
    let root = rig.home.path().canonicalize()?;
    let (transcript, away) = (root.join("attached.jsonl"), root.join("away.jsonl"));
    std::fs::rename(&transcript, &away)?;
    let unreadable = mirror.transcript_mirror_start_offset(&session_id).await;
    assert!(
        matches!(unreadable, Err(MirrorError::Failed(_))),
        "{unreadable:?}"
    );
    std::fs::rename(&away, &transcript)?;
    let known = mirror.transcript_mirror_start_offset(&session_id).await?;
    assert_eq!(known.map(|known| known.offset), Some(500), "readable again");

    forget_start(&rig, &channel).await?;
    fixture_schema_change(
        &rig,
        format!(
            "ALTER TABLE comms_channels ADD CONSTRAINT refuse_transcript_start CHECK \
             (id <> '{}'::uuid OR config_json #>> \
                 '{{telegram_agent_target_starts,dm:{CHAT}}}' IS NULL)",
            channel.id,
        ),
    )
    .await?;
    let refused = mirror.transcript_mirror_start_offset(&session_id).await;
    assert!(
        matches!(refused, Err(MirrorError::Failed(_))),
        "{refused:?}"
    );
    fixture_schema_change(
        &rig,
        "ALTER TABLE comms_channels DROP CONSTRAINT refuse_transcript_start".to_owned(),
    )
    .await?;
    let stored = mirror.transcript_mirror_start_offset(&session_id).await?;
    assert_eq!(stored.map(|known| known.offset), Some(500), "stored again");
    let start =
        rig.config(&channel).await?["telegram_agent_target_starts"][&format!("dm:{CHAT}")].clone();
    assert_eq!(start["offset"], 500);
    restarted.runtime().stop().await;
    Ok(())
}

/// A start read that waits for the gate behind a detach finds the target gone and does not
/// write it back.
#[tokio::test]
async fn a_start_read_after_a_detach_leaves_the_target_cleared() -> Result<()> {
    let (rig, telegram, session, channel) = attached_at_size(500).await?;
    let project = serde_json::from_value(channel.config_json["operator_project_id"].clone())?;
    rig.activation.runtime().stop().await;
    forget_start(&rig, &channel).await?;

    let restarted = restart_transcript_owner(&rig, &telegram)?;
    let mirror = restarted.new_transcript_mirror();
    let session_id = session.to_string();
    let operator = restarted.operator_io().context("restarted operator")?;
    let tools = binding_registry(operator)?;
    let mut connection = rig.pool.get().await?;
    let locker = backend_pid(&connection).await?;
    let transaction = connection.transaction().await?;
    transaction
        .query_one(
            "SELECT id FROM comms_channels WHERE id = $1 FOR UPDATE",
            &[&channel.id],
        )
        .await?;

    // The restore holds the gate while it waits to store the missing start.
    let start = start_stored_channel(&rig, &restarted, &channel.name);
    tokio::pin!(start);
    tokio::select! {
        blocked = wait_until_blocks(&rig, locker) => blocked?,
        finished = &mut start => anyhow::bail!("restored without storing a start: {finished:?}"),
    }
    let detach = tools.call(
        "gobby-communications",
        "detach_conversation",
        binding_context(&rig, project, session),
        json!({"channel": channel.name, "conversation_id": format!("dm:{CHAT}")}),
    );
    tokio::pin!(detach);
    let read = mirror.transcript_mirror_start_offset(&session_id);
    tokio::pin!(read);
    // The gate is fair, so the detach that queues first also ends first.
    let queued = std::time::Duration::from_millis(500);
    let early = tokio::time::timeout(queued, &mut detach).await;
    assert!(early.is_err(), "the detach waits for the gate: {early:?}");
    let early = tokio::time::timeout(queued, &mut read).await;
    assert!(early.is_err(), "the read waits for the gate: {early:?}");
    transaction.commit().await?;
    drop(connection);

    let (started, detached, answer) = tokio::join!(start, detach, read);
    started?;
    let detached = detached?;
    assert_ne!(detached["success"], json!(false), "{detached}");
    assert_eq!(answer?, None, "the chat is gone");
    assert_eq!(
        rig.config(&channel).await?["telegram_agent_targets"],
        json!({})
    );
    restarted.runtime().stop().await;
    Ok(())
}

/// Names `holder` in the channel's stored target by a settings update, which knows no start.
async fn store_target_by_settings(rig: &Rig, channel: &ChannelConfig, holder: Uuid) -> Result<()> {
    let root = rig.home.path().canonicalize()?;
    let owner = NativeChannels::new(NativeChannelParts {
        pool: rig.pool.clone(),
        machine_id: rig.machine,
        secrets: Arc::new(SecretStore::new(rig.pool.clone(), root)),
        runtime: rig.activation.runtime().clone(),
    });
    let conversation = format!("dm:{CHAT}");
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
        rig.config(channel).await?["telegram_agent_targets"][&conversation],
        json!(holder)
    );
    Ok(())
}

/// A chat detached and stored again by a settings update, while its channel is down, begins at
/// the end of the transcript of that moment. The start remembered from before the detach is
/// not answered, and the new one is stored.
#[tokio::test]
async fn a_target_stored_again_after_a_detach_gets_a_new_start() -> Result<()> {
    let (rig, _telegram, session, channel) = attached_at_size(500).await?;
    let project = serde_json::from_value(channel.config_json["operator_project_id"].clone())?;
    let conversation = format!("dm:{CHAT}");
    let operator = rig.activation.operator_io().context("native operator")?;
    let detached = binding_registry(operator)?
        .call(
            "gobby-communications",
            "detach_conversation",
            binding_context(&rig, project, session),
            json!({"channel": channel.name, "conversation_id": conversation}),
        )
        .await?;
    assert_ne!(detached["success"], json!(false), "{detached}");
    rig.activation.runtime().stop().await;

    let transcript = rig.home.path().canonicalize()?.join("attached.jsonl");
    std::fs::write(&transcript, vec![b'x'; 900])?;
    store_target_by_settings(&rig, &channel, session).await?;
    let mirror = rig.activation.new_transcript_mirror();
    let session_id = session.to_string();
    for size in [900, 1200] {
        std::fs::write(&transcript, vec![b'x'; size])?;
        let known = mirror.transcript_mirror_start_offset(&session_id).await?;
        assert_eq!(known.map(|known| known.offset), Some(900), "at {size}");
    }
    let start = rig.config(&channel).await?["telegram_agent_target_starts"][&conversation].clone();
    assert_eq!(start["session"], json!(session));
    assert_eq!(start["offset"], 900, "the new start is stored at once");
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
    for holder in [successor, session] {
        store_target_by_settings(&rig, &channel, holder).await?;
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
