//! Where an outbound send goes and what it stores. `fixtures/outbound_destinations.json` holds
//! what Python's `OutboundCommunications.send_message` stored for each case
//! (`src/gobby/communications/outbound.py`); `send_attachment` stored the same.

#[path = "common/captures.rs"]
mod captures;
#[path = "common/hub.rs"]
mod hub;
#[path = "outbound/transcript.rs"]
mod transcript;

use std::sync::Arc;

use anyhow::{Context, Result};
use chrono::Utc;
use gobby_comms::model::{ChannelConfig, CommsMessage, Direction};
use gobby_comms::outbound::{
    OutboundFile, OutboundResult, SessionFacts, agent_metadata, effective_metadata,
    finish_outbound, identity_reference, insert_outbound, rate_limits, session_exists, thread_id,
};
use gobby_comms::store::{self, StoreError};
use gobby_core::family::ConfigEpoch;
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_core::write_fence::WriteFence;
use hub::{Fixture, PROJECT};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;

const MACHINE: Uuid = Uuid::from_u128(0x7c1d2e3f_0000_4000_8000_0000000000c2);
const DEPLOYMENT: &str = "outbound-lease-fixture";

#[derive(Deserialize)]
struct Case {
    name: String,
    channel_type: String,
    #[serde(default)]
    config: Map<String, Value>,
    #[serde(default)]
    metadata: Map<String, Value>,
    attached: Option<String>,
    reference: Option<Value>,
    label: Option<String>,
    tracked: Option<String>,
    expect: Expect,
}

#[derive(Deserialize)]
struct Expect {
    metadata: Map<String, Value>,
    thread: Option<String>,
}

fn channel(channel_type: &str, config_json: Map<String, Value>) -> ChannelConfig {
    ChannelConfig {
        id: Uuid::new_v4(),
        channel_type: channel_type.to_owned(),
        name: "outbound-rows".to_owned(),
        enabled: true,
        config_json,
        webhook_secret: None,
    }
}

fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => panic!("a fixture object"),
    }
}

/// Rows 5 to 7. Every mismatch is reported together.
#[test]
fn destinations_threads_and_labels_match_python() {
    let cases: Vec<Case> =
        serde_json::from_str(include_str!("fixtures/outbound_destinations.json"))
            .expect("recorded destinations");
    assert_eq!(cases.len(), 23);
    let mut wrong = Vec::new();
    for case in cases {
        let facts = SessionFacts {
            attached: case.attached,
            reference: case.reference,
            sender_label: case.label,
        };
        let channel = channel(&case.channel_type, case.config);
        let metadata = effective_metadata(&channel, &facts, case.metadata);
        if metadata != case.expect.metadata {
            wrong.push(format!("{}: metadata {metadata:?}", case.name));
        }
        // The recorded metadata, so a wrong destination does not hide a wrong thread.
        let thread = thread_id(&case.expect.metadata, case.tracked.as_deref());
        if thread != case.expect.thread {
            wrong.push(format!("{}: thread {thread:?}", case.name));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Row 26, the filter: only the daemon writes the keys its callbacks trust.
#[test]
fn agent_metadata_drops_every_daemon_owned_key() {
    let given = json!({
        "callback_action": "agent_target",
        "callback_status": "ok",
        "callback_state": "x",
        "callback_a8_invented": "x",
        "callback_ttl_seconds": 60,
        "transcript_message_id": "x",
        "transcript_a8_invented": "x",
        "agent_channel_id": "x",
        "operator_pending": true,
        "attachment_sha256": "x",
        "pending_question_id": "x",
        "inline_keyboard": [],
        "platform_destination": "chat-1",
    });
    let kept = json!({"callback_ttl_seconds": 60, "platform_destination": "chat-1"});
    assert_eq!(
        agent_metadata(object(given.clone()), true),
        object(kept.clone())
    );
    let mut text = object(kept);
    text.insert("inline_keyboard".into(), json!([]));
    assert_eq!(agent_metadata(object(given), false), text);
}

/// Row 25, the limits: the channel's own settings, then the configuration.
#[test]
fn rate_limits_come_from_the_channel_then_the_configuration() {
    let epoch = |rate: u64, burst: u64| ConfigEpoch {
        revision: 1,
        active_values: Arc::new(object(json!({
            "communications.channel_defaults.rate_limit_per_minute": rate,
            "communications.channel_defaults.burst": burst,
        }))),
    };
    let limits =
        |epoch: &ConfigEpoch, config: Value| rate_limits(epoch, &channel("slack", object(config)));
    let mut wrong = Vec::new();
    let mut check = |name: &str, found: (u32, u32), want: (u32, u32)| {
        if found != want {
            wrong.push(format!("{name}: {found:?}, expected {want:?}"));
        }
    };
    let own = json!({"rate_limit_per_minute": 7, "burst": 2});
    check("channel", limits(&epoch(40, 9), own), (7, 2));
    check("configuration", limits(&epoch(40, 9), json!({})), (40, 9));
    check("changed", limits(&epoch(41, 8), json!({})), (41, 8));
    let unpublished = ConfigEpoch::unpublished();
    check(
        "contract defaults",
        limits(&unpublished, json!({})),
        (30, 5),
    );
    for unusable in [json!(0), json!(-3), json!("7")] {
        let config = json!({"rate_limit_per_minute": unusable, "burst": unusable});
        let name = format!("unusable {unusable}");
        check(&name, limits(&epoch(40, 9), config), (40, 9));
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

async fn seed_channel(db: &Fixture) -> Result<ChannelConfig> {
    db.plant_captures().await?;
    let channel = channel("slack", Map::new());
    db.client
        .execute(
            "INSERT INTO comms_channels (id, channel_type, name) VALUES ($1, $2, $3)",
            &[&channel.id, &channel.channel_type, &channel.name],
        )
        .await?;
    Ok(channel)
}

fn pending(channel: &ChannelConfig) -> CommsMessage {
    CommsMessage {
        id: Uuid::new_v4(),
        channel_id: channel.id,
        direction: Direction::Outbound,
        content: "synthetic send".to_owned(),
        created_at: Utc::now(),
        identity_id: None,
        content_type: "attachment".to_owned(),
        platform_message_id: None,
        platform_thread_id: Some("77".to_owned()),
        session_id: None,
        status: "pending".to_owned(),
        error: None,
        metadata_json: json!({"platform_destination": "chat-1"}),
    }
}

fn file() -> OutboundFile {
    OutboundFile {
        id: Uuid::new_v4(),
        machine_id: MACHINE,
        filename: "note.txt".to_owned(),
        content_type: "text/plain".to_owned(),
        size_bytes: 4,
    }
}

fn sent() -> OutboundResult {
    OutboundResult {
        status: "sent",
        error: None,
        platform_message_id: Some("platform-1".to_owned()),
        metadata: object(json!({"platform_destination": "chat-1", "added": true})),
    }
}

#[tokio::test]
async fn a_pending_message_and_its_file_are_stored_then_finished_once() -> Result<()> {
    let Some(db) = Fixture::open().await? else {
        return Ok(());
    };
    let channel = seed_channel(&db).await?;
    let (message, file) = (pending(&channel), file());
    insert_outbound(&db.pool, &message, Some(&file)).await?;
    let stored = store::get_message(&db.pool, message.id)
        .await?
        .context("the pending row is stored")?;
    assert_eq!(
        (stored.status.as_str(), stored.platform_thread_id.as_deref()),
        ("pending", Some("77"))
    );
    assert_eq!(stored.metadata_json, message.metadata_json);
    let row = db
        .client
        .query_one(
            "SELECT id, machine_id, filename, content_type, size_bytes, local_path \
             FROM comms_attachments WHERE message_id = $1",
            &[&message.id],
        )
        .await?;
    assert_eq!(
        (row.get::<_, Uuid>(0), row.get::<_, Uuid>(1)),
        (file.id, MACHINE)
    );
    assert_eq!((row.get(2), row.get(3)), ("note.txt", "text/plain"));
    assert_eq!((row.get(4), row.get::<_, Option<String>>(5)), (4_i32, None));

    assert!(finish_outbound(&db.pool, message.id, &sent()).await?);
    let refused = OutboundResult {
        status: "failed",
        error: Some("late".to_owned()),
        ..sent()
    };
    assert!(
        !finish_outbound(&db.pool, message.id, &refused).await?,
        "a finished row is never finished again"
    );
    let stored = store::get_message(&db.pool, message.id)
        .await?
        .context("the finished row")?;
    assert_eq!((stored.status.as_str(), stored.error), ("sent", None));
    assert_eq!(stored.platform_message_id.as_deref(), Some("platform-1"));
    assert_eq!(stored.metadata_json, Value::Object(sent().metadata));
    Ok(())
}

/// A file row that cannot be stored takes its message row with it.
#[tokio::test]
async fn a_refused_file_row_leaves_no_message_row() -> Result<()> {
    let Some(db) = Fixture::open().await? else {
        return Ok(());
    };
    let channel = seed_channel(&db).await?;
    let message = pending(&channel);
    let unknown_machine = OutboundFile {
        machine_id: Uuid::new_v4(),
        ..file()
    };
    let refused = insert_outbound(&db.pool, &message, Some(&unknown_machine)).await;
    assert!(
        refused.is_err(),
        "an unknown machine must refuse the file row"
    );
    assert_eq!(store::get_message(&db.pool, message.id).await?, None);
    Ok(())
}

#[tokio::test]
async fn sessions_and_identity_references_are_read_by_exact_id() -> Result<()> {
    let Some(db) = Fixture::open().await? else {
        return Ok(());
    };
    let channel = seed_channel(&db).await?;
    let project: Uuid = PROJECT.parse()?;
    let session: Uuid = db
        .client
        .query_one("SELECT id FROM sessions WHERE project_id = $1", &[&project])
        .await?
        .get(0);
    let reference = json!({"conversation_id": "ref-chat"});
    db.client
        .execute(
            "INSERT INTO comms_identities (id, channel_id, external_user_id, session_id, \
             metadata_json) VALUES ($1, $2, 'outbound-user', $3, $4)",
            &[
                &Uuid::new_v4(),
                &channel.id,
                &session,
                &json!({"conversation_reference": reference}),
            ],
        )
        .await?;
    assert!(session_exists(&db.pool, session).await?);
    assert!(!session_exists(&db.pool, Uuid::new_v4()).await?);
    assert_eq!(
        identity_reference(&db.pool, channel.id, session).await?,
        Some(reference)
    );
    assert_eq!(
        identity_reference(&db.pool, Uuid::new_v4(), session).await?,
        None,
        "another channel's identity is not used"
    );
    Ok(())
}

/// Every outbound row, whole.
async fn stored_rows(db: &Fixture) -> Result<Vec<String>> {
    Ok(db
        .client
        .query(
            "SELECT 'message ' || to_jsonb(m)::text FROM comms_messages m \
             UNION ALL SELECT 'file ' || to_jsonb(a)::text FROM comms_attachments a ORDER BY 1",
            &[],
        )
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect())
}

/// `write` is refused and changes no row once a successor raised the epoch, and once the pool's
/// own authority was revoked. Under the current epoch it changes one.
async fn writes_only_under_the_lease(
    db: &Fixture,
    write: impl AsyncFn(&Pool) -> Result<(), StoreError>,
) -> Result<()> {
    let is_stale = |result: &Result<(), StoreError>| {
        matches!(
            result,
            Err(StoreError::Transaction(TransactionError::Stale(_)))
        )
    };
    let before = stored_rows(db).await?;
    db.client
        .execute(
            "INSERT INTO deployment_runtime \
             (deployment_token, fencing_epoch, grant_signing_secret) VALUES ($1, 2, 'synthetic')",
            &[&DEPLOYMENT],
        )
        .await?;
    db.pool.rebind_fence(WriteFence::new(DEPLOYMENT, 1));
    let superseded = write(&db.pool).await;
    assert!(is_stale(&superseded), "superseded: {superseded:?}");
    assert_eq!(stored_rows(db).await?, before, "superseded");

    db.pool.revoke_fence();
    let revoked = write(&db.pool).await;
    assert!(is_stale(&revoked), "revoked: {revoked:?}");
    assert_eq!(stored_rows(db).await?, before, "revoked");

    db.pool.rebind_fence(WriteFence::new(DEPLOYMENT, 2));
    write(&db.pool).await?;
    assert_ne!(
        stored_rows(db).await?,
        before,
        "the current lease writes its row"
    );
    Ok(())
}

#[tokio::test]
async fn a_pending_message_is_stored_only_under_the_lease() -> Result<()> {
    let Some(db) = Fixture::open().await? else {
        return Ok(());
    };
    let (message, file) = (pending(&seed_channel(&db).await?), file());
    writes_only_under_the_lease(&db, async |pool| {
        insert_outbound(pool, &message, Some(&file)).await
    })
    .await
}

#[tokio::test]
async fn a_send_is_finished_only_under_the_lease() -> Result<()> {
    let Some(db) = Fixture::open().await? else {
        return Ok(());
    };
    let channel = seed_channel(&db).await?;
    let message = Uuid::new_v4();
    db.client
        .execute(
            "INSERT INTO comms_messages (id, channel_id, direction, content, status) \
             VALUES ($1, $2, 'outbound', 'synthetic send', 'pending')",
            &[&message, &channel.id],
        )
        .await?;
    writes_only_under_the_lease(&db, async |pool| {
        finish_outbound(pool, message, &sent()).await.map(drop)
    })
    .await
}
