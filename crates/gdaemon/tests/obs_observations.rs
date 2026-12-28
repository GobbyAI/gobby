use chrono::{DateTime, TimeDelta, Utc};
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_obs::maintenance;
use gobby_obs::observations::{
    self, ObservationError, ObservationInput, ObservationRow, RedactedSample,
};
use serde_json::{Value, json};
use tokio_postgres::{Client, NoTls};

use crate::fixture_database::ready_database;
use crate::obs_periodic::lease_writer;

const SESSION: &str = "aaaaaaaa-0000-4000-8000-000000000111";
const SAMPLE_HASH: &str = "625a3c745152137176cf8f0758657880d1121f974b15808738c2c2bfc443d327";

#[test]
fn observation_store_matches_python() {
    let database = ready_database().expect("isolated migrated observation database");
    let now = DateTime::parse_from_rfc3339("2026-08-01T12:00:00Z")
        .expect("fixed clock")
        .with_timezone(&Utc);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("isolated runtime");
    runtime.block_on(async {
        let (client, connection) = tokio_postgres::connect(database.url(), NoTls)
            .await
            .expect("connect isolated database");
        let connection = tokio::spawn(connection);
        list_projection(&client, now).await;
        sample_contract();
        let pool = lease_writer(&client, database.url()).await;
        occurrence_contract(&pool, &client, now).await;
        retry_and_atomicity(&pool, &client, now).await;
        retention_grace(&pool, &client, now).await;
        assert_stored_samples_are_private(&client).await;
        drop(pool);
        drop(client);
        connection
            .await
            .expect("connection task")
            .expect("connection");
    });
    database.teardown().expect("drop observation database");
}

fn raw_sample() -> Value {
    json!({
        "MiXeD_input_TOKENS": "synthetic-observation-sentinel",
        "label": "é".repeat(241),
        "nested": {
            "passWord": "synthetic-nested-sentinel",
            "inner": {
                "secret": "synthetic-deep-sentinel",
                "below": {"cookie": "synthetic-below-sentinel"}
            },
            "x": [1, true, null]
        },
        "é": "x"
    })
}

fn observation(
    name: &str,
    source_ref: &str,
    session_id: Option<&str>,
    sample: &Value,
) -> ObservationInput {
    ObservationInput {
        session_id: session_id.map(str::to_owned),
        source: "fixture".to_owned(),
        kind: "block".to_owned(),
        name: name.to_owned(),
        server_name: String::new(),
        tool_type: String::new(),
        source_ref: source_ref.to_owned(),
        source_line: Some(42),
        sample: RedactedSample::from_json(sample.as_object().expect("sample object")),
    }
}

async fn count(client: &Client, sql: &str) -> i64 {
    client
        .query_one(sql, &[])
        .await
        .expect("fixture count")
        .get(0)
}

async fn list_projection(client: &Client, now: DateTime<Utc>) {
    client
        .execute(
            "INSERT INTO unmodeled_observations
            (source, kind, name, server_name, tool_type, count, first_seen_at, last_seen_at,
             example_session_id, sample_keys, sample_hash)
         VALUES ('seed', 'tool', 'second', '', '', 2, $1, $1, NULL, '[]', 'hash-2'),
                ('seed', 'tool', 'first', 'fixture-server', 'fixture-type', 4, $1, $1,
                 'aaaaaaaa-0000-4000-8000-000000000111', '[\"alpha\",\"beta\"]', 'hash-1'),
                ('seed', 'other', 'different-kind', '', '', 6, $1, $1, NULL, '[]', 'hash-3'),
                ('other', 'tool', 'different-source', '', '', 1, $1, $1, NULL, '[]', 'hash-4')",
            &[&now],
        )
        .await
        .expect("seed list rows");
    let rows = observations::list_observations(client, Some("seed"), Some("tool"), 50)
        .await
        .expect("list observations");
    assert_eq!(
        rows.len(),
        2,
        "list filters return exactly two seed/tool rows"
    );
    assert_eq!(
        rows[0],
        ObservationRow {
            source: "seed".into(),
            kind: "tool".into(),
            name: "first".into(),
            server_name: "fixture-server".into(),
            tool_type: "fixture-type".into(),
            count: 4,
            first_seen_at: now,
            last_seen_at: now,
            example_session_id: Some(SESSION.into()),
            sample_keys: vec!["alpha".into(), "beta".into()],
            sample_hash: "hash-1".into(),
        }
    );
    assert_eq!(rows[1].name, "second");
    assert_eq!(rows[1].example_session_id, None);
    assert_eq!(
        observations::list_observations(client, Some(""), None, 0)
            .await
            .expect("clamp low")
            .len(),
        1
    );
    client
        .execute(
            "INSERT INTO unmodeled_observations (source, kind, name, count, sample_hash)
             SELECT 'page', 'tool', 'row-' || n, 1, 'hash-page'
             FROM generate_series(1, 501) AS n",
            &[],
        )
        .await
        .expect("seed upper-bound rows");
    assert_eq!(
        observations::list_observations(client, Some("page"), None, 501)
            .await
            .expect("clamp high")
            .len(),
        500
    );
    assert_eq!(
        observations::COUNT_SEMANTICS,
        "retention-window distinct transcript occurrences; hourly last-seen display/sort precision with matching pruning grace"
    );
    client
        .execute("TRUNCATE unmodeled_observations", &[])
        .await
        .expect("clear list fixture");
}

fn sample_contract() {
    let raw = raw_sample();
    let sample = RedactedSample::from_json(raw.as_object().expect("sample object"));
    assert_eq!(
        sample.keys(),
        ["MiXeD_input_TOKENS", "label", "nested", "é"]
    );
    // Generated by the Python stable_sample_hash helper at 372b87a9.
    assert_eq!(sample.hash(), SAMPLE_HASH);
    assert_eq!(sample.redacted()["MiXeD_input_TOKENS"], "[redacted]");
    assert_eq!(sample.redacted()["nested"]["passWord"], "[redacted]");
    assert_eq!(sample.redacted()["nested"]["inner"]["secret"], "[redacted]");
    assert_eq!(sample.redacted()["nested"]["inner"]["below"], "<dict:1>");
    assert_eq!(
        sample.redacted()["label"],
        format!("{}...<truncated:241>", "é".repeat(240))
    );
    assert!(!sample.redacted().to_string().contains("synthetic-"));
    let mut changed = raw.clone();
    changed["MiXeD_input_TOKENS"] = json!("another-synthetic-value");
    assert_eq!(
        RedactedSample::from_json(changed.as_object().expect("object")).hash(),
        sample.hash()
    );
    changed["MiXeD_input_TOKENS"] = json!(1);
    assert_ne!(
        RedactedSample::from_json(changed.as_object().expect("object")).hash(),
        sample.hash()
    );

    let mut wide = serde_json::Map::new();
    wide.insert("é".repeat(121), json!(null));
    let one_key = RedactedSample::from_json(&wide);
    assert_eq!(one_key.keys(), ["é".repeat(120)]);
    for index in 0..55 {
        wide.insert(format!("key-{index:02}"), json!(null));
    }
    let wide = RedactedSample::from_json(&wide);
    assert_eq!(wide.keys().len(), 50);
    assert_eq!(wide.redacted()["..."], "36 more keys");
    let list = json!({"items": [0, 1, 2, 3, 4, 5, 6, 7, 8, 9]});
    let list = RedactedSample::from_json(list.as_object().expect("object"));
    assert_eq!(list.redacted()["items"].as_array().expect("list").len(), 9);
    assert_eq!(list.redacted()["items"][8], "... 2 more items");
}

async fn occurrence_contract(pool: &Pool, client: &Client, now: DateTime<Utc>) {
    let raw = raw_sample();
    let first = observation("occurrence", "ref-1", Some(SESSION), &raw);
    assert!(
        observations::record(pool, now, &first)
            .await
            .expect("record first occurrence")
    );
    assert_eq!(
        count(
            client,
            "SELECT count FROM unmodeled_observations WHERE name = 'occurrence'"
        )
        .await,
        1
    );
    assert_eq!(
        count(
            client,
            "SELECT count(*) FROM unmodeled_observation_events WHERE name = 'occurrence'"
        )
        .await,
        1
    );

    let mut repeat = observation("occurrence", "ref-1", Some(SESSION), &raw);
    repeat.source_line = Some(99);
    let boundary = now + TimeDelta::hours(1);
    for instant in [now + TimeDelta::seconds(1), boundary] {
        assert!(
            !observations::record(pool, instant, &repeat)
                .await
                .expect("dedup")
        );
        let row = observations::list_observations(client, Some("fixture"), Some("block"), 50)
            .await
            .expect("list");
        assert_eq!((row[0].count, row[0].last_seen_at), (1, now));
    }
    let refreshed = boundary + TimeDelta::seconds(1);
    assert!(
        !observations::record(pool, refreshed, &repeat)
            .await
            .expect("refresh duplicate")
    );
    let event = client.query_one("SELECT first_seen_at, last_seen_at, source_line FROM unmodeled_observation_events WHERE name = 'occurrence'", &[]).await.expect("event refreshed");
    assert_eq!(
        (
            event.get::<_, DateTime<Utc>>(0),
            event.get::<_, DateTime<Utc>>(1),
            event.get::<_, i32>(2)
        ),
        (now, refreshed, 42)
    );
    let rows = observations::list_observations(client, Some("fixture"), None, 50)
        .await
        .expect("list refreshed");
    assert_eq!(
        (rows[0].count, rows[0].first_seen_at, rows[0].last_seen_at),
        (1, now, refreshed)
    );

    let batch = [
        observation("occurrence", "ref-1", Some(SESSION), &raw),
        observation("occurrence", "ref-2", Some(SESSION), &raw),
        observation("occurrence", "ref-2", Some(SESSION), &raw),
        observation("occurrence", "ref-2", None, &raw),
        observation("occurrence", "ref-2", None, &raw),
        observation("missing", "", None, &raw),
    ];
    assert_eq!(
        observations::record_many(pool, refreshed, &batch)
            .await
            .expect("dedup mixed batch"),
        2
    );
    assert_eq!(
        observations::record_many(pool, refreshed, &batch)
            .await
            .expect("retry batch"),
        0
    );
    assert!(
        !observations::record(pool, refreshed, &batch[5])
            .await
            .expect("missing source ref")
    );
    assert_eq!(
        count(
            client,
            "SELECT count FROM unmodeled_observations WHERE name = 'occurrence'"
        )
        .await,
        3
    );
    assert_eq!(
        count(
            client,
            "SELECT count(*) FROM unmodeled_observation_events WHERE name = 'occurrence'"
        )
        .await,
        3
    );
    assert_eq!(
        count(
            client,
            "SELECT count(*) FROM unmodeled_observation_events WHERE name = 'missing'"
        )
        .await,
        0
    );
    assert_eq!(
        count(
            client,
            "SELECT count(*) FROM unmodeled_observations WHERE name = 'missing'"
        )
        .await,
        0
    );
    assert_eq!(count(client, "SELECT count(*) FROM unmodeled_observation_events WHERE name = 'occurrence' AND session_id IS NULL").await, 1);
    let changed_shape = json!({"different": 1});
    let different = observation("occurrence", "ref-2", None, &changed_shape);
    assert!(
        observations::record(pool, refreshed, &different)
            .await
            .expect("changed shape is novel")
    );
    assert_eq!(
        count(
            client,
            "SELECT count FROM unmodeled_observations WHERE name = 'occurrence'"
        )
        .await,
        4
    );

    let mut changed_value = raw.clone();
    changed_value["MiXeD_input_TOKENS"] = json!("another-synthetic-value");
    let same_shape = observation("occurrence", "ref-1", Some(SESSION), &changed_value);
    let batch_refresh = refreshed + TimeDelta::hours(1) + TimeDelta::seconds(1);
    assert_eq!(
        observations::record_many(pool, batch_refresh, &[same_shape])
            .await
            .expect("batch refresh keeps shape identity"),
        0
    );
    let rows = observations::list_observations(client, Some("fixture"), None, 50)
        .await
        .expect("list batch refresh");
    assert_eq!((rows[0].count, rows[0].last_seen_at), (4, batch_refresh));
    assert_eq!(rows[0].sample_keys, ["different"]);
    let mut separate = observation("occurrence", "ref-1", Some(SESSION), &raw);
    separate.server_name = "another-server".into();
    assert!(
        observations::record(pool, batch_refresh, &separate)
            .await
            .expect("separate aggregate key")
    );
    assert_eq!(
        count(
            client,
            "SELECT count(*) FROM unmodeled_observations WHERE name = 'occurrence'"
        )
        .await,
        2
    );
}

async fn retry_and_atomicity(pool: &Pool, client: &Client, now: DateTime<Utc>) {
    let raw = raw_sample();
    client.batch_execute("ALTER TABLE unmodeled_observations ADD CONSTRAINT reject_fixture CHECK (name <> 'reject-fixture')").await.expect("fault injection");
    let rejected = observation("reject-fixture", "one", None, &raw);
    assert!(matches!(
        observations::record(pool, now, &rejected).await,
        Err(ObservationError::Database(TransactionError::Server(_)))
    ));
    assert_eq!(
        count(
            client,
            "SELECT count(*) FROM unmodeled_observation_events WHERE name = 'reject-fixture'"
        )
        .await,
        0
    );
    let batch = [observation("batch-valid", "two", None, &raw), rejected];
    assert!(matches!(
        observations::record_many(pool, now, &batch).await,
        Err(ObservationError::Database(TransactionError::Server(_)))
    ));
    assert_eq!(count(client, "SELECT count(*) FROM unmodeled_observation_events WHERE name IN ('batch-valid', 'reject-fixture')").await, 0);
    assert_eq!(count(client, "SELECT count(*) FROM unmodeled_observations WHERE name IN ('batch-valid', 'reject-fixture')").await, 0);
    client
        .batch_execute("ALTER TABLE unmodeled_observations DROP CONSTRAINT reject_fixture")
        .await
        .expect("remove fault");
    assert_eq!(
        observations::record_many(pool, now, &batch)
            .await
            .expect("retry succeeds"),
        2
    );
    assert_eq!(
        observations::record_many(pool, now, &batch)
            .await
            .expect("retry dedup"),
        0
    );
    assert_eq!(count(client, "SELECT sum(count)::bigint FROM unmodeled_observations WHERE name IN ('batch-valid', 'reject-fixture')").await, 2);
}

async fn retention_grace(pool: &Pool, client: &Client, now: DateTime<Utc>) {
    let raw = raw_sample();
    let expired = now - TimeDelta::days(30) - TimeDelta::hours(1) - TimeDelta::seconds(1);
    let boundary = expired + TimeDelta::seconds(1);
    let first = observation("retention", "old", None, &raw);
    let second = observation("retention", "boundary", None, &raw);
    assert!(
        observations::record(pool, expired, &first)
            .await
            .expect("old occurrence")
    );
    assert!(
        observations::record(pool, boundary, &second)
            .await
            .expect("boundary occurrence")
    );
    assert_eq!(
        maintenance::cleanup_observations(pool, now, 30)
            .await
            .expect("prune with grace"),
        1
    );
    let row = client.query_one("SELECT count, first_seen_at, last_seen_at FROM unmodeled_observations WHERE name = 'retention'", &[]).await.expect("retained aggregate");
    assert_eq!(
        (
            row.get::<_, i64>(0),
            row.get::<_, DateTime<Utc>>(1),
            row.get::<_, DateTime<Utc>>(2)
        ),
        (1, boundary, boundary)
    );
    assert_eq!(
        count(
            client,
            "SELECT count(*) FROM unmodeled_observation_events WHERE name = 'retention'"
        )
        .await,
        1
    );
}

async fn assert_stored_samples_are_private(client: &Client) {
    // Row-to-JSON covers every column, including any added storage projection.
    let rows = client
        .query(
            "SELECT to_jsonb(event)::text FROM unmodeled_observation_events AS event
         UNION ALL SELECT to_jsonb(aggregate)::text FROM unmodeled_observations AS aggregate",
            &[],
        )
        .await
        .expect("read every persisted column");
    assert!(!rows.is_empty());
    for row in rows {
        let stored: String = row.get(0);
        assert!(
            !stored.contains("synthetic-"),
            "observation persisted a sentinel"
        );
    }
    let rows = client
        .query(
            "SELECT sample_keys, sample_hash FROM unmodeled_observation_events
         WHERE name = 'occurrence' AND source_ref = 'ref-1' AND server_name = ''",
            &[],
        )
        .await
        .expect("stored projection");
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].get::<_, Value>(0),
        json!(["MiXeD_input_TOKENS", "label", "nested", "é"])
    );
    assert_eq!(rows[0].get::<_, String>(1), SAMPLE_HASH);
}
