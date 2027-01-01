use std::sync::Arc;

use anyhow::{Context, Result};
use gobby_comms::store::{self, MessageQuery};
use gobby_core::family::FramePublisher;
use serde_json::{Map, json};
use uuid::Uuid;

#[path = "transcript_delivery/sender.rs"]
mod sender;
#[path = "transcript_delivery/stored_start.rs"]
mod stored_start;

use super::browser_events::{Browser, only_frame};
use super::{
    Adapters, BuilderAdmission, CHAT, CommsActions, CommsActivation, ConfigEpoch,
    NativeCommsInputs, OperatorIoInputs, Rig, SecretStore, TelegramAdapter, TelegramLoopback,
    backend_pid, bind_session, binding_context, binding_registry, config_channel,
    fixture_schema_change, sink_failure, telegram_channel, wait_until_blocks,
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

/// Python's `_deliver_message` reports each attempt's stored outcome, sent or failed.
#[tokio::test]
async fn a_reply_publishes_one_event_with_its_stored_outcome() -> Result<()> {
    for (refused, status) in [(false, "sent"), (true, "failed")] {
        let browser = Browser::new(false);
        let (rig, telegram, session) = rig_with_publisher(true, Some(browser.clone())).await?;
        let requests = &telegram.requests;
        requests.lock().expect("loopback requests").refuse_sends = refused;
        let mirror = rig.activation.new_transcript_mirror();
        let session_id = session.to_string();
        let order = block_order(0);
        let mirrored = mirror
            .mirror_session_message(&session_id, "turn-b", "synthetic reply", Some(&order))
            .await;
        assert_eq!(mirrored.is_err(), refused, "{status}");

        let frame = only_frame(&browser.take(), status);
        assert_eq!(frame["event"], "comms.message_sent", "{status}");
        let rows = store::list_messages(&rig.pool, &MessageQuery::default()).await?;
        let stored = rows
            .iter()
            .find(|row| row.metadata_json["transcript_message_id"] == "turn-b")
            .context("the stored reply")?;
        assert_eq!(stored.status, status);
        let message = &frame["message"];
        assert_eq!(message["id"], json!(stored.id), "{status}");
        assert_eq!(message["status"], status);
        assert_eq!(message["content"], json!(stored.content), "{status}");

        if !refused {
            let replayed = mirror
                .mirror_session_message(&session_id, "turn-b", "synthetic reply", Some(&order))
                .await;
            assert_eq!(replayed, Ok(()));
            assert_eq!(browser.take(), vec![], "a replay sends nothing");
        }
        rig.activation.runtime().stop().await;
    }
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

/// The project is checked when a session is attached. One that later moves to another project
/// keeps its private chat and its group, as in Python.
#[tokio::test]
async fn a_moved_session_still_reaches_its_chat_and_its_group() -> Result<()> {
    for (kind, chat) in [("group", "-1004200"), ("dm", CHAT)] {
        let conversation = format!("{kind}:{chat}");
        let (rig, telegram, session) = rig_with_channel(false).await?;
        let channel = store::channel_by_name(&rig.pool, "native-transcript")
            .await?
            .context("stored transcript channel")?;
        let project = serde_json::from_value(channel.config_json["operator_project_id"].clone())?;
        let operator = rig.activation.operator_io().context("native operator")?;
        let attached = binding_registry(operator)?
            .call(
                "gobby-communications",
                "attach_conversation",
                binding_context(&rig, project, session),
                json!({"channel": channel.name, "conversation_id": conversation}),
            )
            .await?;
        assert_eq!(attached["session_id"], json!(session), "{attached}");
        let elsewhere = rig.project().await?;
        let moved = rig
            .pool
            .get()
            .await?
            .execute(
                "UPDATE sessions SET project_id = $1 WHERE id = $2",
                &[&elsewhere, &session],
            )
            .await?;
        assert_eq!(moved, 1, "{conversation}");
        let queued = seed_transcript_queue(&rig, channel.id, session).await?;

        let mirrored = rig
            .activation
            .new_transcript_mirror()
            .mirror_session_message(
                &session.to_string(),
                "turn-b",
                "after the move",
                Some(&block_order(0)),
            )
            .await;
        assert_eq!(mirrored, Ok(()), "{conversation}");
        let calls = telegram.calls("sendMessage");
        assert_eq!(calls.len(), 1, "{conversation}");
        assert_eq!(calls[0]["chat_id"], chat, "{conversation}");
        // The queued rows name no route, so neither conversation may send them.
        for (id, _) in queued {
            let row = store::get_message(&rig.pool, id)
                .await?
                .context("queued transcript row")?;
            assert_eq!(row.status, "cancelled", "{conversation}");
        }
        rig.activation.runtime().stop().await;
    }
    Ok(())
}

#[tokio::test]
async fn a_rejected_managed_detach_preserves_the_target_and_transcript_queue() -> Result<()> {
    let (rig, telegram, session) = rig_with_channel(true).await?;
    let channel = store::channel_by_name(&rig.pool, "native-transcript")
        .await?
        .context("stored transcript channel")?;
    let project = serde_json::from_value(channel.config_json["operator_project_id"].clone())?;
    let operator = rig.activation.operator_io().context("native operator")?;
    let tools = binding_registry(operator)?;
    let conversation = format!("dm:{CHAT}");
    let before = rig.config(&channel).await?;
    assert_eq!(
        before["telegram_agent_targets"][&conversation],
        json!(session)
    );
    let expected = seed_transcript_queue(&rig, channel.id, session).await?;
    fixture_schema_change(
        &rig,
        format!(
            "ALTER TABLE comms_channels ADD CONSTRAINT keep_transcript_target CHECK \
             (id <> '{}'::uuid OR config_json #>> \
                 '{{telegram_agent_targets,{conversation}}}' IS NOT DISTINCT FROM '{session}')",
            channel.id,
        ),
    )
    .await?;

    let detach = || {
        tools.call(
            "gobby-communications",
            "detach_conversation",
            binding_context(&rig, project, session),
            json!({"channel": channel.name, "conversation_id": conversation}),
        )
    };
    let rejected = detach().await?;
    assert_eq!(rejected["success"], json!(false));
    assert_eq!(rig.config(&channel).await?, before);
    for (id, status) in expected {
        let queued = store::get_message(&rig.pool, id)
            .await?
            .context("preexisting transcript row")?;
        assert_eq!(queued.status, status, "rollback preserves the queued row");
    }

    fixture_schema_change(
        &rig,
        "ALTER TABLE comms_channels DROP CONSTRAINT keep_transcript_target".to_owned(),
    )
    .await?;
    let detached = detach().await?;
    assert_ne!(detached["success"], json!(false));
    assert_eq!(
        rig.config(&channel).await?["telegram_agent_targets"],
        json!({})
    );
    for (id, _) in expected {
        let queued = store::get_message(&rig.pool, id)
            .await?
            .context("cancelled transcript row")?;
        assert_eq!(queued.status, "cancelled");
    }
    assert!(telegram.calls("sendMessage").is_empty());
    rig.activation.runtime().stop().await;
    Ok(())
}

#[tokio::test]
async fn an_unknown_detach_commit_unpublishes_the_binding_and_keeps_the_queue() -> Result<()> {
    let (rig, telegram, session) = rig_with_channel(true).await?;
    let channel = store::channel_by_name(&rig.pool, "native-transcript")
        .await?
        .context("stored transcript channel")?;
    let project = serde_json::from_value(channel.config_json["operator_project_id"].clone())?;
    let operator = rig.activation.operator_io().context("native operator")?;
    let tools = binding_registry(operator)?;
    let conversation = format!("dm:{CHAT}");
    let before = rig.config(&channel).await?;
    let expected = seed_transcript_queue(&rig, channel.id, session).await?;
    let mut queue_before = Vec::new();
    for (id, status) in expected {
        let queued = store::get_message(&rig.pool, id)
            .await?
            .context("seeded transcript row")?;
        assert_eq!(
            queued.status, status,
            "fixture must have the expected status"
        );
        assert_eq!(queued.session_id, Some(session));
        assert_eq!(queued.channel_id, channel.id);
        queue_before.push(queued);
    }
    fixture_schema_change(
        &rig,
        "CREATE SEQUENCE transcript_detach_fault_fired;
         CREATE FUNCTION transcript_detach_fault() RETURNS trigger LANGUAGE plpgsql
         SECURITY DEFINER AS $$ BEGIN
             PERFORM nextval('transcript_detach_fault_fired');
             PERFORM pg_terminate_backend(pg_backend_pid()); RETURN NULL;
         END $$;
         CREATE CONSTRAINT TRIGGER transcript_detach_fault AFTER UPDATE ON comms_channels
         DEFERRABLE INITIALLY DEFERRED FOR EACH ROW
         EXECUTE FUNCTION transcript_detach_fault();"
            .to_owned(),
    )
    .await?;

    let result = tools
        .call(
            "gobby-communications",
            "detach_conversation",
            binding_context(&rig, project, session),
            json!({"channel": channel.name, "conversation_id": conversation}),
        )
        .await?;
    assert_eq!(result["success"], json!(false));
    let fired: bool = rig
        .pool
        .get()
        .await?
        .query_one("SELECT is_called FROM transcript_detach_fault_fired", &[])
        .await?
        .try_get(0)?;
    assert!(fired, "the deferred fault fired at commit");
    assert_eq!(rig.config(&channel).await?, before);
    let listed = tools
        .call(
            "gobby-communications",
            "list_conversation_attachments",
            binding_context(&rig, project, session),
            json!({}),
        )
        .await?;
    assert_eq!(listed["attachments"], json!([]));
    rig.activation
        .new_transcript_mirror()
        .retry_transcript_deliveries(&session.to_string())
        .await?;
    for before in queue_before {
        let queued = store::get_message(&rig.pool, before.id)
            .await?
            .context("rolled-back transcript row")?;
        assert_eq!(
            queued, before,
            "retry preserves the queue after an unknown detach"
        );
    }
    assert!(telegram.calls("sendMessage").is_empty());
    rig.activation.runtime().stop().await;
    Ok(())
}

#[tokio::test]
async fn a_restarted_owner_never_sees_a_new_target_with_the_old_queue() -> Result<()> {
    let (rig, telegram, session) = rig_with_channel(false).await?;
    let channel = store::channel_by_name(&rig.pool, "native-transcript")
        .await?
        .context("stored transcript channel")?;
    let project = serde_json::from_value(channel.config_json["operator_project_id"].clone())?;
    let operator = rig.activation.operator_io().context("native operator")?;
    let tools = binding_registry(operator)?;
    let queued = seed_transcript_queue(&rig, channel.id, session).await?;
    let mut connection = rig.pool.get().await?;
    let locker = backend_pid(&connection).await?;
    let transaction = connection.transaction().await?;
    transaction
        .query_one(
            "SELECT id FROM comms_messages WHERE id = $1 FOR UPDATE",
            &[&queued[0].0],
        )
        .await?;

    let attach = bind_session(
        &tools,
        binding_context(&rig, project, session),
        &channel,
        session,
    );
    tokio::pin!(attach);
    tokio::select! {
        blocked = wait_until_blocks(&rig, locker) => blocked?,
        finished = &mut attach => anyhow::bail!("attach finished before retiring its queue: {finished:?}"),
    }
    let during = rig.config(&channel).await?;
    transaction.commit().await?;
    drop(connection);
    attach.await?;
    assert_eq!(
        during["telegram_agent_targets"],
        json!({}),
        "a target is not durable while its queue cancellation is blocked"
    );

    rig.activation.runtime().stop().await;
    assert!(
        assert_restart_restores_retired_attachment(&rig, &telegram, &channel.name, session, queued)
            .await?
            .is_empty()
    );
    Ok(())
}

#[tokio::test]
async fn committed_same_tuple_reattach_restores_no_old_transcript_queue() -> Result<()> {
    let (rig, telegram, session) = rig_with_channel(false).await?;
    let channel = store::channel_by_name(&rig.pool, "native-transcript")
        .await?
        .context("stored transcript channel")?;
    rig.activation.runtime().stop().await;

    // Only storage participates until the fresh owner is composed. There is no old
    // in-memory holder to publish either durable target mutation.
    let conversation = format!("dm:{CHAT}");
    store::set_telegram_agent_target(
        &rig.pool,
        channel.id,
        &conversation,
        Some(session),
        None,
        &[],
    )
    .await?;
    let queued = seed_transcript_queue(&rig, channel.id, session).await?;
    // Empty caller inputs force the store to find the displaced holder under its row lock.
    store::set_telegram_agent_target(&rig.pool, channel.id, &conversation, None, None, &[]).await?;
    assert_eq!(
        rig.config(&channel).await?["telegram_agent_targets"],
        json!({})
    );
    store::set_telegram_agent_target(
        &rig.pool,
        channel.id,
        &conversation,
        Some(session),
        None,
        &[],
    )
    .await?;
    let new = seed_transcript_row(&rig, channel.id, session, "after-reattach", "pending").await?;
    store::set_telegram_agent_target(
        &rig.pool,
        channel.id,
        &conversation,
        Some(session),
        None,
        &[],
    )
    .await?;

    assert_eq!(
        assert_restart_restores_retired_attachment(&rig, &telegram, &channel.name, session, queued)
            .await?,
        [new]
    );
    let row = store::get_message(&rig.pool, new)
        .await?
        .context("new transcript row")?;
    assert_eq!(row.status, "pending");
    Ok(())
}

async fn assert_restart_restores_retired_attachment(
    rig: &Rig,
    telegram: &TelegramLoopback,
    channel_name: &str,
    session: Uuid,
    queued: [(Uuid, &str); 2],
) -> Result<Vec<Uuid>> {
    let restarted = restart_transcript_owner(rig, telegram)?;
    let stored = store::channel_by_name(&rig.pool, channel_name)
        .await?
        .context("committed transcript channel")?;
    let conversation = format!("dm:{CHAT}");
    assert_eq!(
        stored.config_json["telegram_agent_targets"][&conversation],
        json!(session)
    );
    let project = serde_json::from_value(stored.config_json["operator_project_id"].clone())?;
    let operator = restarted
        .operator_io()
        .context("restarted native operator")?;
    operator
        .start_channel(&stored)
        .await
        .map_err(sink_failure)?;
    let tools = binding_registry(operator)?;
    let attachments = tools
        .call(
            "gobby-communications",
            "list_conversation_attachments",
            binding_context(rig, project, session),
            json!({}),
        )
        .await?;
    assert_eq!(attachments["attachments"][0]["session_id"], json!(session));
    for (id, _) in queued {
        let row = store::get_message(&rig.pool, id)
            .await?
            .context("retired transcript row")?;
        assert_eq!(
            row.status, "cancelled",
            "committed target retired the old queue"
        );
    }
    let ready = gobby_comms::outbound::transcript::retryable(&rig.pool, session).await?;
    assert!(telegram.calls("sendMessage").is_empty());
    restarted.runtime().stop().await;
    Ok(ready.into_iter().map(|row| row.id).collect())
}

fn restart_transcript_owner(rig: &Rig, telegram: &TelegramLoopback) -> Result<CommsActivation> {
    let root = rig.home.path().canonicalize()?;
    let api_root = telegram.root.clone();
    let mut active_values =
        Map::from_iter([("communications.auto_create_sessions".into(), json!(false))]);
    active_values.extend(telegram.config());
    let (_, receiver) = config_channel(ConfigEpoch {
        revision: 1,
        active_values: Arc::new(active_values),
    });
    CommsActivation::compose_with_operator_io(
        true,
        &root,
        receiver,
        NativeCommsInputs {
            pool: rig.pool.clone(),
            machine_id: rig.machine,
            actions: CommsActions::Supplied(rig.actions.clone()),
            adapters: Arc::new(Adapters(Default::default())),
            secrets: Arc::new(SecretStore::new(rig.pool.clone(), root.clone())),
        },
        OperatorIoInputs {
            stt_engine: None,
            chat_backend: None,
            telegram_reply_speech: None,
            publisher: None,
            transcript_roots: vec![root.clone()],
            telegram_adapter: Some(Arc::new(move |writer| {
                TelegramAdapter::with_api_root(&api_root, writer)
                    .with_callback_admission(Arc::new(BuilderAdmission))
            })),
        },
    )
    .map_err(|error| anyhow::anyhow!("recompose operator owner: {error}"))?
    .context("restarted operator owner")
}

async fn seed_transcript_queue(
    rig: &Rig,
    channel_id: Uuid,
    session: Uuid,
) -> Result<[(Uuid, &'static str); 2]> {
    let pending =
        seed_transcript_row(rig, channel_id, session, "queued-pending", "pending").await?;
    let failed = seed_transcript_row(rig, channel_id, session, "queued-failed", "failed").await?;
    Ok([(pending, "pending"), (failed, "failed")])
}

async fn seed_transcript_row(
    rig: &Rig,
    channel_id: Uuid,
    session: Uuid,
    key: &str,
    status: &str,
) -> Result<Uuid> {
    let id = Uuid::new_v4();
    let metadata = json!({"transcript_message_id": key});
    rig.pool
        .get()
        .await?
        .execute(
            "INSERT INTO comms_messages \
             (id, channel_id, direction, content, content_type, session_id, status, metadata_json) \
             VALUES ($1, $2, 'outbound', 'queued transcript', 'text', $3, $4, $5)",
            &[&id, &channel_id, &session, &status, &metadata],
        )
        .await?;
    Ok(id)
}

fn block_order(index: u32) -> Map<String, serde_json::Value> {
    Map::from_iter([
        ("transcript_turn_id".to_owned(), json!("turn-b")),
        ("transcript_block_index".to_owned(), json!(index)),
    ])
}

async fn rig_with_channel(attach: bool) -> Result<(Rig, TelegramLoopback, Uuid)> {
    rig_with_publisher(attach, None).await
}

async fn rig_with_publisher(
    attach: bool,
    publisher: Option<Arc<dyn FramePublisher>>,
) -> Result<(Rig, TelegramLoopback, Uuid)> {
    let telegram = TelegramLoopback::new().await?;
    let root = telegram.root.clone();
    let rig = Rig::with_operator_inputs(
        [],
        telegram.config(),
        OperatorIoInputs {
            stt_engine: None,
            chat_backend: None,
            telegram_reply_speech: None,
            publisher,
            transcript_roots: Vec::new(),
            telegram_adapter: Some(Arc::new(move |writer| {
                TelegramAdapter::with_api_root(&root, writer)
                    .with_callback_admission(Arc::new(BuilderAdmission))
            })),
        },
    )
    .await?;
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
