use std::collections::HashMap;
use std::future::{Future, poll_fn};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use chrono::{DateTime, TimeDelta, Utc};
use gobby_agents::attention::{
    AttentionEpisodeResult, AttentionMetadata, AttentionState, AttentionStore, AttentionTransition,
    turn_started_at, turn_started_at_in,
};
use gobby_core::family::{FramePublisher, PublishRefused};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio_postgres::{Client, NoTls};
use uuid::Uuid;

#[path = "attention_store/turn_lifecycle.rs"]
mod turn_lifecycle;

const SESSION: &str = "fixture-session";
const RUN: &str = "fixture-run";
const SELECT_ROW: &str =
    "SELECT to_jsonb(attention_states) FROM attention_states WHERE entry_id = $1";
const CORPUS_EPOCH_SECONDS: i64 = 1_795_435_200;

struct Published {
    event: Value,
    committed: Option<Value>,
}

const FIRST_ENTRY: &str = "synthetic-first-publication";
const SECOND_ENTRY: &str = "synthetic-second-publication";

#[derive(Default)]
struct PublicationGate {
    entered: Notify,
    release: Notify,
    clock_reads: AtomicU64,
}

struct Fixture {
    store: AttentionStore,
    client: Arc<Client>,
    seconds: Arc<AtomicU64>,
    events: Arc<Mutex<Vec<Published>>>,
    database: RunDatabase,
}

fn fixture_pool(url: &str) -> Result<Pool> {
    Ok(Pool::build(
        url,
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-attention-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?)
}

impl Fixture {
    async fn open() -> Result<Self> {
        Self::with_publication_gate(None).await
    }

    async fn with_publication_gate(gate: Option<Arc<PublicationGate>>) -> Result<Self> {
        let url = database_url_for_tests()?;
        let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
        let database = tokio::task::spawn_blocking(move || {
            let identity = schema_identity();
            start_migrated_run_database(
                &guard,
                identity.runner_protocol_version,
                &identity.root_hash,
                |url| {
                    let mut client = connect_readwrite_without_grant(url)?;
                    SchemaRunner::new(&mut client, "public")?.apply()?;
                    Ok(())
                },
            )
        })
        .await??;
        let (client, connection) = tokio_postgres::connect(database.url(), NoTls).await?;
        tokio::spawn(connection);
        let client = Arc::new(client);
        let pool = fixture_pool(database.url())?;
        let seconds = Arc::new(AtomicU64::new(0));
        let events = Arc::new(Mutex::new(Vec::new()));
        let origin = Instant::now();
        let clock_seconds = Arc::clone(&seconds);
        let clock_gate = gate.clone();
        let observer = Arc::clone(&client);
        let recorded = Arc::clone(&events);
        let store = AttentionStore::new(
            pool,
            move || {
                if let Some(gate) = &clock_gate {
                    gate.clock_reads.fetch_add(1, Ordering::Relaxed);
                }
                let offset = clock_seconds.load(Ordering::Relaxed);
                (wall_time(offset), origin + Duration::from_secs(offset))
            },
            move |event| {
                let observer = Arc::clone(&observer);
                let recorded = Arc::clone(&recorded);
                let gate = gate.clone();
                Box::pin(async move {
                    let id = event["entry_id"].as_str().unwrap();
                    let committed = observer.query_opt(SELECT_ROW, &[&id]).await.unwrap();
                    if let Some(gate) = gate.filter(|_| id == FIRST_ENTRY) {
                        gate.entered.notify_one();
                        gate.release.notified().await;
                    }
                    recorded.lock().unwrap().push(Published {
                        event,
                        committed: committed.map(|row| row.get(0)),
                    });
                })
            },
        );
        Ok(Self {
            store,
            client,
            seconds,
            events,
            database,
        })
    }

    fn advance(&self, seconds: u64) {
        self.seconds.fetch_add(seconds, Ordering::Relaxed);
    }

    fn drain_events(&self) -> Vec<Published> {
        std::mem::take(&mut *self.events.lock().unwrap())
    }

    async fn seed(&self, step: &Value) -> Result<()> {
        let entry = entry_id(step["entry"].as_str().unwrap());
        let state = step["state"].as_str();
        let reason = step["reason"].as_str();
        let kind = step["kind"].as_str();
        let fingerprint = step["fingerprint"].as_str();
        let payload = step.get("payload").cloned().unwrap_or_else(|| json!({}));
        let session = step["session"].as_str().map(|_| SESSION).or_else(|| {
            (step["entry"] == "session" || step["entry"] == "synthetic-entry-provider-error")
                .then_some(SESSION)
        });
        let now = wall_time(self.seconds.load(Ordering::Relaxed));
        let updated_at = match step["age"].as_str() {
            Some("old") => now - TimeDelta::hours(2),
            Some("future") => now + TimeDelta::minutes(1),
            _ => now,
        };
        let since = state.map(|_| now);
        let attention_id = Uuid::new_v4().to_string();
        self.client.execute(
            "INSERT INTO attention_states
             (entry_id, session_id, attention_id, state, reason, kind, fingerprint, payload, since, updated_at)
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)",
            &[&entry, &session, &attention_id, &state, &reason, &kind, &fingerprint, &payload, &since, &updated_at],
        ).await?;
        Ok(())
    }
}

fn wall_time(offset: u64) -> DateTime<Utc> {
    DateTime::from_timestamp(CORPUS_EPOCH_SECONDS + i64::try_from(offset).unwrap(), 0).unwrap()
}

#[tokio::test]
async fn turn_start_reads_the_current_exact_session_row() -> Result<()> {
    let fixture = Fixture::open().await?;
    let pool = fixture_pool(fixture.database.url())?;
    let session = Uuid::new_v4();
    let entry = format!("session:{session}");
    fixture
        .seed(&json!({
            "entry": entry,
            "payload": {"turn_lifecycle": {"started_at": "2026-01-02T04:04:05.123456+01:00"}}
        }))
        .await?;
    fixture
        .seed(&json!({
            "entry": format!("run:{session}"),
            "payload": {"turn_lifecycle": {"started_at": "2026-01-01T00:00:00Z"}}
        }))
        .await?;
    let expected = "2026-01-02T03:04:05.123456Z".parse::<DateTime<Utc>>()?;
    assert_eq!(
        turn_started_at(&pool, session).await?,
        Some(expected),
        "the session row wins even without a visible attention state"
    );

    let replacement = json!({"turn_lifecycle": {"started_at": "2026-01-02T03:06:07Z"}});
    fixture
        .client
        .execute(
            "UPDATE attention_states SET payload = $1 WHERE entry_id = $2",
            &[&replacement, &entry],
        )
        .await?;
    let expected = "2026-01-02T03:06:07Z".parse::<DateTime<Utc>>()?;
    assert_eq!(turn_started_at(&pool, session).await?, Some(expected));
    let stored: Value = fixture
        .client
        .query_one(
            "SELECT payload FROM attention_states WHERE entry_id = $1",
            &[&entry],
        )
        .await?
        .try_get(0)?;
    assert_eq!(stored, replacement);
    assert!(fixture.drain_events().is_empty());
    Ok(())
}

#[tokio::test]
async fn turn_start_uses_the_callers_snapshot() -> Result<()> {
    let fixture = Fixture::open().await?;
    let pool = fixture_pool(fixture.database.url())?;
    let session = Uuid::new_v4();
    let entry = format!("session:{session}");
    let original = "2026-01-02T03:04:05Z";
    let replacement = "2026-01-02T03:06:07Z";
    fixture
        .seed(&json!({
            "entry": entry,
            "payload": {"turn_lifecycle": {"started_at": original}}
        }))
        .await?;
    let observed = pool
        .read_snapshot(async |tx| -> Result<_> {
            let updated = fixture
                .client
                .execute(
                    "UPDATE attention_states SET payload = $1 WHERE entry_id = $2",
                    &[
                        &json!({"turn_lifecycle": {"started_at": replacement}}),
                        &entry,
                    ],
                )
                .await?;
            assert_eq!(
                updated, 1,
                "the independent update must reach the session row"
            );
            Ok(turn_started_at_in(tx, session).await?)
        })
        .await?;
    assert_eq!(
        observed,
        Some(original.parse::<DateTime<Utc>>()?),
        "the transaction-scoped reader must see the caller's original snapshot"
    );
    assert_eq!(
        turn_started_at(&pool, session).await?,
        Some(replacement.parse::<DateTime<Utc>>()?)
    );
    Ok(())
}

#[tokio::test]
async fn turn_start_treats_the_legacy_naive_timestamp_as_utc() -> Result<()> {
    let fixture = Fixture::open().await?;
    let pool = fixture_pool(fixture.database.url())?;
    let session = Uuid::new_v4();
    fixture
        .seed(&json!({
            "entry": format!("session:{session}"),
            "payload": {"turn_lifecycle": {"started_at": "2026-01-02 03:04:05.123456"}}
        }))
        .await?;
    let expected = "2026-01-02T03:04:05.123456Z".parse::<DateTime<Utc>>()?;
    assert_eq!(turn_started_at(&pool, session).await?, Some(expected));
    Ok(())
}

#[tokio::test]
async fn turn_start_ignores_missing_or_invalid_stored_values() -> Result<()> {
    let fixture = Fixture::open().await?;
    let pool = fixture_pool(fixture.database.url())?;
    let missing = Uuid::new_v4();
    fixture
        .seed(&json!({
            "entry": format!("run:{missing}"),
            "payload": {"turn_lifecycle": {"started_at": "2026-01-02T03:04:05Z"}}
        }))
        .await?;
    assert_eq!(turn_started_at(&pool, missing).await?, None);
    for payload in [
        json!({}),
        json!({"turn_lifecycle": []}),
        json!({"turn_lifecycle": {"started_at": null}}),
        json!({"turn_lifecycle": {"started_at": 123}}),
        json!({"turn_lifecycle": {"started_at": "invalid timestamp"}}),
    ] {
        let session = Uuid::new_v4();
        fixture
            .seed(&json!({"entry": format!("session:{session}"), "payload": payload}))
            .await?;
        assert_eq!(turn_started_at(&pool, session).await?, None);
    }
    Ok(())
}

fn entry_id(alias: &str) -> String {
    match alias {
        "session" => format!("session:{SESSION}"),
        "run:synthetic-run" => format!("run:{RUN}"),
        other => other.to_owned(),
    }
}

fn format_state(state: &AttentionState) -> Value {
    json!({
        "entry_id": state.entry_id, "run_id": state.run_id, "session_id": state.session_id,
        "attention_id": state.attention_id, "state": state.state, "reason": state.reason,
        "kind": state.kind, "fingerprint": state.fingerprint, "payload": state.payload,
        "since": state.since.map(|value| value.to_rfc3339()),
        "seen_at": state.seen_at.map(|value| value.to_rfc3339()),
        "updated_at": state.updated_at.to_rfc3339(),
    })
}

fn event_payload(event: &Value, run_id: Option<&str>) -> Value {
    let mut payload = event.clone();
    let fields = payload.as_object_mut().unwrap();
    for key in [
        "type",
        "event",
        "parent_session_id",
        "timestamp",
        "mode",
        "provider",
        "pid",
    ] {
        fields.remove(key);
    }
    if event["type"] == "agent_event" {
        if fields.contains_key("state") {
            fields.insert("run_id".into(), json!(run_id));
        } else {
            fields.remove("run_id");
            fields.remove("session_id");
        }
    }
    payload
}

fn expected_agent_event(mut payload: Value, event: &str, run_id: &str, seconds: u64) -> Value {
    payload.as_object_mut().unwrap().extend([
        ("type".into(), json!("agent_event")),
        ("event".into(), json!(event)),
        ("run_id".into(), json!(run_id)),
        ("parent_session_id".into(), json!("")),
        ("timestamp".into(), json!(wall_time(seconds).to_rfc3339())),
        ("mode".into(), Value::Null),
        ("provider".into(), Value::Null),
        ("pid".into(), Value::Null),
    ]);
    payload
}

fn expected_state(
    recorded: &Value,
    current: &AttentionState,
    ids: &mut HashMap<String, String>,
) -> Value {
    let placeholder = recorded["attention_id"].as_str().unwrap();
    if !ids.contains_key(placeholder) {
        assert!(!ids.values().any(|id| id == &current.attention_id));
        assert!(Uuid::parse_str(&current.attention_id).is_ok());
        ids.insert(placeholder.into(), current.attention_id.clone());
    }
    let mut expected = recorded.clone();
    expected["attention_id"] = json!(ids[placeholder]);
    expected["entry_id"] = json!(
        recorded["entry_id"]
            .as_str()
            .unwrap()
            .replace("@id-00@", SESSION)
            .replace("@id-01@", RUN)
    );
    if expected["session_id"].is_string() {
        expected["session_id"] = json!(SESSION);
    }
    if expected["run_id"].is_string() {
        expected["run_id"] = json!(RUN);
    }
    expected
}

fn corpus() -> Value {
    serde_json::from_str(include_str!(
        "../../../tests/contracts/turn_attention/cases/transition.json"
    ))
    .unwrap()
}

fn blocked(entry: &str) -> AttentionTransition<'_> {
    AttentionTransition {
        entry_id: entry,
        state: Some("blocked"),
        reason: Some("question"),
        kind: Some("actionable"),
        fingerprint: Some("fixture-prompt"),
        ..AttentionTransition::default()
    }
}

#[tokio::test]
async fn attention_frame_publisher_preserves_order_after_a_refused_frame() -> Result<()> {
    let fixture = Fixture::open().await?;
    let publisher = Arc::new(RecordingFramePublisher::default());
    let frame_publisher: Arc<dyn FramePublisher> = publisher.clone();
    let start = Instant::now();
    let store = AttentionStore::with_frame_publisher(
        fixture_pool(fixture.database.url())?,
        move || (wall_time(0), start),
        frame_publisher,
    );

    let transition = store.transition(blocked(FIRST_ENTRY)).await?;
    assert!(transition.applied);
    assert!(!store.transition(blocked(FIRST_ENTRY)).await?.applied);
    store
        .set_metadata(FIRST_ENTRY, &json!("working"), &json!(1000))
        .await?;
    assert!(store.clear_metadata(FIRST_ENTRY).await?);
    assert!(!store.clear_metadata(FIRST_ENTRY).await?);
    let snapshot = store.snapshot().await?;
    assert_eq!(snapshot.seq, 3);
    assert_eq!(snapshot.states.len(), 1);
    assert_eq!(snapshot.states[0].entry_id, FIRST_ENTRY);
    assert_eq!(snapshot.states[0].state.as_deref(), Some("blocked"));

    let attempts = publisher.attempts.lock().unwrap();
    assert_eq!(
        attempts.len(),
        3,
        "one frame attempt for each committed change"
    );
    let names = [
        "attention_changed",
        "attention_metadata_changed",
        "attention_metadata_changed",
    ];
    for (index, ((filter, frames), name)) in attempts.iter().zip(names).enumerate() {
        let [frame] = frames.as_slice() else {
            anyhow::bail!("attention publication must contain exactly one frame");
        };
        assert_eq!(serde_json::from_str::<Value>(frame)?, *filter);
        assert_eq!(filter["event"], name);
        assert_eq!(filter["entry_id"], FIRST_ENTRY);
        assert_eq!(filter["epoch"], json!(snapshot.epoch));
        assert_eq!(filter["seq"], json!(index + 1));
    }
    assert_eq!(attempts[1].0["metadata"]["text"], "working");
    assert_eq!(attempts[2].0["metadata"], Value::Null);
    Ok(())
}

#[derive(Default)]
struct RecordingFramePublisher {
    attempts: Mutex<Vec<(Value, Vec<String>)>>,
}

impl FramePublisher for RecordingFramePublisher {
    fn publish_frames(&self, filter: &Value, frames: Vec<String>) -> Result<(), PublishRefused> {
        self.attempts.lock().unwrap().push((filter.clone(), frames));
        if filter["seq"] == 1 {
            return Err(PublishRefused);
        }
        Ok(())
    }
}

#[tokio::test]
async fn transition_vectors_match_python() -> Result<()> {
    let corpus = corpus();
    for case in corpus["cases"].as_array().unwrap().iter().filter(|case| {
        case["id"] != "snapshot_excludes_cleared_rows"
            && case["id"] != "transition_sweeps_old_empty_rows"
    }) {
        let fixture = Fixture::open().await?;
        let case_id = case["id"].as_str().unwrap();
        let mut ids = HashMap::new();
        let steps = case["steps"].as_array().unwrap();
        let expected_steps = case["expect"]["steps"].as_array().unwrap();
        assert_eq!(steps.len(), expected_steps.len());
        for (index, (step, expected)) in steps.iter().zip(expected_steps).enumerate() {
            match step["op"].as_str().unwrap() {
                "advance_clock" => fixture.advance(step["seconds"].as_u64().unwrap()),
                "seed_row" => fixture.seed(step).await?,
                // Run and session IDs are text references in the attention table.
                "seed_run" => assert_eq!(step["name"], "synthetic-run"),
                "transition" => {
                    let entry = entry_id(step["entry"].as_str().unwrap());
                    let existing = fixture
                        .client
                        .query_opt(SELECT_ROW, &[&entry])
                        .await?
                        .map(|row| row.get::<_, Value>(0));
                    let expected_attention_id = step["expected_attention_id"].as_str().map(|id| {
                        if id == "current" {
                            existing.as_ref().unwrap()["attention_id"].as_str().unwrap()
                        } else {
                            id
                        }
                    });
                    let expected_fingerprint = step["expected_fingerprint"].as_str().map(|id| {
                        if id == "current" {
                            existing.as_ref().unwrap()["fingerprint"].as_str().unwrap()
                        } else {
                            id
                        }
                    });
                    let result = fixture
                        .store
                        .transition(AttentionTransition {
                            entry_id: &entry,
                            run_id: step["run"].as_str().map(|_| RUN),
                            session_id: step["session"].as_str().map(|_| SESSION),
                            state: step["state"].as_str(),
                            reason: step["reason"].as_str(),
                            kind: step["kind"].as_str(),
                            fingerprint: step["fingerprint"].as_str(),
                            payload: step.get("payload"),
                            expected_attention_id,
                            expected_fingerprint,
                            mark_seen: step["mark_seen"] == true,
                            ..AttentionTransition::default()
                        })
                        .await;
                    if let Some(message) = expected["raised"]["message"].as_str() {
                        assert_eq!(
                            result.unwrap_err().message(),
                            message,
                            "{case_id} step {index}"
                        );
                        assert!(fixture.drain_events().is_empty());
                        continue;
                    }
                    let result = result?;
                    assert_eq!(
                        result.applied,
                        expected["result"]["applied"].as_bool().unwrap(),
                        "{case_id} step {index}"
                    );
                    let expected_row = &expected["result"]["current"];
                    let observed = fixture.client.query_opt(SELECT_ROW, &[&entry]).await?;
                    if expected_row.is_null() {
                        assert!(
                            result.current.is_none() && observed.is_none(),
                            "{case_id} step {index}"
                        );
                    } else {
                        let current = result.current.as_ref().unwrap();
                        let expected = expected_state(expected_row, current, &mut ids);
                        assert_eq!(format_state(current), expected, "{case_id} step {index}");
                        assert_eq!(
                            observed.unwrap().get::<_, Value>(0),
                            expected,
                            "{case_id} step {index}"
                        );
                    }
                    let events = fixture.drain_events();
                    assert_eq!(
                        events.len(),
                        usize::from(result.applied),
                        "{case_id} step {index}"
                    );
                }
                op => panic!("unexpected corpus operation {op}"),
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn expected_payload_cas_is_exact() -> Result<()> {
    let fixture = Fixture::open().await?;
    let entry = "synthetic-entry-payload";
    let payload = json!({"detail":"original", "generation":1});
    let partial = json!({"generation":1});
    let empty = json!({});
    let refused = fixture
        .store
        .transition(AttentionTransition {
            expected_payload: Some(&partial),
            ..blocked(entry)
        })
        .await?;
    assert!(!refused.applied && refused.current.is_none());
    assert!(fixture.drain_events().is_empty());
    let opened = fixture
        .store
        .transition(AttentionTransition {
            payload: Some(&payload),
            expected_payload: Some(&empty),
            ..blocked(entry)
        })
        .await?;
    assert!(opened.applied, "absent row compares as an empty object");
    assert_eq!(fixture.drain_events().len(), 1);
    let refused = fixture
        .store
        .transition(AttentionTransition {
            entry_id: entry,
            expected_payload: Some(&partial),
            ..AttentionTransition::default()
        })
        .await?;
    assert!(!refused.applied);
    assert_eq!(refused.current, opened.current);
    assert!(fixture.drain_events().is_empty());
    let cleared = fixture
        .store
        .transition(AttentionTransition {
            entry_id: entry,
            expected_payload: Some(&payload),
            ..AttentionTransition::default()
        })
        .await?;
    assert!(cleared.applied);
    assert_eq!(cleared.current.unwrap().payload, empty);
    let events = fixture.drain_events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].event["seq"], 2);
    Ok(())
}

#[tokio::test]
async fn cursor_assigns_after_commit_and_never_on_failed_transaction() -> Result<()> {
    let fixture = Fixture::open().await?;
    let old = "synthetic-empty-before-rollback";
    fixture.seed(&json!({"entry": old, "age":"old"})).await?;
    fixture
        .client
        .batch_execute(
            "ALTER TABLE attention_states ADD CHECK (entry_id <> 'synthetic-entry-rejected')",
        )
        .await?;
    let failure = fixture
        .store
        .transition(blocked("synthetic-entry-rejected"))
        .await;
    assert!(
        failure.is_err(),
        "database constraint must abort the transition"
    );
    assert!(fixture.drain_events().is_empty());
    assert!(
        fixture
            .client
            .query_opt(SELECT_ROW, &[&old])
            .await?
            .is_some(),
        "the failed transition must roll back its sweep"
    );
    assert_eq!(fixture.store.snapshot().await?.seq, 0);

    let applied = fixture
        .store
        .transition(blocked("synthetic-entry-event"))
        .await?;
    assert!(applied.applied);
    let current = applied.current.unwrap();
    let events = fixture.drain_events();
    assert_eq!(events.len(), 1);
    let published = &events[0];
    assert_eq!(
        published.committed.as_ref(),
        Some(&format_state(&current)),
        "publication must see the committed row from another connection"
    );
    let cursor = fixture.store.snapshot().await?;
    assert!(!cursor.epoch.is_nil());
    assert_eq!(cursor.seq, 1);
    let mut expected = format_state(&current);
    let expected_fields = expected.as_object_mut().unwrap();
    expected_fields.remove("updated_at");
    expected_fields.insert("epoch".into(), json!(cursor.epoch));
    expected_fields.insert("seq".into(), json!(cursor.seq));
    assert_eq!(
        event_payload(&published.event, current.run_id.as_deref()),
        expected
    );
    Ok(())
}

#[tokio::test]
async fn empty_row_sweep_is_bounded_and_preserves_live_facts() -> Result<()> {
    let fixture = Fixture::open().await?;
    let old = wall_time(0) - TimeDelta::hours(2);
    fixture.client.execute(
        "INSERT INTO attention_states (entry_id, attention_id, updated_at)
         SELECT 'synthetic-old-' || id, 'old-episode-' || id, $1 FROM generate_series(1, 257) AS id",
        &[&old],
    ).await?;
    fixture
        .seed(&json!({"entry":"synthetic-recent","age":"future"}))
        .await?;
    fixture.seed(&json!({"entry":"synthetic-lifecycle","age":"old","payload":{"turn_lifecycle":{"generation":2}}})).await?;
    let sweep = || AttentionTransition {
        entry_id: "synthetic-trigger",
        ..AttentionTransition::default()
    };
    assert!(!fixture.store.transition(sweep()).await?.applied);
    let count = || async {
        fixture
            .client
            .query_one(
                "SELECT count(*) FROM attention_states WHERE entry_id LIKE 'synthetic-old-%'",
                &[],
            )
            .await
            .map(|row| row.get::<_, i64>(0))
    };
    assert_eq!(
        count().await?,
        1,
        "only 256 old empty rows are swept in one transaction"
    );
    fixture.advance(61);
    assert!(!fixture.store.transition(sweep()).await?.applied);
    assert_eq!(count().await?, 0);
    fixture
        .seed(&json!({"entry":"synthetic-old-during-cooldown","age":"old"}))
        .await?;
    fixture.advance(30);
    assert!(!fixture.store.transition(sweep()).await?.applied);
    assert_eq!(
        count().await?,
        1,
        "a non-full sweep starts the 60-second cooldown"
    );
    fixture.advance(31);
    assert!(!fixture.store.transition(sweep()).await?.applied);
    assert_eq!(count().await?, 0);
    let kept = fixture
        .client
        .query_one(
            "SELECT array_agg(entry_id ORDER BY entry_id) FROM attention_states",
            &[],
        )
        .await?
        .get::<_, Vec<String>>(0);
    assert_eq!(kept, ["synthetic-lifecycle", "synthetic-recent"]);
    assert!(fixture.drain_events().is_empty());
    Ok(())
}

#[tokio::test]
async fn snapshot_excludes_cleared_rows() -> Result<()> {
    let fixture = Fixture::open().await?;
    let corpus = corpus();
    let case = corpus["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["id"] == "snapshot_excludes_cleared_rows")
        .unwrap();
    for step in case["steps"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|step| step["op"] == "seed_row")
    {
        fixture.seed(step).await?;
    }
    let snapshot = fixture.store.snapshot().await?;
    let expected = case["expect"]["steps"].as_array().unwrap().last().unwrap();
    let expected_states = expected["result"]["states"].as_array().unwrap();
    assert_eq!(
        snapshot.states.len(),
        expected_states.len(),
        "snapshot keeps blocked and provider-error rows"
    );
    let mut ids = HashMap::new();
    for (actual, expected) in snapshot.states.iter().zip(expected_states) {
        assert_eq!(
            format_state(actual),
            expected_state(expected, actual, &mut ids)
        );
    }
    assert_eq!(snapshot.seq, expected["result"]["seq"].as_u64().unwrap());
    assert!(fixture.drain_events().is_empty());
    Ok(())
}

#[tokio::test]
async fn migrated_fixture_round_trips_attention_payload() -> Result<()> {
    let fixture = Fixture::open().await?;
    let seed = json!({"entry":"synthetic-control","payload":{"turn_lifecycle":{"generation":1}}});
    fixture.seed(&seed).await?;
    let row = fixture
        .client
        .query_one(SELECT_ROW, &[&"synthetic-control"])
        .await?
        .get::<_, Value>(0);
    assert_eq!(row["payload"], seed["payload"]);
    assert_eq!(row["updated_at"], wall_time(0).to_rfc3339());
    assert!(row["state"].is_null());
    Ok(())
}

#[tokio::test]
async fn concurrent_transition_and_snapshot_share_publication_order() -> Result<()> {
    let gate = Arc::new(PublicationGate::default());
    let fixture = Fixture::with_publication_gate(Some(Arc::clone(&gate))).await?;
    let first = fixture.store.transition(blocked(FIRST_ENTRY));
    tokio::pin!(first);
    tokio::select! {
        result = &mut first => panic!("first transition finished before the gate: {result:?}"),
        () = gate.entered.notified() => {}
    }

    let snapshot = fixture.store.snapshot();
    let second = fixture.store.transition(blocked(SECOND_ENTRY));
    tokio::pin!(snapshot, second);
    let reads_before_waiters = gate.clock_reads.load(Ordering::Relaxed);
    poll_fn(|cx| {
        assert!(snapshot.as_mut().poll(cx).is_pending());
        assert!(second.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    assert_eq!(
        gate.clock_reads.load(Ordering::Relaxed),
        reads_before_waiters,
        "both waiters must stop at the cursor before starting their transactions"
    );

    assert!(
        fixture
            .client
            .query_opt(SELECT_ROW, &[&FIRST_ENTRY])
            .await?
            .is_some()
    );
    assert!(
        fixture
            .client
            .query_opt(SELECT_ROW, &[&SECOND_ENTRY])
            .await?
            .is_none()
    );
    assert!(
        fixture.drain_events().is_empty(),
        "first publication is held"
    );

    gate.release.notify_one();
    let (first, snapshot, second) = tokio::try_join!(first, snapshot, second)?;
    let first_state = first.current.unwrap();
    let second_state = second.current.unwrap();
    assert!(first.applied && second.applied);
    assert_eq!(snapshot.seq, 1);
    assert_eq!(
        snapshot.states.as_slice(),
        std::slice::from_ref(&first_state)
    );

    let events = fixture.drain_events();
    assert_eq!(events.len(), 2);
    for (index, (published, state)) in events.iter().zip([&first_state, &second_state]).enumerate()
    {
        assert_eq!(published.event["epoch"], json!(snapshot.epoch));
        assert_eq!(published.event["seq"], index + 1);
        assert_eq!(published.event["entry_id"], state.entry_id);
        assert_eq!(published.committed.as_ref(), Some(&format_state(state)));
    }
    let final_snapshot = fixture.store.snapshot().await?;
    assert_eq!(final_snapshot.epoch, snapshot.epoch);
    assert_eq!(final_snapshot.seq, 2);
    assert_eq!(final_snapshot.states, [first_state, second_state]);
    Ok(())
}

#[tokio::test]
async fn caller_cancellation_keeps_committed_publication_order() -> Result<()> {
    let gate = Arc::new(PublicationGate::default());
    let fixture = Fixture::with_publication_gate(Some(Arc::clone(&gate))).await?;
    let mut cancelled_request = Box::pin(fixture.store.transition(blocked(FIRST_ENTRY)));
    tokio::select! {
        result = &mut cancelled_request => panic!("first transition finished before the gate: {result:?}"),
        () = gate.entered.notified() => {}
    }
    let committed = fixture
        .client
        .query_one(SELECT_ROW, &[&FIRST_ENTRY])
        .await?;
    drop(cancelled_request);

    let snapshot = fixture.store.snapshot();
    let second = fixture.store.transition(blocked(SECOND_ENTRY));
    tokio::pin!(snapshot, second);
    let reads_before_waiters = gate.clock_reads.load(Ordering::Relaxed);
    poll_fn(|cx| {
        assert!(snapshot.as_mut().poll(cx).is_pending());
        assert!(second.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    assert_eq!(
        gate.clock_reads.load(Ordering::Relaxed),
        reads_before_waiters,
        "caller cancellation must leave publication holding the cursor"
    );

    gate.release.notify_one();
    let (snapshot, second) = tokio::try_join!(snapshot, second)?;
    assert_eq!(snapshot.seq, 1);
    assert_eq!(snapshot.states.len(), 1);
    assert_eq!(
        format_state(&snapshot.states[0]),
        committed.get::<_, Value>(0)
    );
    assert!(second.applied);

    let events = fixture.drain_events();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].event["entry_id"], FIRST_ENTRY);
    assert_eq!(events[0].event["seq"], 1);
    assert_eq!(events[1].event["entry_id"], SECOND_ENTRY);
    assert_eq!(events[1].event["seq"], 2);
    assert!(
        events
            .iter()
            .all(|item| item.event["epoch"] == json!(snapshot.epoch))
    );
    Ok(())
}

fn metadata_case(document: &str, id: &str) -> Result<Value> {
    let corpus: Value = serde_json::from_str(document)?;
    corpus["cases"]
        .as_array()
        .context("recorded cases")?
        .iter()
        .find(|case| case["id"] == id)
        .cloned()
        .with_context(|| format!("recorded case {id}"))
}

fn format_metadata(chip: &AttentionMetadata) -> Value {
    json!({"text": chip.text, "expires_at": chip.expires_at})
}

#[tokio::test]
async fn metadata_vectors_match_python() -> Result<()> {
    let case = metadata_case(
        include_str!("../../../tests/contracts/turn_attention/cases/event.json"),
        "event_metadata_set_expire_and_clear",
    )?;
    let fixture = Fixture::open().await?;
    let entry = entry_id("session");
    let epoch = fixture.store.snapshot().await?.epoch;
    let steps = case["steps"].as_array().context("recorded operations")?;
    let expected_steps = case["expect"]["steps"]
        .as_array()
        .context("recorded outcomes")?;
    assert_eq!(steps.len(), expected_steps.len());
    for (step, expected) in steps.iter().zip(expected_steps) {
        match step["op"].as_str().context("recorded operation")? {
            "set_metadata" => {
                let result = fixture
                    .store
                    .set_metadata(&entry, &step["text"], &step["ttl_ms"])
                    .await?;
                assert_eq!(
                    format_metadata(&result),
                    expected["result"],
                    "recorded metadata set result"
                );
                assert_eq!(
                    fixture
                        .store
                        .get_metadata(&entry)
                        .await
                        .as_ref()
                        .map(format_metadata),
                    Some(expected["result"].clone())
                );
            }
            "clear_metadata" => {
                assert_eq!(
                    json!(fixture.store.clear_metadata(&entry).await?),
                    expected["result"],
                );
                assert!(fixture.store.get_metadata(&entry).await.is_none());
            }
            "snapshot" => {
                let snapshot = fixture.store.snapshot().await?;
                assert_eq!(snapshot.epoch, epoch);
                assert_eq!(snapshot.seq, expected["result"]["seq"].as_u64().unwrap());
                let expected_chip = &expected["result"]["metadata"]["session:@id-00@"];
                assert_eq!(
                    snapshot
                        .metadata
                        .get(&entry)
                        .map_or(Value::Null, format_metadata),
                    *expected_chip
                );
                assert_eq!(
                    fixture
                        .store
                        .get_metadata(&entry)
                        .await
                        .as_ref()
                        .map_or(Value::Null, format_metadata),
                    *expected_chip
                );
                assert!(snapshot.states.is_empty());
            }
            "advance_clock" => fixture.advance(step["seconds"].as_u64().unwrap()),
            op => panic!("unexpected recorded operation {op}"),
        }

        let events = fixture.drain_events();
        let calls = expected["calls"].as_array().map_or(&[][..], Vec::as_slice);
        assert_eq!(events.len(), calls.len(), "metadata publication count");
        for (published, call) in events.iter().zip(calls) {
            let mut expected_event = call["args"][0].clone();
            expected_event["entry_id"] = json!(entry);
            expected_event["epoch"] = json!(epoch);
            assert_eq!(event_payload(&published.event, None), expected_event);
            assert!(published.committed.is_none(), "metadata stays in memory");
        }
    }
    Ok(())
}

#[tokio::test]
async fn metadata_snapshot_matches_roster_expiry() -> Result<()> {
    let case = metadata_case(
        include_str!("../../../tests/contracts/turn_attention/cases/roster.json"),
        "roster_metadata_chips",
    )?;
    let fixture = Fixture::open().await?;
    let steps = case["steps"].as_array().context("recorded operations")?;
    let expected_steps = case["expect"]["steps"]
        .as_array()
        .context("recorded outcomes")?;
    assert_eq!(steps.len(), expected_steps.len());
    let mut entry_ids = HashMap::new();
    for (step, expected) in steps.iter().zip(expected_steps) {
        match step["op"].as_str().context("recorded operation")? {
            "seed_seat" | "seed_terminal" | "seed_run" => {}
            "seed_metadata" => {
                let entry = step["entry"].as_str().context("metadata entry")?;
                let (kind, _) = entry.split_once(':').context("roster entry kind")?;
                entry_ids.insert(kind, entry);
                fixture
                    .store
                    .set_metadata(entry, &step["text"], &step["ttl_ms"])
                    .await?;
            }
            "read_roster" => {
                let snapshot = fixture.store.snapshot().await?;
                let entries = expected["result"]["entries"]
                    .as_array()
                    .context("recorded roster entries")?;
                let expected_metadata: HashMap<_, _> = entries
                    .iter()
                    .filter_map(|entry| {
                        let (kind, _) = entry["entry_id"].as_str()?.split_once(':')?;
                        entry
                            .get("metadata")
                            .filter(|chip| !chip.is_null())
                            .map(|chip| (entry_ids[kind], chip.clone()))
                    })
                    .collect();
                let metadata: HashMap<_, _> = snapshot
                    .metadata
                    .iter()
                    .map(|(entry, chip)| (entry.as_str(), format_metadata(chip)))
                    .collect();
                assert_eq!(metadata, expected_metadata, "recorded roster metadata");
                assert_eq!(snapshot.seq, expected["result"]["seq"].as_u64().unwrap());
            }
            "advance_clock" => fixture.advance(step["seconds"].as_u64().unwrap()),
            op => panic!("unexpected recorded operation {op}"),
        }
    }
    assert_eq!(fixture.drain_events().len(), 2, "expiry must not publish");
    Ok(())
}

#[tokio::test]
async fn metadata_validation_is_strict_and_does_not_publish() -> Result<()> {
    let fixture = Fixture::open().await?;
    let entry = "synthetic-chip";
    let text = json!("synthetic status");
    let ttl = json!(1000);
    let invalid = [
        ("", text.clone(), ttl.clone(), "entry_id is required"),
        (
            entry,
            json!(false),
            ttl.clone(),
            "text must contain 1-120 characters",
        ),
        (
            entry,
            json!(""),
            ttl.clone(),
            "text must contain 1-120 characters",
        ),
        (
            entry,
            json!("é".repeat(121)),
            ttl.clone(),
            "text must contain 1-120 characters",
        ),
        (
            entry,
            json!("status\u{0085}"),
            ttl,
            "text must not contain control characters",
        ),
        (
            entry,
            text.clone(),
            json!(true),
            "ttl_ms must be an integer from 1 to 600000",
        ),
        (
            entry,
            text.clone(),
            json!(1.0),
            "ttl_ms must be an integer from 1 to 600000",
        ),
        (
            entry,
            text.clone(),
            json!(0),
            "ttl_ms must be an integer from 1 to 600000",
        ),
        (
            entry,
            text,
            json!(600_001),
            "ttl_ms must be an integer from 1 to 600000",
        ),
    ];
    for (entry, text, ttl, message) in &invalid {
        let error = fixture.store.set_metadata(entry, text, ttl).await.err();
        assert_eq!(
            error.as_ref().map(|error| error.message()),
            Some(*message),
            "metadata validation"
        );
    }
    assert!(fixture.store.clear_metadata("").await.is_err());
    assert_eq!(fixture.store.snapshot().await?.seq, 0);
    assert!(fixture.drain_events().is_empty());

    let boundary_text = "é".repeat(120);
    let chip = fixture
        .store
        .set_metadata(entry, &json!(boundary_text), &json!(1))
        .await?;
    assert_eq!(chip.text, boundary_text);
    assert_eq!(fixture.drain_events().len(), 1);
    fixture.advance(1);
    assert!(fixture.store.get_metadata(entry).await.is_none());
    assert!(!fixture.store.clear_metadata(entry).await?);
    assert_eq!(fixture.store.snapshot().await?.seq, 1);
    assert!(
        fixture.drain_events().is_empty(),
        "get expiry must not publish"
    );
    Ok(())
}

#[tokio::test]
async fn metadata_changes_take_cursor_seq() -> Result<()> {
    let fixture = Fixture::open().await?;
    let entry = "synthetic-shared-cursor";
    assert!(fixture.store.transition(blocked(entry)).await?.applied);
    fixture
        .store
        .set_metadata(entry, &json!("synthetic status"), &json!(5000))
        .await?;
    let snapshot = fixture.store.snapshot().await?;
    assert_eq!(
        snapshot.seq, 2,
        "durable attention and metadata share one cursor"
    );
    assert_eq!(snapshot.states.len(), 1);
    assert_eq!(snapshot.metadata.len(), 1);
    assert!(fixture.store.clear_metadata(entry).await?);
    assert!(!fixture.store.clear_metadata(entry).await?);
    let events = fixture.drain_events();
    assert_eq!(events.len(), 3);
    assert_eq!(events[0].event["state"], "blocked");
    assert_eq!(events[1].event["metadata"]["text"], "synthetic status");
    assert!(events[2].event["metadata"].is_null());
    for (index, event) in events.iter().enumerate() {
        assert_eq!(event.event["epoch"], json!(snapshot.epoch));
        assert_eq!(event.event["seq"], index + 1);
    }
    let final_snapshot = fixture.store.snapshot().await?;
    assert_eq!(final_snapshot.seq, 3);
    assert_eq!(final_snapshot.states, snapshot.states);
    assert!(final_snapshot.metadata.is_empty());
    Ok(())
}

#[tokio::test]
async fn attention_event_envelope_uses_run_identity_and_entry_fallback() -> Result<()> {
    let fixture = Fixture::open().await?;
    let epoch = fixture.store.snapshot().await?.epoch;
    for (seq, entry, run_id, session_id) in [
        (1, "run:fixture-run", Some(RUN), Some(SESSION)),
        (2, "session:fixture-session", None, Some(SESSION)),
    ] {
        let result = fixture
            .store
            .transition(AttentionTransition {
                run_id,
                session_id,
                ..blocked(entry)
            })
            .await?;
        let mut payload = format_state(&result.current.context("missing attention row")?);
        payload.as_object_mut().unwrap().remove("updated_at");
        payload["epoch"] = json!(epoch);
        payload["seq"] = json!(seq);
        let expected =
            expected_agent_event(payload, "attention_changed", run_id.unwrap_or(entry), 0);
        let frames = fixture.drain_events();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].event, expected, "transition envelope for {entry}");
    }
    Ok(())
}

#[tokio::test]
async fn attention_event_enriches_only_with_current_metadata_for_its_entry() -> Result<()> {
    let fixture = Fixture::open().await?;
    let entry = "session:fixture-session";
    fixture
        .store
        .set_metadata(entry, &json!("fixture chip"), &json!(2_000))
        .await?;
    fixture.drain_events();

    fixture.advance(1);
    fixture.store.transition(blocked(entry)).await?;
    let events = fixture.drain_events();
    assert_eq!(events.len(), 1);
    assert_eq!(
        events[0].event.get("metadata"),
        Some(&json!({"text": "fixture chip", "expires_at": wall_time(2).to_rfc3339()})),
        "an attention frame carries its entry's live metadata"
    );

    fixture.store.transition(blocked("session:other")).await?;
    fixture.advance(1);
    fixture
        .store
        .transition(AttentionTransition {
            fingerprint: Some("fixture-next-prompt"),
            ..blocked(entry)
        })
        .await?;
    let events = fixture.drain_events();
    assert_eq!(events.len(), 2, "expiry emits no independent event");
    assert!(events[0].event.get("metadata").is_none(), "different entry");
    assert!(events[1].event.get("metadata").is_none(), "expired chip");
    assert_eq!(events[1].event["seq"], 4);
    Ok(())
}

#[tokio::test]
async fn metadata_events_keep_the_entry_identity_and_explicit_clear() -> Result<()> {
    let fixture = Fixture::open().await?;
    let entry = "run:fixture-run";
    let epoch = fixture.store.snapshot().await?.epoch;
    fixture
        .store
        .set_metadata(entry, &json!("fixture chip"), &json!(5_000))
        .await?;
    fixture.advance(1);
    assert!(fixture.store.clear_metadata(entry).await?);

    let events = fixture.drain_events();
    assert_eq!(events.len(), 2);
    let chip = json!({"text": "fixture chip", "expires_at": wall_time(5).to_rfc3339()});
    for (index, metadata) in [chip, Value::Null].into_iter().enumerate() {
        let payload = json!({
            "entry_id": entry, "epoch": epoch, "seq": index + 1,
            "session_id": null, "metadata": metadata,
        });
        assert_eq!(
            events[index].event,
            expected_agent_event(payload, "attention_metadata_changed", entry, index as u64),
            "metadata event at sequence {}",
            index + 1
        );
    }
    Ok(())
}

#[tokio::test]
async fn episode_mutations_never_insert_missing_rows() -> Result<()> {
    let fixture = Fixture::open().await?;
    let entry = "session:missing";
    assert_eq!(
        fixture.store.mark_episode_seen(entry, "old-id").await?,
        AttentionEpisodeResult::Missing
    );
    assert_eq!(
        fixture
            .store
            .clear_episode(entry, "old-id", "old-fingerprint")
            .await?,
        AttentionEpisodeResult::Missing
    );
    assert!(
        fixture
            .client
            .query_opt(SELECT_ROW, &[&entry])
            .await?
            .is_none()
    );
    assert_eq!(fixture.store.snapshot().await?.seq, 0);
    assert!(fixture.drain_events().is_empty());
    Ok(())
}

#[tokio::test]
async fn episode_mutations_refuse_stale_identity_or_fingerprint() -> Result<()> {
    let fixture = Fixture::open().await?;
    let entry = "session:stale";
    let row = fixture
        .store
        .transition(blocked(entry))
        .await?
        .current
        .context("missing fixture")?;
    fixture.drain_events();
    let stale = AttentionEpisodeResult::Stale {
        attention_id: row.attention_id.clone(),
        fingerprint: row.fingerprint.clone(),
    };
    assert_eq!(
        fixture.store.mark_episode_seen(entry, "old-id").await?,
        stale
    );
    assert_eq!(
        fixture
            .store
            .clear_episode(entry, "old-id", "fixture-prompt")
            .await?,
        stale
    );
    assert_eq!(
        fixture
            .store
            .clear_episode(entry, &row.attention_id, "old-fingerprint")
            .await?,
        stale
    );
    let snapshot = fixture.store.snapshot().await?;
    assert_eq!(snapshot.states, [row]);
    assert_eq!(snapshot.seq, 1);
    assert!(fixture.drain_events().is_empty());
    Ok(())
}

#[tokio::test]
async fn episode_mutations_refuse_a_cleared_row_with_matching_identity() -> Result<()> {
    let fixture = Fixture::open().await?;
    let entry = "session:cleared";
    let row = fixture
        .store
        .transition(blocked(entry))
        .await?
        .current
        .context("missing fixture")?;
    assert!(
        fixture
            .store
            .transition(AttentionTransition {
                entry_id: entry,
                ..Default::default()
            })
            .await?
            .applied
    );
    fixture.drain_events();
    let stale = AttentionEpisodeResult::Stale {
        attention_id: row.attention_id.clone(),
        fingerprint: row.fingerprint.clone(),
    };
    assert_eq!(
        fixture
            .store
            .mark_episode_seen(entry, &row.attention_id)
            .await?,
        stale
    );
    assert_eq!(
        fixture
            .store
            .clear_episode(entry, &row.attention_id, "fixture-prompt")
            .await?,
        stale
    );
    let snapshot = fixture.store.snapshot().await?;
    assert!(snapshot.states.is_empty());
    assert_eq!(snapshot.seq, 2);
    assert!(fixture.drain_events().is_empty());
    Ok(())
}

#[tokio::test]
async fn matching_episode_seen_is_idempotent_and_preserves_current_payload() -> Result<()> {
    let fixture = Fixture::open().await?;
    let entry = "session:seen";
    let payload = json!({"excerpt": "fixture redraw", "turn_lifecycle": {"generation": 7}});
    let row = fixture
        .store
        .transition(AttentionTransition {
            payload: Some(&payload),
            ..blocked(entry)
        })
        .await?
        .current
        .context("missing fixture")?;
    fixture.drain_events();
    fixture.advance(1);
    assert_eq!(
        fixture
            .store
            .mark_episode_seen(entry, &row.attention_id)
            .await?,
        AttentionEpisodeResult::Applied
    );
    fixture.advance(1);
    assert_eq!(
        fixture
            .store
            .mark_episode_seen(entry, &row.attention_id)
            .await?,
        AttentionEpisodeResult::AlreadySeen
    );
    let snapshot = fixture.store.snapshot().await?;
    assert_eq!(snapshot.seq, 2);
    let seen = &snapshot.states[0];
    assert_eq!(seen.attention_id, row.attention_id);
    assert_eq!(seen.payload, payload);
    assert_eq!(seen.seen_at, Some(wall_time(1)));
    let frames = fixture.drain_events();
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].event["seen_at"], json!(wall_time(1).to_rfc3339()));
    assert_eq!(frames[0].committed.as_ref(), Some(&format_state(seen)));
    Ok(())
}

#[tokio::test]
async fn matching_episode_clear_emits_once_and_retains_lifecycle_and_fingerprint() -> Result<()> {
    let fixture = Fixture::open().await?;
    let entry = "session:clear";
    let payload = json!({"excerpt": "fixture prompt", "turn_lifecycle": {"generation": 7}});
    let row = fixture
        .store
        .transition(AttentionTransition {
            payload: Some(&payload),
            ..blocked(entry)
        })
        .await?
        .current
        .context("missing fixture")?;
    fixture.drain_events();
    assert_eq!(
        fixture
            .store
            .clear_episode(entry, &row.attention_id, "fixture-prompt")
            .await?,
        AttentionEpisodeResult::Applied
    );
    assert!(matches!(
        fixture
            .store
            .clear_episode(entry, &row.attention_id, "fixture-prompt")
            .await?,
        AttentionEpisodeResult::Stale { .. }
    ));
    let frames = fixture.drain_events();
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].event["seq"], 2);
    assert_eq!(frames[0].event.get("state"), Some(&Value::Null));
    assert_eq!(frames[0].event["fingerprint"], "fixture-prompt");
    let retained_payload = json!({"turn_lifecycle": {"generation": 7}});
    assert_eq!(frames[0].event["payload"], retained_payload);
    let committed = frames[0]
        .committed
        .as_ref()
        .context("cleared row must be committed")?;
    assert_eq!(committed["payload"], retained_payload);
    assert_eq!(committed["attention_id"], row.attention_id);
    Ok(())
}

#[tokio::test]
async fn waiting_episode_mutation_cannot_overwrite_a_concurrent_replacement() -> Result<()> {
    let fixture = Fixture::open().await?;
    let entry = "session:concurrent-episode";
    let row = fixture
        .store
        .transition(blocked(entry))
        .await?
        .current
        .context("missing fixture")?;
    fixture.drain_events();
    fixture.client.batch_execute("BEGIN").await?;
    let replacement = Uuid::new_v4().to_string();
    fixture.client.execute(
        "UPDATE attention_states SET attention_id = $2, fingerprint = 'replacement' WHERE entry_id = $1",
        &[&entry, &replacement],
    ).await?;

    let clear = fixture
        .store
        .clear_episode(entry, &row.attention_id, "fixture-prompt");
    tokio::pin!(clear);
    let blocked_by_fixture = async {
        loop {
            let blocked: bool = fixture.client.query_one(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE pg_backend_pid() = ANY(pg_blocking_pids(pid)))",
                &[],
            ).await?.get(0);
            if blocked {
                return Ok::<(), tokio_postgres::Error>(());
            }
        }
    };
    tokio::select! {
        result = &mut clear => panic!("clear returned before waiting on the row lock: {result:?}"),
        result = tokio::time::timeout(Duration::from_secs(5), blocked_by_fixture) => result??,
    }
    fixture.client.batch_execute("COMMIT").await?;
    assert_eq!(
        clear.await?,
        AttentionEpisodeResult::Stale {
            attention_id: replacement.clone(),
            fingerprint: Some("replacement".into())
        }
    );
    let snapshot = fixture.store.snapshot().await?;
    assert_eq!(snapshot.states[0].attention_id, replacement);
    assert_eq!(snapshot.states[0].state.as_deref(), Some("blocked"));
    assert_eq!(snapshot.seq, 1);
    assert!(fixture.drain_events().is_empty());
    Ok(())
}
