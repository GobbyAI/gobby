//! The transcript start stored with a managed target, through the real store. Each test
//! needs the isolated test hub.

use gobby_comms::attachments::AttachmentStart;
use gobby_comms::retention::RETENTION_DAYS;
use gobby_core::postgres_pool::Pool;

use super::*;

const CHAT: &str = "dm:42";
const TOPIC: &str = "topic:5:6";
const STARTS: &str = "telegram_agent_target_starts";

/// The bindings' calls over the real store. Sessions and transcripts are planted.
struct Stored {
    pool: Arc<Pool>,
    points: Mutex<HashMap<Uuid, TranscriptPoint>>,
}

impl BindingComms for Stored {
    fn active_channel<'a>(
        &'a self,
        name: &'a str,
    ) -> BoxFut<'a, Result<Option<ChannelConfig>, StoreError>> {
        Box::pin(store::channel_by_name(&self.pool, name))
    }

    fn stored_channel_by_name<'a>(
        &'a self,
        name: &'a str,
    ) -> BoxFut<'a, Result<Option<ChannelConfig>, StoreError>> {
        Box::pin(store::channel_by_name(&self.pool, name))
    }

    fn channel(&self, channel_id: Uuid) -> BoxFut<'_, Result<Option<ChannelConfig>, StoreError>> {
        Box::pin(async move {
            let channel = store::channel_by_name(&self.pool, CHANNEL).await?;
            Ok(channel.filter(|channel| channel.id == channel_id))
        })
    }

    fn session(&self, session_id: Uuid) -> BoxFut<'_, Result<Option<BindingSession>, StoreError>> {
        Box::pin(async move {
            Ok(Some(BindingSession {
                transcript_path: Some(session_id.to_string()),
                ..session(session_id, PROJECT_ID)
            }))
        })
    }

    fn set_telegram_agent_target<'a>(
        &'a self,
        channel_id: Uuid,
        conversation_id: &'a str,
        session_id: Option<Uuid>,
        start: Option<TranscriptPoint>,
        retire_sessions: &'a [Uuid],
    ) -> BoxFut<'a, Result<(), StoreError>> {
        Box::pin(async move {
            store::set_telegram_agent_target(
                &self.pool,
                channel_id,
                conversation_id,
                session_id,
                start,
                retire_sessions,
            )
            .await
            .map(drop)
        })
    }

    fn store_telegram_agent_start<'a>(
        &'a self,
        channel_id: Uuid,
        conversation_id: &'a str,
        session_id: Uuid,
        start: TranscriptPoint,
    ) -> BoxFut<'a, Result<(), StoreError>> {
        Box::pin(store::store_telegram_agent_start(
            &self.pool,
            channel_id,
            conversation_id,
            session_id,
            start,
        ))
    }

    fn cancel_transcript_messages(&self, session_id: Uuid) -> BoxFut<'_, Result<(), StoreError>> {
        Box::pin(store::cancel_transcript_messages(&self.pool, session_id))
    }

    fn transcript_point<'a>(
        &'a self,
        transcript_path: &'a str,
    ) -> BoxFut<'a, Option<TranscriptPoint>> {
        Box::pin(async move {
            let session_id = Uuid::parse_str(transcript_path).ok()?;
            lock(&self.points).get(&session_id).copied()
        })
    }
}

struct Rig {
    db: hub::Fixture,
    comms: Arc<Stored>,
    bindings: ConversationBindings,
}

impl Rig {
    /// One Telegram channel, and transcripts of 500 (`HOLDER`), 700 (`OTHER`) and 300 (`LANE`)
    /// bytes.
    async fn open() -> anyhow::Result<Option<Self>> {
        let Some(db) = hub::Fixture::open().await? else {
            return Ok(None);
        };
        arm_target_fixture(&db).await?;
        let config = Value::Object(telegram_channel().config_json);
        db.client
            .execute(
                "INSERT INTO comms_channels (id, channel_type, name, enabled, config_json) \
                 VALUES ($1, 'telegram', $2, true, $3)",
                &[&CHANNEL_ID, &CHANNEL, &config],
            )
            .await?;
        let comms = Arc::new(Stored {
            pool: Arc::clone(&db.pool),
            points: Mutex::default(),
        });
        let rig = Self {
            db,
            bindings: ConversationBindings::new(comms.clone()),
            comms,
        };
        for (session_id, size) in [(HOLDER, 500), (OTHER, 700), (LANE, 300)] {
            rig.resize(session_id, size);
        }
        Ok(Some(rig))
    }

    fn resize(&self, session_id: Uuid, offset: u64) {
        let point = TranscriptPoint {
            device: 1,
            inode: 2,
            offset,
        };
        lock(&self.comms.points).insert(session_id, point);
    }

    /// A new daemon process over the same store: fresh bindings, then the restore.
    async fn restart(&mut self) -> anyhow::Result<Vec<Uuid>> {
        self.bindings = ConversationBindings::new(self.comms.clone());
        let channel = store::channel_by_name(&self.db.pool, CHANNEL)
            .await?
            .expect("the planted channel");
        Ok(self.bindings.restore_telegram_targets(&channel).await)
    }

    async fn switch(&self, session_id: Uuid) -> Result<(), BindingError> {
        self.bindings
            .switch_conversation(CHANNEL, CHANNEL_ID, CHAT, session_id)
            .await
    }

    async fn config(&self) -> anyhow::Result<Value> {
        let channel = store::channel_by_name(&self.db.pool, CHANNEL).await?;
        Ok(Value::Object(
            channel.expect("the planted channel").config_json,
        ))
    }

    /// The conversation's stored start without its time, `Null` when there is none.
    async fn start(&self, conversation_id: &str) -> anyhow::Result<Value> {
        let mut start = self.config().await?[STARTS][conversation_id].clone();
        if let Some(start) = start.as_object_mut() {
            start.remove("attached_at");
        }
        Ok(start)
    }

    /// Whether the start's time is the time of the row's last write.
    async fn start_is_from_the_last_write(&self) -> anyhow::Result<Option<bool>> {
        let row = self
            .db
            .client
            .query_one(
                "SELECT (config_json->$2::text->$3::text->>'attached_at')::timestamptz \
                        = updated_at FROM comms_channels WHERE id = $1",
                &[&CHANNEL_ID, &STARTS, &CHAT],
            )
            .await?;
        Ok(row.try_get(0)?)
    }

    /// Changes one field of the stored start, which no product writer does.
    async fn spoil(&self, field: &str, value: Value) -> anyhow::Result<()> {
        self.db
            .client
            .execute(
                "UPDATE comms_channels SET config_json = jsonb_set(\
                     config_json, ARRAY[$2::text, $3::text, $4::text], $5, false) WHERE id = $1",
                &[&CHANNEL_ID, &STARTS, &CHAT, &field, &value],
            )
            .await?;
        Ok(())
    }

    fn known(&self, session_id: Uuid) -> Option<AttachmentStart> {
        self.bindings.attachment_start(session_id)
    }
}

fn point(session_id: Uuid, offset: u64) -> Value {
    json!({
        "session": session_id.to_string(),
        "device": 1,
        "inode": 2,
        "offset": offset,
    })
}

fn young(offset: u64) -> Option<AttachmentStart> {
    Some(AttachmentStart {
        offset,
        expired: false,
    })
}

/// Row 15: attach and switch store the target and its start in one write, and every other
/// setting stays as it is.
#[tokio::test]
async fn attach_and_switch_store_the_start_with_the_target() -> anyhow::Result<()> {
    let Some(rig) = Rig::open().await? else {
        return Ok(());
    };
    let settings = rig.config().await?;
    rig.bindings
        .attach_conversation(CHANNEL, CHAT, HOLDER)
        .await?;
    for (holder, size) in [(HOLDER, 500), (OTHER, 700)] {
        if holder == OTHER {
            rig.switch(OTHER).await?;
        }
        assert_eq!(rig.start(CHAT).await?, point(holder, size));
        assert_eq!(
            rig.start_is_from_the_last_write().await?,
            Some(true),
            "the target and its start are one write"
        );
        let mut config = rig.config().await?;
        let config = config.as_object_mut().expect("a configuration object");
        assert_eq!(
            config.remove(TELEGRAM_AGENT_TARGETS),
            Some(json!({CHAT: holder.to_string()})),
            "the targets keep the shape Python reads"
        );
        config.remove(STARTS);
        assert_eq!(Value::Object(config.clone()), settings);
    }
    Ok(())
}

/// Row 16: an attachment that loses to another session, and a target write that fails, leave
/// the holder and its start as they were.
#[tokio::test]
async fn a_refused_or_failed_attachment_keeps_the_old_start() -> anyhow::Result<()> {
    let Some(rig) = Rig::open().await? else {
        return Ok(());
    };
    rig.bindings
        .attach_conversation(CHANNEL, CHAT, HOLDER)
        .await?;
    assert_eq!(rig.start(CHAT).await?, point(HOLDER, 500));
    let before = rig.config().await?;

    let lost = rig.bindings.attach_conversation(CHANNEL, CHAT, OTHER).await;
    assert_eq!(refusal(&lost), Some(Refusal::HeldByAnotherSession));
    // The store writes no target of a disabled channel.
    rig.db
        .client
        .execute(
            "UPDATE comms_channels SET enabled = false WHERE id = $1",
            &[&CHANNEL_ID],
        )
        .await?;
    let failed = rig.switch(OTHER).await;
    assert!(matches!(failed, Err(BindingError::Store(_))), "{failed:?}");

    assert_eq!(rig.config().await?, before);
    assert_eq!(rig.bindings.raw_holder(CHANNEL_ID, CHAT), Some(HOLDER));
    assert_eq!(rig.known(HOLDER), young(500));
    assert_eq!(rig.known(OTHER), None);
    Ok(())
}

/// Row 17: after a restart, an attach by the restored holder keeps its start, and a switch to
/// the same session writes a new one.
#[tokio::test]
async fn a_restored_holder_keeps_its_start_until_a_switch() -> anyhow::Result<()> {
    let Some(mut rig) = Rig::open().await? else {
        return Ok(());
    };
    rig.bindings
        .attach_conversation(CHANNEL, CHAT, HOLDER)
        .await?;
    rig.resize(HOLDER, 900);
    assert_eq!(rig.restart().await?, [HOLDER]);

    rig.bindings
        .attach_conversation(CHANNEL, CHAT, HOLDER)
        .await?;
    assert_eq!(rig.start(CHAT).await?, point(HOLDER, 500));
    assert_eq!(rig.known(HOLDER), young(500));

    rig.switch(HOLDER).await?;
    assert_eq!(rig.start(CHAT).await?, point(HOLDER, 900));
    assert_eq!(rig.known(HOLDER), young(900));
    Ok(())
}

/// Row 18: clearing a target removes its start and no other one.
#[tokio::test]
async fn clearing_a_target_removes_its_start() -> anyhow::Result<()> {
    let Some(rig) = Rig::open().await? else {
        return Ok(());
    };
    rig.bindings
        .attach_conversation(CHANNEL, CHAT, HOLDER)
        .await?;
    rig.bindings
        .attach_conversation(CHANNEL, TOPIC, LANE)
        .await?;
    assert_eq!(rig.start(CHAT).await?, point(HOLDER, 500));

    assert!(
        rig.bindings
            .clear_conversation_target(CHANNEL, CHAT, HOLDER)
            .await?
    );
    assert_eq!(rig.start(CHAT).await?, Value::Null);
    assert_eq!(rig.start(TOPIC).await?, point(LANE, 300));
    Ok(())
}

/// A missing start is stored only while the enabled channel's target names its session, and
/// changes nothing beside it.
#[tokio::test]
async fn a_missing_start_is_stored_only_for_the_targets_own_session() -> anyhow::Result<()> {
    let Some(rig) = Rig::open().await? else {
        return Ok(());
    };
    for (chat, holder) in [(CHAT, HOLDER), (TOPIC, LANE)] {
        rig.bindings
            .attach_conversation(CHANNEL, chat, holder)
            .await?;
    }
    let end = TranscriptPoint {
        device: 1,
        inode: 2,
        offset: 900,
    };
    let write = async |conversation_id, session_id| {
        let pool = &rig.db.pool;
        store::store_telegram_agent_start(pool, CHANNEL_ID, conversation_id, session_id, end).await
    };
    let before = rig.config().await?;
    for (conversation_id, session_id) in [(CHAT, OTHER), ("dm:43", HOLDER)] {
        let refused = write(conversation_id, session_id).await;
        assert!(refused.is_err(), "{conversation_id} names another session");
        assert_eq!(rig.config().await?, before);
    }
    for enabled in [false, true] {
        let set = "UPDATE comms_channels SET enabled = $2 WHERE id = $1";
        rig.db.client.execute(set, &[&CHANNEL_ID, &enabled]).await?;
        assert_eq!(write(CHAT, HOLDER).await.is_ok(), enabled);
        if !enabled {
            assert_eq!(rig.config().await?, before);
        }
    }

    assert_eq!(rig.start(CHAT).await?, point(HOLDER, 900));
    assert_eq!(rig.start_is_from_the_last_write().await?, Some(true));
    let mut after = rig.config().await?;
    after[STARTS][CHAT] = before[STARTS][CHAT].clone();
    assert_eq!(after, before, "only the one start changed");
    Ok(())
}

/// A chat restored after a detach, while its transcript cannot be read, has no known start:
/// the one from before the detach is forgotten.
#[tokio::test]
async fn a_restore_after_a_detach_forgets_the_earlier_start() -> anyhow::Result<()> {
    let Some(rig) = Rig::open().await? else {
        return Ok(());
    };
    rig.bindings
        .attach_conversation(CHANNEL, CHAT, HOLDER)
        .await?;
    assert_eq!(rig.known(HOLDER), young(500));
    rig.bindings
        .detach_conversation(CHANNEL, CHAT, HOLDER)
        .await?;
    store::set_telegram_agent_target(&rig.db.pool, CHANNEL_ID, CHAT, Some(HOLDER), None, &[])
        .await?;
    lock(&rig.comms.points).remove(&HOLDER);

    let channel = store::channel_by_name(&rig.db.pool, CHANNEL)
        .await?
        .expect("the planted channel");
    let restored = rig.bindings.restore_telegram_targets(&channel).await;
    assert_eq!(restored, [HOLDER]);
    assert_eq!(rig.bindings.raw_holder(CHANNEL_ID, CHAT), Some(HOLDER));
    assert_eq!(rig.known(HOLDER), None);
    Ok(())
}

/// Row 19: a restart gives the stored start to the session it was stored for, on the same
/// file. Any other start is replaced at once by the transcript's end. An old start is kept
/// and marked expired.
#[tokio::test]
async fn restore_uses_only_the_holders_own_start() -> anyhow::Result<()> {
    let Some(mut rig) = Rig::open().await? else {
        return Ok(());
    };
    rig.bindings
        .attach_conversation(CHANNEL, CHAT, HOLDER)
        .await?;
    rig.resize(HOLDER, 900);
    assert_eq!(rig.restart().await?, [HOLDER]);
    assert_eq!(rig.known(HOLDER), young(500));
    assert_eq!(rig.start(CHAT).await?, point(HOLDER, 500));

    let aged = chrono::Utc::now() - chrono::TimeDelta::days(RETENTION_DAYS + 1);
    rig.spoil("attached_at", json!(aged)).await?;
    rig.restart().await?;
    assert_eq!(
        rig.known(HOLDER),
        Some(AttachmentStart {
            offset: 500,
            expired: true
        })
    );

    for (field, value) in [
        ("session", json!(OTHER.to_string())),
        ("device", json!(9)),
        ("inode", json!(9)),
        ("offset", json!(901)),
        ("offset", json!("damaged")),
    ] {
        rig.resize(HOLDER, 500);
        rig.switch(HOLDER).await?;
        rig.resize(HOLDER, 900);
        rig.spoil(field, value.clone()).await?;
        assert_eq!(rig.start(CHAT).await?[field], value, "the start is spoiled");
        assert_eq!(rig.restart().await?, [HOLDER]);
        assert_eq!(rig.known(HOLDER), young(900), "{field}");
        assert_eq!(rig.start(CHAT).await?, point(HOLDER, 900), "{field}");
    }
    Ok(())
}
