//! The hub-backed decision store writes and reads what Python's `LocalCommunicationsStore`
//! decision methods do (`src/gobby/storage/communications.py`), over an isolated run
//! database: `get_message`, `get_message_by_platform_id`, `_insert_message`,
//! `accept_callback_decision` (with the mailbox row of `InterSessionMessageManager
//! .create_message` and `_decision_answer_metadata`), `claim_callback_reissue`,
//! `stage_callback_edit`, `record_platform_message_ids` and `restore_callback_edit`.
//!
//! Rows are planted with direct SQL. A witness of a refusal also runs the same call where it
//! must succeed, so the refusal is not read off a store that writes nothing.

#[path = "common/captures.rs"]
mod captures;
#[path = "common/hub.rs"]
mod hub;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use gobby_comms::decision_store::HubDecisionStore;
use gobby_comms::model::{CommsMessage, Direction};
use gobby_comms::outbound::{OutboundResult, finish_outbound, insert_outbound};
use gobby_comms::store::{self, StoreError};
use gobby_comms::telegram_decisions::DecisionStore;
use gobby_comms::telegram_press::Press;
use hub::Fixture;
use serde_json::{Value, json};
use uuid::Uuid;

const SYSTEM_SESSION: Uuid = Uuid::from_u128(0xdec15000_0000_4000_8000_0000000000a0);
const COMMS_ASKER: Uuid = Uuid::from_u128(0xdec15000_0000_4000_8000_0000000000a1);
const OTHER_ASKER: Uuid = Uuid::from_u128(0xdec15000_0000_4000_8000_0000000000a2);
const MAIN_CHANNEL: Uuid = Uuid::from_u128(0xdec15000_0000_4000_8000_0000000000b1);
const IDENTITY: Uuid = Uuid::from_u128(0xdec15000_0000_4000_8000_0000000000d1);
const DECISION: Uuid = Uuid::from_u128(0xdec15000_0000_4000_8000_0000000000e1);
const SECOND_DECISION: Uuid = Uuid::from_u128(0xdec15000_0000_4000_8000_0000000000e2);
const ANSWER: Uuid = Uuid::from_u128(0xdec15000_0000_4000_8000_0000000000f1);
const SECOND_ANSWER: Uuid = Uuid::from_u128(0xdec15000_0000_4000_8000_0000000000f2);
/// No `comms_channels` row has this id, so a message on it violates the channel key.
const MISSING_CHANNEL: Uuid = Uuid::from_u128(0xdec15000_0000_4000_8000_0000000000bf);

const MAIN_CHANNEL_NAME: &str = "decisions-main";
const OTHER_CHANNEL_NAME: &str = "decisions-other";
const DESTINATION: &str = "4242";
const DECISION_TEXT: &str = "Ship the release?";

/// The user, machine and project the sessions hang from; the system session, a comms asker
/// and another asker; two Telegram channels; the clicking identity on the main channel.
const PARENT_ROWS: &str = "
INSERT INTO users (id, email, name, password_hash)
VALUES ('dec15000-0000-4000-8000-0000000000c1', 'comms-decisions@test.local', 'test', 'x');
INSERT INTO machines (id, hostname, owner_user_id)
VALUES ('dec15000-0000-4000-8000-0000000000c2', 'comms-decisions',
        'dec15000-0000-4000-8000-0000000000c1');
INSERT INTO projects (id, name)
VALUES ('dec15000-0000-4000-8000-0000000000c3', 'comms-decisions');
INSERT INTO sessions (id, external_id, machine_id, source, project_id) VALUES
  ('dec15000-0000-4000-8000-0000000000a0', 'system:dec15000-0000-4000-8000-0000000000c2',
   'dec15000-0000-4000-8000-0000000000c2', 'system', 'dec15000-0000-4000-8000-0000000000c3'),
  ('dec15000-0000-4000-8000-0000000000a1', 'comms-asker',
   'dec15000-0000-4000-8000-0000000000c2', 'comms', 'dec15000-0000-4000-8000-0000000000c3'),
  ('dec15000-0000-4000-8000-0000000000a2', 'other-asker',
   'dec15000-0000-4000-8000-0000000000c2', 'claude', 'dec15000-0000-4000-8000-0000000000c3');
INSERT INTO comms_channels (id, channel_type, name) VALUES
  ('dec15000-0000-4000-8000-0000000000b1', 'telegram', 'decisions-main'),
  ('dec15000-0000-4000-8000-0000000000b2', 'telegram', 'decisions-other');
INSERT INTO comms_identities (id, channel_id, external_user_id, external_username)
VALUES ('dec15000-0000-4000-8000-0000000000d1', 'dec15000-0000-4000-8000-0000000000b1',
        'u-77', 'alice');
";

/// Rows in `comms_messages` and in `inter_session_messages`.
type Counts = (i64, i64);
type Inserted = (CommsMessage, bool);

struct Hub {
    db: Fixture,
    store: HubDecisionStore,
}

impl Hub {
    /// Always `Some`: a missing hub panics.
    async fn open() -> Result<Option<Self>> {
        let Some(db) = Fixture::open().await? else {
            return Ok(None);
        };
        db.client
            .batch_execute(PARENT_ROWS)
            .await
            .context("plant the parent rows")?;
        let store = HubDecisionStore::new(db.pool.clone(), SYSTEM_SESSION);
        Ok(Some(Self { db, store }))
    }

    /// An outbound decision on the main channel, asked by `asker`.
    async fn plant_decision(
        &self,
        id: Uuid,
        asker: Option<Uuid>,
        platform_id: &str,
        metadata: &Value,
    ) -> Result<()> {
        self.db
            .client
            .execute(
                "INSERT INTO comms_messages \
                   (id, channel_id, direction, content, platform_message_id, session_id, \
                    status, metadata_json) \
                 VALUES ($1, $2, 'outbound', $3, $4, $5, 'sent', $6)",
                &[
                    &id,
                    &MAIN_CHANNEL,
                    &DECISION_TEXT,
                    &platform_id,
                    &asker,
                    metadata,
                ],
            )
            .await
            .context("plant a decision")?;
        Ok(())
    }

    /// The stored content and metadata of one message.
    async fn stored(&self, id: Uuid) -> Result<(String, Value)> {
        let row = self
            .db
            .client
            .query_one(
                "SELECT content, metadata_json FROM comms_messages WHERE id = $1",
                &[&id],
            )
            .await?;
        Ok((row.try_get(0)?, row.try_get(1)?))
    }

    async fn metadata(&self, id: Uuid) -> Result<Value> {
        Ok(self.stored(id).await?.1)
    }

    async fn counts(&self) -> Result<Counts> {
        let row = self
            .db
            .client
            .query_one(
                "SELECT (SELECT count(*) FROM comms_messages), \
                        (SELECT count(*) FROM inter_session_messages)",
                &[],
            )
            .await?;
        Ok((row.try_get(0)?, row.try_get(1)?))
    }

    /// The mailbox rows addressed to `session`.
    async fn mailbox_rows_to(&self, session: Uuid) -> Result<i64> {
        let row = self
            .db
            .client
            .query_one(
                "SELECT count(*) FROM inter_session_messages WHERE to_session = $1",
                &[&session],
            )
            .await?;
        Ok(row.try_get(0)?)
    }

    async fn insert(&self, message: &CommsMessage) -> Result<Inserted, StoreError> {
        self.db
            .pool
            .transaction(None, async |tx| store::insert_message_in(tx, message).await)
            .await
    }
}

fn keyboard(label: &str) -> Value {
    json!([[{"text": label, "callback_data": label.to_lowercase()}]])
}

/// A pending decision's metadata at `generation`, published on two chunks.
fn pending(platform_id: &str, generation: i64) -> Value {
    json!({
        "platform_destination": DESTINATION,
        "chat_id": DESTINATION,
        "callback_generation": generation,
        "inline_keyboard": keyboard("Approve"),
        "platform_message_ids": [platform_id, format!("{platform_id}-2")],
    })
}

/// A closed decision's metadata: `pending` with `callback_state`.
fn closed(platform_id: &str, generation: i64, state: &str) -> Result<Value> {
    let mut metadata = pending(platform_id, generation);
    metadata
        .as_object_mut()
        .context("decision metadata")?
        .insert("callback_state".into(), json!(state));
    Ok(metadata)
}

/// The callback a click on `decision` persists, as the inbound pipeline builds it.
fn callback(id: Uuid, decision: Uuid, platform_id: &str) -> CommsMessage {
    CommsMessage {
        id,
        channel_id: MAIN_CHANNEL,
        direction: Direction::Inbound,
        content: "approve".into(),
        created_at: Utc::now(),
        identity_id: Some(IDENTITY),
        content_type: "text".into(),
        platform_message_id: Some(platform_id.into()),
        platform_thread_id: None,
        session_id: None,
        status: "received".into(),
        error: None,
        metadata_json: json!({
            "platform_destination": DESTINATION,
            "chat_id": DESTINATION,
            "external_user_id": "u-77",
            "external_username": "alice",
            "callback_value": "approve",
            "callback_decision_id": decision.to_string(),
        }),
    }
}

/// The stored decision as a caller read it before an edit.
fn decision_message(id: Uuid, content: &str, metadata: Value) -> CommsMessage {
    CommsMessage {
        id,
        channel_id: MAIN_CHANNEL,
        direction: Direction::Outbound,
        content: content.into(),
        created_at: Utc::now(),
        identity_id: None,
        content_type: "text".into(),
        platform_message_id: Some("100".into()),
        platform_thread_id: None,
        session_id: Some(OTHER_ASKER),
        status: "sent".into(),
        error: None,
        metadata_json: metadata,
    }
}

// --- get_message ---

#[tokio::test]
async fn get_message_returns_the_stored_row_by_id() -> Result<()> {
    let Some(hub) = Hub::open().await? else {
        return Ok(());
    };
    let metadata = pending("100", 2);
    hub.plant_decision(DECISION, Some(OTHER_ASKER), "100", &metadata)
        .await?;

    let found = hub.store.get_message(DECISION).await?;
    assert!(found.is_some(), "the stored decision is found by its id");
    let found = found.context("the stored decision")?;
    assert_eq!(found.id, DECISION);
    assert_eq!(found.channel_id, MAIN_CHANNEL);
    assert_eq!(found.direction, Direction::Outbound);
    assert_eq!(found.content, DECISION_TEXT);
    assert_eq!(found.platform_message_id.as_deref(), Some("100"));
    assert_eq!(found.session_id, Some(OTHER_ASKER));
    assert_eq!(found.status, "sent");
    assert_eq!(found.metadata_json, metadata);
    Ok(())
}

#[tokio::test]
async fn get_message_misses_an_unknown_id() -> Result<()> {
    let Some(hub) = Hub::open().await? else {
        return Ok(());
    };
    hub.plant_decision(DECISION, Some(OTHER_ASKER), "100", &pending("100", 2))
        .await?;

    let known = store::get_message(&hub.db.pool, DECISION).await?;
    assert!(known.is_some(), "control: the planted id is found");
    let unknown = store::get_message(&hub.db.pool, SECOND_DECISION).await?;
    assert!(unknown.is_none(), "no row has the unknown id");
    Ok(())
}

// --- message_by_platform_id ---

#[tokio::test]
async fn by_platform_id_finds_a_message_by_its_root_platform_id() -> Result<()> {
    let Some(hub) = Hub::open().await? else {
        return Ok(());
    };
    hub.plant_decision(DECISION, Some(OTHER_ASKER), "100", &pending("100", 2))
        .await?;

    let found = hub
        .store
        .message_by_platform_id(MAIN_CHANNEL_NAME, "100", DESTINATION)
        .await?;
    assert_eq!(found.map(|message| message.id), Some(DECISION));
    Ok(())
}

#[tokio::test]
async fn by_platform_id_finds_a_message_by_a_recorded_chunk_id() -> Result<()> {
    let Some(hub) = Hub::open().await? else {
        return Ok(());
    };
    hub.plant_decision(DECISION, Some(OTHER_ASKER), "100", &pending("100", 2))
        .await?;

    let found = hub
        .store
        .message_by_platform_id(MAIN_CHANNEL_NAME, "100-2", DESTINATION)
        .await?;
    assert_eq!(found.map(|message| message.id), Some(DECISION));
    Ok(())
}

#[tokio::test]
async fn by_platform_id_misses_in_another_destination() -> Result<()> {
    let Some(hub) = Hub::open().await? else {
        return Ok(());
    };
    hub.plant_decision(DECISION, Some(OTHER_ASKER), "100", &pending("100", 2))
        .await?;

    let here = store::message_by_platform_id(
        &hub.db.pool,
        MAIN_CHANNEL_NAME,
        "100",
        Some(DESTINATION),
        None,
    )
    .await?;
    assert_eq!(here.map(|message| message.id), Some(DECISION), "control");
    let elsewhere =
        store::message_by_platform_id(&hub.db.pool, MAIN_CHANNEL_NAME, "100", Some("9999"), None)
            .await?;
    assert!(
        elsewhere.is_none(),
        "a chat-local id never matches another chat"
    );
    Ok(())
}

#[tokio::test]
async fn by_platform_id_misses_on_another_channel() -> Result<()> {
    let Some(hub) = Hub::open().await? else {
        return Ok(());
    };
    hub.plant_decision(DECISION, Some(OTHER_ASKER), "100", &pending("100", 2))
        .await?;

    let main = store::message_by_platform_id(
        &hub.db.pool,
        MAIN_CHANNEL_NAME,
        "100",
        Some(DESTINATION),
        None,
    )
    .await?;
    assert_eq!(main.map(|message| message.id), Some(DECISION), "control");
    let other = store::message_by_platform_id(
        &hub.db.pool,
        OTHER_CHANNEL_NAME,
        "100",
        Some(DESTINATION),
        None,
    )
    .await?;
    assert!(
        other.is_none(),
        "the id is matched on the named channel only"
    );
    Ok(())
}

#[tokio::test]
async fn by_platform_id_honours_the_direction_filter() -> Result<()> {
    let Some(hub) = Hub::open().await? else {
        return Ok(());
    };
    hub.plant_decision(DECISION, Some(OTHER_ASKER), "100", &pending("100", 2))
        .await?;

    let outbound = store::message_by_platform_id(
        &hub.db.pool,
        MAIN_CHANNEL_NAME,
        "100",
        Some(DESTINATION),
        Some(Direction::Outbound),
    )
    .await?;
    assert_eq!(outbound.map(|message| message.id), Some(DECISION));
    let inbound = store::message_by_platform_id(
        &hub.db.pool,
        MAIN_CHANNEL_NAME,
        "100",
        Some(DESTINATION),
        Some(Direction::Inbound),
    )
    .await?;
    assert!(
        inbound.is_none(),
        "an outbound decision is not an inbound match"
    );
    Ok(())
}

#[tokio::test]
async fn by_platform_id_without_a_destination_matches_any_destination() -> Result<()> {
    let Some(hub) = Hub::open().await? else {
        return Ok(());
    };
    hub.plant_decision(DECISION, Some(OTHER_ASKER), "100", &pending("100", 2))
        .await?;

    let found =
        store::message_by_platform_id(&hub.db.pool, MAIN_CHANNEL_NAME, "100", None, None).await?;
    assert_eq!(found.map(|message| message.id), Some(DECISION));
    Ok(())
}

// --- insert_message_in ---

#[tokio::test]
async fn insert_message_in_inserts_a_new_row() -> Result<()> {
    let Some(hub) = Hub::open().await? else {
        return Ok(());
    };
    let message = callback(ANSWER, DECISION, "cb-1");

    let inserted = hub.insert(&message).await;
    assert!(inserted.is_ok(), "the message is inserted: {inserted:?}");
    let (stored, was_inserted) = inserted?;
    assert!(was_inserted);
    assert_eq!(stored.id, ANSWER);
    assert_eq!(stored.metadata_json, message.metadata_json);
    assert_eq!(stored.identity_id, Some(IDENTITY));
    assert_eq!(hub.counts().await?, (1, 0));
    Ok(())
}

#[tokio::test]
async fn insert_message_in_yields_to_the_platform_duplicate_in_the_same_destination() -> Result<()>
{
    let Some(hub) = Hub::open().await? else {
        return Ok(());
    };
    let first = hub.insert(&callback(ANSWER, DECISION, "cb-1")).await;
    assert!(first.is_ok(), "the first copy is inserted: {first:?}");

    let second = hub.insert(&callback(SECOND_ANSWER, DECISION, "cb-1")).await;
    assert!(second.is_ok(), "the duplicate is not an error: {second:?}");
    let (stored, was_inserted) = second?;
    assert!(!was_inserted, "the duplicate inserts nothing");
    assert_eq!(stored.id, ANSWER, "the stored copy is returned");
    assert_eq!(hub.counts().await?, (1, 0));
    Ok(())
}

#[tokio::test]
async fn insert_message_in_inserts_the_same_platform_id_in_another_destination() -> Result<()> {
    let Some(hub) = Hub::open().await? else {
        return Ok(());
    };
    let first = hub.insert(&callback(ANSWER, DECISION, "cb-1")).await;
    assert!(first.is_ok(), "the first copy is inserted: {first:?}");
    let mut elsewhere = callback(SECOND_ANSWER, DECISION, "cb-1");
    elsewhere.metadata_json["platform_destination"] = json!("9999");

    let second = hub.insert(&elsewhere).await;
    assert!(second.is_ok(), "another chat's id is its own: {second:?}");
    let (stored, was_inserted) = second?;
    assert!(was_inserted);
    assert_eq!(stored.id, SECOND_ANSWER);
    assert_eq!(hub.counts().await?, (2, 0));
    Ok(())
}

// --- accept_callback_decision ---

#[tokio::test]
async fn accept_answers_a_pending_decision_for_a_non_comms_asker() -> Result<()> {
    let Some(hub) = Hub::open().await? else {
        return Ok(());
    };
    hub.plant_decision(DECISION, Some(OTHER_ASKER), "100", &pending("100", 2))
        .await?;
    let click = callback(ANSWER, DECISION, "cb-1");

    let answer = hub
        .store
        .accept_callback_decision(DECISION, 2, &click)
        .await?;
    assert!(answer.is_some(), "the pending decision is answered");
    let answer = answer.context("the answer")?;
    assert_eq!(answer.id, ANSWER);
    assert_eq!(answer.metadata_json["answer_delivery"], json!("mailbox"));
    assert!(answer.metadata_json.get("answer_outcome").is_none());

    let decision = hub.metadata(DECISION).await?;
    assert_eq!(decision["callback_state"], json!("answered"));
    assert_eq!(decision["callback_answer_id"], json!(ANSWER.to_string()));
    assert_eq!(
        decision["callback_generation"],
        json!(2),
        "acceptance keeps the generation"
    );
    let stored_answer = hub.metadata(ANSWER).await?;
    assert_eq!(stored_answer["answer_delivery"], json!("mailbox"));
    assert_eq!(stored_answer["callback_value"], json!("approve"));
    assert_eq!(hub.mailbox_rows_to(OTHER_ASKER).await?, 1);
    assert_eq!(hub.counts().await?, (2, 1));
    Ok(())
}

/// The platform shows the buttons before the send stores its result, so a keyboard edit and a
/// press can come first. The send then knows only the metadata it started with.
#[tokio::test]
async fn an_answer_given_before_the_send_is_finished_survives_it() -> Result<()> {
    let Some(hub) = Hub::open().await? else {
        return Ok(());
    };
    let sent = json!({
        "platform_destination": DESTINATION,
        "inline_keyboard": keyboard("Approve"),
    });
    let decision = CommsMessage {
        platform_message_id: None,
        status: "pending".into(),
        ..decision_message(DECISION, DECISION_TEXT, sent.clone())
    };
    insert_outbound(&hub.db.pool, &decision, None).await?;
    let edited = keyboard("Reject");
    assert!(
        hub.store
            .stage_callback_edit(DECISION, 0, DECISION_TEXT, Some(&edited))
            .await?,
        "control: the keyboard is edited"
    );
    let answer = hub
        .store
        .accept_callback_decision(DECISION, 1, &callback(ANSWER, DECISION, "cb-1"))
        .await?;
    assert!(answer.is_some(), "control: the press is accepted");

    let result = OutboundResult {
        status: "sent",
        error: None,
        platform_message_id: Some("100".into()),
        metadata: sent.as_object().context("the sent metadata")?.clone(),
    };
    assert!(finish_outbound(&hub.db.pool, DECISION, &result).await?);

    let stored = store::get_message(&hub.db.pool, DECISION)
        .await?
        .context("the finished decision")?;
    assert_eq!(
        (
            stored.status.as_str(),
            stored.platform_message_id.as_deref()
        ),
        ("sent", Some("100"))
    );
    // A row that lost its generation would take the press at 0.
    let mut second = Vec::new();
    for generation in [0, 1] {
        let press = callback(SECOND_ANSWER, DECISION, "cb-2");
        let answer = hub
            .store
            .accept_callback_decision(DECISION, generation, &press)
            .await?;
        second.push(answer.is_some());
    }
    assert_eq!(
        (stored.metadata_json, second),
        (
            json!({
                "platform_destination": DESTINATION,
                "inline_keyboard": edited,
                "callback_generation": 1,
                "callback_state": "answered",
                "callback_answer_id": ANSWER.to_string(),
            }),
            vec![false, false]
        )
    );
    Ok(())
}

#[tokio::test]
async fn accept_mailbox_row_matches_python_create_message() -> Result<()> {
    let Some(hub) = Hub::open().await? else {
        return Ok(());
    };
    hub.plant_decision(DECISION, Some(OTHER_ASKER), "100", &pending("100", 2))
        .await?;
    let before = Utc::now();

    let answer = hub
        .store
        .accept_callback_decision(DECISION, 2, &callback(ANSWER, DECISION, "cb-1"))
        .await?;
    assert!(answer.is_some(), "the pending decision is answered");

    let row = hub
        .db
        .client
        .query_opt(
            "SELECT id, from_session, to_session, content, priority, message_type, \
                    metadata_json, delivered_at, sent_at \
             FROM inter_session_messages",
            &[],
        )
        .await?;
    assert!(row.is_some(), "the asker has one mailbox row");
    let row = row.context("the mailbox row")?;
    assert_eq!(
        row.try_get::<_, Uuid>("id")?,
        ANSWER,
        "keyed by the answer id"
    );
    assert_eq!(row.try_get::<_, Uuid>("from_session")?, SYSTEM_SESSION);
    assert_eq!(row.try_get::<_, Uuid>("to_session")?, OTHER_ASKER);
    assert_eq!(
        row.try_get::<_, String>("content")?,
        format!("Telegram decision {DECISION} was answered: approve")
    );
    assert_eq!(row.try_get::<_, String>("priority")?, "normal");
    assert_eq!(
        row.try_get::<_, String>("message_type")?,
        "telegram_message"
    );
    assert_eq!(
        row.try_get::<_, Option<Value>>("metadata_json")?,
        Some(json!({
            "wake_requested": true,
            "comms_decision_id": DECISION.to_string(),
            "comms_answer_id": ANSWER.to_string(),
            "comms_channel_id": MAIN_CHANNEL.to_string(),
            "comms_identity_id": IDENTITY.to_string(),
            "sender": "u-77",
            "sender_username": "alice",
            "telegram_chat_id": DESTINATION,
            "callback_data": "approve",
        }))
    );
    assert_eq!(
        row.try_get::<_, Option<DateTime<Utc>>>("delivered_at")?,
        None
    );
    let sent_at: DateTime<Utc> = row.try_get("sent_at")?;
    assert!(
        sent_at >= before - chrono::Duration::seconds(5) && sent_at <= Utc::now(),
        "sent_at is the acceptance instant"
    );
    Ok(())
}

#[tokio::test]
async fn accept_stamps_a_comms_asker_for_the_responder() -> Result<()> {
    let Some(hub) = Hub::open().await? else {
        return Ok(());
    };
    hub.plant_decision(DECISION, Some(COMMS_ASKER), "100", &pending("100", 2))
        .await?;

    let answer = hub
        .store
        .accept_callback_decision(DECISION, 2, &callback(ANSWER, DECISION, "cb-1"))
        .await?;
    assert!(answer.is_some(), "the pending decision is answered");
    let answer = answer.context("the answer")?;
    assert_eq!(answer.metadata_json["answer_delivery"], json!("responder"));
    assert_eq!(answer.metadata_json["answer_outcome"], json!("pending"));
    assert_eq!(answer.metadata_json["answer_attempt"], json!(1));
    let stored_answer = hub.metadata(ANSWER).await?;
    assert_eq!(stored_answer["answer_delivery"], json!("responder"));
    assert_eq!(stored_answer["answer_outcome"], json!("pending"));
    assert_eq!(stored_answer["answer_attempt"], json!(1));
    assert_eq!(
        hub.metadata(DECISION).await?["callback_answer_id"],
        json!(ANSWER.to_string())
    );

    let row = hub
        .db
        .client
        .query_opt(
            "SELECT to_session, metadata_json FROM inter_session_messages WHERE id = $1",
            &[&ANSWER],
        )
        .await?;
    assert!(row.is_some(), "the comms asker still gets its mailbox row");
    let row = row.context("the mailbox row")?;
    assert_eq!(row.try_get::<_, Uuid>(0)?, COMMS_ASKER);
    let metadata: Value = row.try_get(1)?;
    assert_eq!(
        metadata["wake_requested"],
        json!(false),
        "a comms session is never woken"
    );
    Ok(())
}

/// The asker is deleted after the press was checked and before its answer is stored.
#[tokio::test]
async fn a_press_on_a_deleted_askers_decision_stores_the_answer_alone() -> Result<()> {
    let Some(hub) = Hub::open().await? else {
        return Ok(());
    };
    // The channel's operator, who may answer any session's decision.
    let config = json!({"operator_project_id": Uuid::from_u128(1), "allow_from": [DESTINATION]});
    hub.db
        .client
        .execute(
            "UPDATE comms_channels SET enabled = true, config_json = $1 WHERE id = $2",
            &[&config, &MAIN_CHANNEL],
        )
        .await?;
    let press = |decision_id| Press {
        channel_id: MAIN_CHANNEL,
        decision_id,
        sender_id: DESTINATION.into(),
        chat_id: DESTINATION.into(),
        in_topic: false,
    };
    let accept = async |decision, answer, platform_id| {
        let store = HubDecisionStore::new(hub.db.pool.clone(), SYSTEM_SESSION);
        let click = callback(answer, decision, platform_id);
        let store = store.for_press(press(decision));
        store.accept_callback_decision(decision, 2, &click).await
    };
    for (decision, platform_id) in [(DECISION, "100"), (SECOND_DECISION, "101")] {
        let state = pending(platform_id, 2);
        hub.plant_decision(decision, Some(OTHER_ASKER), platform_id, &state)
            .await?;
        assert!(
            press(decision).allowed(&hub.db.pool).await?,
            "{platform_id}"
        );
    }
    let answered = accept(SECOND_DECISION, SECOND_ANSWER, "cb-1").await?;
    assert!(answered.is_some(), "a live asker's decision is answered");

    hub.db
        .client
        .execute("DELETE FROM sessions WHERE id = $1", &[&OTHER_ASKER])
        .await?;
    let before = hub.counts().await?;
    let click = callback(ANSWER, DECISION, "cb-2");
    let answer = accept(DECISION, ANSWER, "cb-2").await?;
    let answer = answer.context("the answer")?;
    assert_eq!(
        answer.metadata_json, click.metadata_json,
        "no delivery stamp"
    );
    let decision = hub.metadata(DECISION).await?;
    assert_eq!(decision["callback_state"], json!("answered"));
    assert!(decision.get("callback_answer_id").is_none());
    assert_eq!(
        hub.counts().await?,
        (before.0 + 1, before.1),
        "the callback alone, no mailbox row"
    );
    Ok(())
}

#[tokio::test]
async fn accept_without_an_asker_persists_the_callback_only() -> Result<()> {
    let Some(hub) = Hub::open().await? else {
        return Ok(());
    };
    hub.plant_decision(DECISION, None, "100", &pending("100", 2))
        .await?;
    let click = callback(ANSWER, DECISION, "cb-1");

    let answer = hub
        .store
        .accept_callback_decision(DECISION, 2, &click)
        .await?;
    assert!(answer.is_some(), "the pending decision is answered");
    let answer = answer.context("the answer")?;
    assert_eq!(answer.id, ANSWER);
    assert_eq!(
        answer.metadata_json, click.metadata_json,
        "no delivery stamp"
    );

    let decision = hub.metadata(DECISION).await?;
    assert_eq!(decision["callback_state"], json!("answered"));
    assert!(decision.get("callback_answer_id").is_none());
    assert_eq!(
        hub.counts().await?,
        (2, 0),
        "the callback alone, no mailbox row"
    );
    Ok(())
}

#[tokio::test]
async fn accept_at_a_stale_generation_writes_nothing() -> Result<()> {
    let Some(hub) = Hub::open().await? else {
        return Ok(());
    };
    let metadata = pending("100", 2);
    hub.plant_decision(DECISION, Some(OTHER_ASKER), "100", &metadata)
        .await?;
    let click = callback(ANSWER, DECISION, "cb-1");
    let before = hub.counts().await?;

    let stale = hub
        .store
        .accept_callback_decision(DECISION, 1, &click)
        .await?;
    assert!(
        stale.is_none(),
        "a click from another generation is refused"
    );
    assert_eq!(hub.metadata(DECISION).await?, metadata);
    assert_eq!(hub.counts().await?, before);

    let current = hub
        .store
        .accept_callback_decision(DECISION, 2, &click)
        .await?;
    assert!(
        current.is_some(),
        "control: the stored generation is accepted"
    );
    Ok(())
}

#[tokio::test]
async fn accept_on_a_closed_decision_writes_nothing() -> Result<()> {
    let Some(hub) = Hub::open().await? else {
        return Ok(());
    };
    let superseded = closed("100", 2, "superseded")?;
    hub.plant_decision(DECISION, Some(OTHER_ASKER), "100", &superseded)
        .await?;
    hub.plant_decision(
        SECOND_DECISION,
        Some(OTHER_ASKER),
        "200",
        &pending("200", 2),
    )
    .await?;
    let before = hub.counts().await?;

    let refused = hub
        .store
        .accept_callback_decision(DECISION, 2, &callback(ANSWER, DECISION, "cb-1"))
        .await?;
    assert!(refused.is_none(), "a closed decision takes no answer");
    assert_eq!(hub.metadata(DECISION).await?, superseded);
    assert_eq!(hub.counts().await?, before);

    let accepted = hub
        .store
        .accept_callback_decision(
            SECOND_DECISION,
            2,
            &callback(SECOND_ANSWER, SECOND_DECISION, "cb-2"),
        )
        .await?;
    assert!(
        accepted.is_some(),
        "control: a pending decision is answered"
    );
    Ok(())
}

#[tokio::test]
async fn accept_rolls_back_when_the_answer_insert_fails() -> Result<()> {
    let Some(hub) = Hub::open().await? else {
        return Ok(());
    };
    let metadata = pending("100", 2);
    hub.plant_decision(DECISION, Some(OTHER_ASKER), "100", &metadata)
        .await?;
    let mut click = callback(ANSWER, DECISION, "cb-1");
    click.channel_id = MISSING_CHANNEL;
    let before = hub.counts().await?;

    let failed = hub
        .store
        .accept_callback_decision(DECISION, 2, &click)
        .await;
    assert!(
        failed.is_err(),
        "the channel key violation fails the acceptance"
    );
    let decision = hub.metadata(DECISION).await?;
    assert!(
        decision.get("callback_state").is_none(),
        "the answer mark rolled back"
    );
    assert!(decision.get("callback_answer_id").is_none());
    assert_eq!(decision, metadata);
    assert_eq!(hub.counts().await?, before, "no answer and no mailbox row");
    Ok(())
}

#[tokio::test]
async fn accept_returns_the_stored_platform_duplicate_as_the_answer() -> Result<()> {
    let Some(hub) = Hub::open().await? else {
        return Ok(());
    };
    hub.plant_decision(DECISION, Some(OTHER_ASKER), "100", &pending("100", 2))
        .await?;
    let first = hub.insert(&callback(SECOND_ANSWER, DECISION, "cb-1")).await;
    assert!(
        first.is_ok(),
        "the earlier copy of the click is stored: {first:?}"
    );

    let answer = hub
        .store
        .accept_callback_decision(DECISION, 2, &callback(ANSWER, DECISION, "cb-1"))
        .await?;
    assert_eq!(answer.map(|message| message.id), Some(SECOND_ANSWER));
    assert_eq!(
        hub.metadata(DECISION).await?["callback_answer_id"],
        json!(SECOND_ANSWER.to_string())
    );
    let mailbox = hub
        .db
        .client
        .query_opt("SELECT id FROM inter_session_messages", &[])
        .await?
        .map(|row| row.try_get::<_, Uuid>(0))
        .transpose()?;
    assert_eq!(
        mailbox,
        Some(SECOND_ANSWER),
        "the mailbox row takes the stored id"
    );
    assert_eq!(hub.counts().await?, (2, 1));
    assert!(
        hub.metadata(SECOND_ANSWER)
            .await?
            .get("answer_delivery")
            .is_none(),
        "the stored copy keeps its own metadata, unstamped"
    );
    let wake: Value = hub
        .db
        .client
        .query_one(
            "SELECT metadata_json->'wake_requested' FROM inter_session_messages",
            &[],
        )
        .await?
        .try_get(0)?;
    assert_eq!(
        wake,
        json!(false),
        "the unstamped answer requests no wake, as in Python"
    );
    Ok(())
}

#[tokio::test]
async fn accept_refuses_a_callback_carrying_registry_keys() -> Result<()> {
    let Some(hub) = Hub::open().await? else {
        return Ok(());
    };
    let metadata = pending("100", 2);
    hub.plant_decision(DECISION, Some(OTHER_ASKER), "100", &metadata)
        .await?;
    hub.plant_decision(
        SECOND_DECISION,
        Some(OTHER_ASKER),
        "200",
        &pending("200", 2),
    )
    .await?;
    let before = hub.counts().await?;

    let mut answer_keyed = callback(ANSWER, DECISION, "cb-1");
    answer_keyed.metadata_json["callback_answer_id"] = json!(SECOND_ANSWER.to_string());
    let other_decision = callback(ANSWER, SECOND_DECISION, "cb-1");
    let mut unbound = callback(ANSWER, DECISION, "cb-1");
    unbound
        .metadata_json
        .as_object_mut()
        .context("callback metadata")?
        .remove("callback_decision_id");
    for (click, why) in [
        (&answer_keyed, "a callback carrying callback_answer_id"),
        (&other_decision, "a callback bound to another decision"),
        (&unbound, "a callback bound to no decision"),
    ] {
        let refused = hub
            .store
            .accept_callback_decision(DECISION, 2, click)
            .await?;
        assert!(refused.is_none(), "{why} is refused");
        assert_eq!(
            hub.metadata(DECISION).await?,
            metadata,
            "{why} writes nothing"
        );
        assert_eq!(hub.counts().await?, before, "{why} writes nothing");
    }
    assert_eq!(hub.metadata(SECOND_DECISION).await?, pending("200", 2));

    let accepted = hub
        .store
        .accept_callback_decision(DECISION, 2, &callback(ANSWER, DECISION, "cb-1"))
        .await?;
    assert!(
        accepted.is_some(),
        "control: a callback bound to this decision alone is accepted"
    );
    Ok(())
}

// --- claim_callback_reissue ---

#[tokio::test]
async fn claim_advances_a_fresh_pending_decision() -> Result<()> {
    let Some(hub) = Hub::open().await? else {
        return Ok(());
    };
    let metadata = pending("100", 2);
    hub.plant_decision(DECISION, Some(OTHER_ASKER), "100", &metadata)
        .await?;

    assert!(hub.store.claim_callback_reissue(DECISION, 2).await?);
    let mut expected = metadata;
    expected["callback_generation"] = json!(3);
    assert_eq!(hub.metadata(DECISION).await?, expected);
    Ok(())
}

#[tokio::test]
async fn claim_reads_an_absent_generation_as_zero() -> Result<()> {
    let Some(hub) = Hub::open().await? else {
        return Ok(());
    };
    hub.plant_decision(DECISION, Some(OTHER_ASKER), "100", &json!({}))
        .await?;

    assert!(hub.store.claim_callback_reissue(DECISION, 0).await?);
    assert_eq!(
        hub.metadata(DECISION).await?,
        json!({"callback_generation": 1})
    );
    Ok(())
}

#[tokio::test]
async fn claim_refuses_a_stale_generation() -> Result<()> {
    let Some(hub) = Hub::open().await? else {
        return Ok(());
    };
    let metadata = pending("100", 2);
    hub.plant_decision(DECISION, Some(OTHER_ASKER), "100", &metadata)
        .await?;

    assert!(!hub.store.claim_callback_reissue(DECISION, 1).await?);
    assert_eq!(hub.metadata(DECISION).await?, metadata, "nothing advanced");
    assert!(
        hub.store.claim_callback_reissue(DECISION, 2).await?,
        "control: the stored generation is claimed"
    );
    Ok(())
}

#[tokio::test]
async fn claim_refuses_a_closed_decision() -> Result<()> {
    let Some(hub) = Hub::open().await? else {
        return Ok(());
    };
    let answered = closed("100", 2, "answered")?;
    hub.plant_decision(DECISION, Some(OTHER_ASKER), "100", &answered)
        .await?;
    hub.plant_decision(
        SECOND_DECISION,
        Some(OTHER_ASKER),
        "200",
        &pending("200", 2),
    )
    .await?;

    assert!(!hub.store.claim_callback_reissue(DECISION, 2).await?);
    assert_eq!(hub.metadata(DECISION).await?, answered, "nothing advanced");
    assert!(
        hub.store.claim_callback_reissue(SECOND_DECISION, 2).await?,
        "control: a pending decision is claimed"
    );
    Ok(())
}

// --- stage_callback_edit ---

#[tokio::test]
async fn stage_with_a_keyboard_replaces_a_pending_decisions_buttons() -> Result<()> {
    let Some(hub) = Hub::open().await? else {
        return Ok(());
    };
    let metadata = pending("100", 2);
    hub.plant_decision(DECISION, Some(OTHER_ASKER), "100", &metadata)
        .await?;
    let buttons = keyboard("Reject");

    let staged = hub
        .store
        .stage_callback_edit(DECISION, 2, "Ship it now?", Some(&buttons))
        .await?;
    assert!(staged, "the pending decision takes the new buttons");
    let mut expected = metadata;
    expected["inline_keyboard"] = buttons;
    expected["callback_generation"] = json!(3);
    assert_eq!(
        hub.stored(DECISION).await?,
        ("Ship it now?".to_owned(), expected)
    );
    Ok(())
}

#[tokio::test]
async fn stage_with_a_keyboard_refuses_a_closed_decision() -> Result<()> {
    let Some(hub) = Hub::open().await? else {
        return Ok(());
    };
    let answered = closed("100", 2, "answered")?;
    hub.plant_decision(DECISION, Some(OTHER_ASKER), "100", &answered)
        .await?;
    hub.plant_decision(
        SECOND_DECISION,
        Some(OTHER_ASKER),
        "200",
        &pending("200", 2),
    )
    .await?;
    let buttons = keyboard("Reject");

    let refused = hub
        .store
        .stage_callback_edit(DECISION, 2, "Ship it now?", Some(&buttons))
        .await?;
    assert!(!refused, "a closed decision is never reopened");
    assert_eq!(
        hub.stored(DECISION).await?,
        (DECISION_TEXT.to_owned(), answered)
    );
    assert!(
        hub.store
            .stage_callback_edit(SECOND_DECISION, 2, "Ship it now?", Some(&buttons))
            .await?,
        "control: a pending decision takes the buttons"
    );
    Ok(())
}

#[tokio::test]
async fn stage_without_a_keyboard_supersedes_a_pending_decision() -> Result<()> {
    let Some(hub) = Hub::open().await? else {
        return Ok(());
    };
    let metadata = pending("100", 2);
    hub.plant_decision(DECISION, Some(OTHER_ASKER), "100", &metadata)
        .await?;

    let staged = hub
        .store
        .stage_callback_edit(DECISION, 2, "Withdrawn", None)
        .await?;
    assert!(staged, "an edit without buttons is staged");
    let mut expected = metadata;
    expected["callback_state"] = json!("superseded");
    expected["callback_generation"] = json!(3);
    assert_eq!(
        hub.stored(DECISION).await?,
        ("Withdrawn".to_owned(), expected),
        "superseded, with the stored keyboard key left in place"
    );
    Ok(())
}

#[tokio::test]
async fn stage_without_a_keyboard_keeps_a_closed_state() -> Result<()> {
    let Some(hub) = Hub::open().await? else {
        return Ok(());
    };
    let answered = closed("100", 2, "answered")?;
    hub.plant_decision(DECISION, Some(OTHER_ASKER), "100", &answered)
        .await?;

    let staged = hub
        .store
        .stage_callback_edit(DECISION, 2, "Answered: approve", None)
        .await?;
    assert!(staged, "a closed decision's text can still change");
    let mut expected = answered;
    expected["callback_generation"] = json!(3);
    assert_eq!(
        hub.stored(DECISION).await?,
        ("Answered: approve".to_owned(), expected),
        "the answered state is kept"
    );
    Ok(())
}

#[tokio::test]
async fn stage_refuses_a_stale_generation() -> Result<()> {
    let Some(hub) = Hub::open().await? else {
        return Ok(());
    };
    let metadata = pending("100", 2);
    hub.plant_decision(DECISION, Some(OTHER_ASKER), "100", &metadata)
        .await?;

    let stale = hub
        .store
        .stage_callback_edit(DECISION, 3, "Withdrawn", None)
        .await?;
    assert!(!stale, "an edit observed at another generation is refused");
    assert_eq!(
        hub.stored(DECISION).await?,
        (DECISION_TEXT.to_owned(), metadata)
    );
    assert!(
        hub.store
            .stage_callback_edit(DECISION, 2, "Withdrawn", None)
            .await?,
        "control: the stored generation is staged"
    );
    Ok(())
}

// --- record_platform_message_ids ---

#[tokio::test]
async fn record_platform_message_ids_writes_the_list() -> Result<()> {
    let Some(hub) = Hub::open().await? else {
        return Ok(());
    };
    let metadata = pending("100", 2);
    hub.plant_decision(DECISION, Some(OTHER_ASKER), "100", &metadata)
        .await?;
    let chunks = vec!["900".to_owned(), "901".to_owned(), "902".to_owned()];

    hub.store
        .record_platform_message_ids(DECISION, chunks.clone())
        .await?;
    let mut expected = metadata;
    expected["platform_message_ids"] = json!(chunks);
    assert_eq!(hub.metadata(DECISION).await?, expected);
    Ok(())
}

// --- restore_callback_edit ---

/// The decision of `previous` staged by a buttons edit to generation 3.
async fn plant_staged(hub: &Hub) -> Result<CommsMessage> {
    let before = pending("100", 2);
    let mut staged = closed("100", 3, "superseded")?;
    staged["inline_keyboard"] = keyboard("Reject");
    hub.plant_decision(DECISION, Some(OTHER_ASKER), "100", &staged)
        .await?;
    hub.db
        .client
        .execute(
            "UPDATE comms_messages SET content = 'Staged text' WHERE id = $1",
            &[&DECISION],
        )
        .await?;
    Ok(decision_message(DECISION, DECISION_TEXT, before))
}

#[tokio::test]
async fn restore_at_the_staged_generation_restores_content_and_keys() -> Result<()> {
    let Some(hub) = Hub::open().await? else {
        return Ok(());
    };
    let previous = plant_staged(&hub).await?;

    let restored = hub.store.restore_callback_edit(&previous, 3).await?;
    assert!(restored, "the refused edit is undone");
    assert_eq!(
        hub.stored(DECISION).await?,
        (DECISION_TEXT.to_owned(), previous.metadata_json.clone()),
        "content, keyboard and generation restored; the state previous lacked is dropped"
    );
    Ok(())
}

#[tokio::test]
async fn restore_refuses_a_stale_generation() -> Result<()> {
    let Some(hub) = Hub::open().await? else {
        return Ok(());
    };
    let previous = plant_staged(&hub).await?;
    let staged = hub.stored(DECISION).await?;

    assert!(!hub.store.restore_callback_edit(&previous, 2).await?);
    assert_eq!(
        hub.stored(DECISION).await?,
        staged,
        "the row moved on; nothing restored"
    );
    assert!(
        hub.store.restore_callback_edit(&previous, 3).await?,
        "control: the staged generation is restored"
    );
    Ok(())
}

// --- generation range ---

#[tokio::test]
async fn generations_beyond_i64_max_are_refused_without_writing() -> Result<()> {
    let Some(hub) = Hub::open().await? else {
        return Ok(());
    };
    let metadata = pending("100", 2);
    hub.plant_decision(DECISION, Some(OTHER_ASKER), "100", &metadata)
        .await?;
    let before = hub.counts().await?;
    let too_far = u64::try_from(i64::MAX)? + 1;
    let refused = |result: &Result<bool, StoreError>| matches!(result, Err(StoreError::Generation(id)) if *id == DECISION);

    let accept = hub
        .store
        .accept_callback_decision(DECISION, too_far, &callback(ANSWER, DECISION, "cb-1"))
        .await;
    assert!(
        matches!(accept, Err(StoreError::Generation(id)) if id == DECISION),
        "accept refuses: {accept:?}"
    );
    let claim = hub.store.claim_callback_reissue(DECISION, u64::MAX).await;
    assert!(refused(&claim), "claim refuses: {claim:?}");
    let stage = hub
        .store
        .stage_callback_edit(DECISION, too_far, "Withdrawn", None)
        .await;
    assert!(refused(&stage), "stage refuses: {stage:?}");
    let previous = decision_message(DECISION, DECISION_TEXT, metadata.clone());
    let restore = hub.store.restore_callback_edit(&previous, too_far).await;
    assert!(refused(&restore), "restore refuses: {restore:?}");

    assert_eq!(
        hub.stored(DECISION).await?,
        (DECISION_TEXT.to_owned(), metadata)
    );
    assert_eq!(hub.counts().await?, before);
    Ok(())
}
