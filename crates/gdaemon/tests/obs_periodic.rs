use std::fs;
#[cfg(unix)]
use std::path::Path;
use std::time::Duration;

use chrono::{DateTime, Utc};
use gobby_core::postgres_pool::{Pool, PoolSettings, TransactionError};
use gobby_core::write_fence::WriteFence;
use gobby_obs::maintenance::{self, IterationError, SnapshotOutcome};
use gobby_obs::observations::{self, ObservationError, ObservationInput, RedactedSample};
#[cfg(unix)]
use gobby_obs::resources::ProcessUsage;
use gobby_obs::resources::{self, ResourcePolicy, RuntimeOutput};
use serde_json::{Value, json};
use tokio_postgres::{Client, NoTls};

use crate::fixture_database::ready_database;

#[path = "obs_periodic/binding.rs"]
mod binding;

fn writer(url: &str) -> Pool {
    Pool::build(
        url,
        PoolSettings {
            max_size: 3,
            application_name: "gobby-gdaemon-obs-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )
    .expect("OBS pool")
    .with_fence(WriteFence::new("obs-fence", 1))
}

/// Seeds the lease at epoch 1 and returns a pool armed as its owner.
pub(crate) async fn lease_writer(client: &Client, url: &str) -> Pool {
    execute(
        client,
        "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
         VALUES ('obs-fence', 1, 'fixture')",
    )
    .await;
    writer(url)
}

#[tokio::test]
async fn obs_writes_refuse_stale_epoch() {
    let (before, after) = refused_writes(Loss::Stale).await;
    assert_eq!(after, before, "a stale epoch changes no stored row");
}

#[tokio::test]
async fn obs_writes_refuse_old_capture_after_rebind() {
    let (before, after) = refused_writes(Loss::Rebound).await;
    assert_eq!(after, before, "a replaced capture changes no stored row");
}

#[tokio::test]
async fn obs_writes_refuse_revoked_lease() {
    let (before, after) = refused_writes(Loss::Revoked).await;
    assert_eq!(after, before, "a revoked lease changes no stored row");
}

#[tokio::test]
async fn obs_writes_refuse_another_pools_capture() {
    let (before, after) = refused_writes(Loss::Foreign).await;
    assert_eq!(after, before, "a foreign capture changes no stored row");
}

enum Loss {
    Stale,
    Rebound,
    Revoked,
    /// The pool stays the live owner, but the caller's capture belongs to another pool.
    Foreign,
}

async fn refused_writes(loss: Loss) -> (Vec<String>, Vec<String>) {
    let database = ready_database().expect("isolated OBS fence fixture");
    let pool = writer(database.url());
    let (client, connection) = tokio_postgres::connect(database.url(), NoTls)
        .await
        .expect("connect fixture");
    let connection = tokio::spawn(connection);
    let now = DateTime::parse_from_rfc3339("2026-08-01T12:00:00Z")
        .expect("fixed clock")
        .with_timezone(&Utc);
    execute(&client, r#"
        INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
        VALUES ('obs-fence', 1, 'fixture');
        INSERT INTO projects (id, name) VALUES ('00000000-0000-4000-8000-000000000101', 'obs');
        INSERT INTO tool_metrics (id, project_id, server_name, tool_name, call_count,
                                  success_count, failure_count, total_latency_ms, last_called_at)
        VALUES ('00000000-0000-4000-8000-000000000001', '00000000-0000-4000-8000-000000000101',
                'fixture', 'expired', 1, 1, 0, 1, '2026-01-01');
        INSERT INTO metrics_events (event_type, name, created_at)
        VALUES ('rule', 'expired', '2026-01-01');
        INSERT INTO spans (span_id, trace_id, name, start_time_ns, created_at)
        VALUES ('expired', 'fixture', 'first', 1, '2026-01-01');
        INSERT INTO metric_snapshots (timestamp, metrics_json) VALUES ('2026-01-01', '{}');
        INSERT INTO unmodeled_observation_events
            (id, source, kind, name, source_ref, first_seen_at, last_seen_at, sample_keys, sample_hash)
        VALUES ('00000000-0000-4000-8000-000000000201', 'fixture', 'tool', 'expired', '1',
                '2026-01-01', '2026-01-01', '[]', 'old');
        INSERT INTO unmodeled_observations (source, kind, name, count, sample_hash)
        VALUES ('fixture', 'tool', 'expired', 1, 'old');
    "#).await;
    let before = stored_rows(&client).await;
    let original = if matches!(loss, Loss::Foreign) {
        writer(database.url()).capture_fence()
    } else if matches!(loss, Loss::Revoked) {
        pool.revoke_fence();
        pool.capture_fence()
    } else {
        let original = pool.capture_fence();
        execute(
            &client,
            "UPDATE deployment_runtime SET fencing_epoch = 2 WHERE deployment_token = 'obs-fence'",
        )
        .await;
        if matches!(loss, Loss::Rebound) {
            pool.rebind_fence(WriteFence::new("obs-fence", 2));
        }
        original
    };
    let refused = original.scope(attempt_writes(&pool, now)).await;
    let refused_effects = write_effects(&client).await;
    let after = stored_rows(&client).await;
    // The current owner's binding admits the same seven writes on the same rows, with its own
    // capture in force or with none.
    let owned = if matches!(loss, Loss::Foreign) {
        pool.capture_fence().scope(attempt_writes(&pool, now)).await
    } else {
        pool.rebind_fence(WriteFence::new(
            "obs-fence",
            if matches!(loss, Loss::Revoked) { 1 } else { 2 },
        ));
        attempt_writes(&pool, now).await
    };
    let owned_effects = write_effects(&client).await;
    drop(pool);
    drop(client);
    connection
        .await
        .expect("connection task")
        .expect("connection");
    database.teardown().expect("drop OBS run database");
    let Writes {
        cleanup: Err(IterationError::Database(cleanup)),
        archive: Err(IterationError::Database(archive)),
        spans: Err(IterationError::Database(spans)),
        prune: Err(IterationError::Database(prune)),
        snapshot:
            SnapshotOutcome {
                save: Err(save),
                trim: Err(IterationError::Database(trim)),
            },
        single: Err(ObservationError::Database(single)),
        batch: Err(ObservationError::Database(batch)),
    } = &refused
    else {
        panic!("every write is refused: {refused:?}");
    };
    for error in [cleanup, archive, spans, prune, save, trim, single, batch] {
        assert!(
            match loss {
                Loss::Foreign => matches!(error, TransactionError::Unfenced),
                _ => matches!(error, TransactionError::Stale(_)),
            },
            "{refused:?}"
        );
    }
    assert_eq!(refused_effects, [1, 0, 1, 0, 1, 1, 0, 1, 1, 0, 0, 0, 0]);
    assert!(
        matches!(
            owned,
            Writes {
                cleanup: Ok(1),
                archive: Ok(1),
                spans: Ok(1),
                prune: Ok(1),
                snapshot: SnapshotOutcome {
                    save: Ok(()),
                    trim: Ok(1),
                },
                single: Ok(true),
                batch: Ok(2),
            }
        ),
        "{owned:?}"
    );
    assert_eq!(owned_effects, [0, 1, 0, 1, 0, 0, 1, 0, 0, 1, 1, 2, 2]);
    (before, after)
}

#[derive(Debug)]
struct Writes {
    cleanup: Result<u64, IterationError>,
    archive: Result<u64, IterationError>,
    spans: Result<u64, IterationError>,
    prune: Result<u64, IterationError>,
    snapshot: SnapshotOutcome,
    single: Result<bool, ObservationError>,
    batch: Result<u64, ObservationError>,
}

async fn attempt_writes(pool: &Pool, now: DateTime<Utc>) -> Writes {
    let input = |name: &str, source_ref: &str| ObservationInput {
        session_id: None,
        source: "fixture".into(),
        kind: "tool".into(),
        name: name.into(),
        server_name: String::new(),
        tool_type: String::new(),
        source_ref: source_ref.into(),
        source_line: None,
        sample: RedactedSample::from_json(&Default::default()),
    };
    Writes {
        cleanup: maintenance::cleanup_tool_metrics(pool, now, 7).await,
        archive: maintenance::archive_tool_events(pool, now, 30).await,
        spans: maintenance::cleanup_spans(pool, now, 7).await,
        prune: maintenance::cleanup_observations(pool, now, 30).await,
        snapshot: maintenance::snapshot_metrics(pool, now, 24, &json!({"new": true})).await,
        single: observations::record(pool, now, &input("single", "1")).await,
        batch: observations::record_many(pool, now, &[input("batch", "1"), input("batch", "2")])
            .await,
    }
}

/// Every row of the tables the seven writes touch.
async fn stored_rows(client: &Client) -> Vec<String> {
    client
        .query(
            "SELECT 'tool_metrics' || to_jsonb(t)::text AS stored FROM tool_metrics t
             UNION ALL SELECT 'tool_metrics_daily' || to_jsonb(t)::text FROM tool_metrics_daily t
             UNION ALL SELECT 'metrics_events' || to_jsonb(t)::text FROM metrics_events t
             UNION ALL SELECT 'metrics_events_archive' || to_jsonb(t)::text FROM metrics_events_archive t
             UNION ALL SELECT 'spans' || to_jsonb(t)::text FROM spans t
             UNION ALL SELECT 'metric_snapshots' || to_jsonb(t)::text FROM metric_snapshots t
             UNION ALL SELECT 'events' || to_jsonb(t)::text FROM unmodeled_observation_events t
             UNION ALL SELECT 'aggregates' || to_jsonb(t)::text FROM unmodeled_observations t
             ORDER BY stored",
            &[],
        )
        .await
        .expect("read stored rows")
        .iter()
        .map(|row| row.get(0))
        .collect()
}

/// Row counts that show each write's own effect, and the new aggregates' own counts.
async fn write_effects(client: &Client) -> Vec<i64> {
    let effects = client
        .query_one(
            "SELECT (SELECT count(*) FROM tool_metrics WHERE tool_name = 'expired'),
                (SELECT count(*) FROM tool_metrics_daily WHERE tool_name = 'expired'),
                (SELECT count(*) FROM metrics_events WHERE name = 'expired'),
                (SELECT count(*) FROM metrics_events_archive WHERE name = 'expired'),
                (SELECT count(*) FROM spans WHERE span_id = 'expired'),
                (SELECT count(*) FROM metric_snapshots WHERE timestamp = '2026-01-01'),
                (SELECT count(*) FROM metric_snapshots WHERE metrics_json ? 'new'),
                (SELECT count(*) FROM unmodeled_observation_events WHERE name = 'expired'),
                (SELECT count(*) FROM unmodeled_observations WHERE name = 'expired'),
                (SELECT count(*) FROM unmodeled_observation_events WHERE name = 'single'),
                (SELECT coalesce(sum(count), 0)::bigint FROM unmodeled_observations
                 WHERE name = 'single'),
                (SELECT count(*) FROM unmodeled_observation_events WHERE name = 'batch'),
                (SELECT coalesce(sum(count), 0)::bigint FROM unmodeled_observations
                 WHERE name = 'batch')",
            &[],
        )
        .await
        .expect("read effects");
    (0..effects.len()).map(|i| effects.get(i)).collect()
}

#[tokio::test]
async fn obs_snapshot_takeover_between_save_and_trim() {
    let (saved, expired) = snapshot_takeover(true).await;
    assert_eq!((saved, expired), (1, 1), "takeover preserves both rows");
}

#[tokio::test]
async fn obs_snapshot_takeover_without_a_caller_capture() {
    let (saved, expired) = snapshot_takeover(false).await;
    assert_eq!((saved, expired), (1, 1), "takeover preserves both rows");
}

async fn snapshot_takeover(caller_capture: bool) -> (i64, i64) {
    let database = ready_database().expect("isolated OBS snapshot fixture");
    let pool = writer(database.url());
    let (client, connection) = tokio_postgres::connect(database.url(), NoTls)
        .await
        .expect("fixture control");
    let connection = tokio::spawn(connection);
    execute(
        &client,
        "
        INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
        VALUES ('obs-fence', 1, 'fixture');
        INSERT INTO metric_snapshots (timestamp, metrics_json) VALUES ('2026-01-01', '{}');
    ",
    )
    .await;
    // Its own batch: a BEGIN beside the rows above would keep them uncommitted.
    execute(
        &client,
        "BEGIN; LOCK TABLE metric_snapshots IN ACCESS EXCLUSIVE MODE",
    )
    .await;
    let now = DateTime::parse_from_rfc3339("2026-08-01T12:00:00Z")
        .expect("fixed clock")
        .with_timezone(&Utc);
    let mut takeover = pool.get().await.expect("takeover checkout");
    let pid: i32 = takeover
        .query_one("SELECT pg_backend_pid()", &[])
        .await
        .expect("takeover pid")
        .get(0);
    let key = WriteFence::new("obs-fence", 1).key();
    let payload = json!({"saved": true});
    let snapshot = maintenance::snapshot_metrics(&pool, now, 24, &payload);
    let save = async {
        if caller_capture {
            pool.capture_fence().scope(snapshot).await
        } else {
            snapshot.await
        }
    };
    // Queue the exclusive lease lock behind the blocked save. The trim queues
    // behind the takeover, then checks the original epoch.
    let change_owner = async {
        while count(
            &client,
            "SELECT count(*) FROM pg_locks
             WHERE relation = 'metric_snapshots'::regclass AND NOT granted
               AND database = (SELECT oid FROM pg_database WHERE datname = current_database())",
        )
        .await
            == 0
        {
            tokio::task::yield_now().await;
        }
        let transaction = takeover.transaction().await.expect("start takeover");
        let change = async {
            transaction
                .query_one("SELECT pg_advisory_xact_lock($1)", &[&key])
                .await
                .expect("exclusive lease");
            let advanced = transaction.execute(
                "UPDATE deployment_runtime SET fencing_epoch = 2 WHERE deployment_token = 'obs-fence'",
                &[],
            ).await.expect("advance lease");
            assert_eq!(advanced, 1, "the takeover advances the committed lease");
            transaction.commit().await.expect("commit takeover");
            pool.rebind_fence(WriteFence::new("obs-fence", 2));
        };
        let release = async {
            // The save holds the shared lease lock, so the takeover has to wait for it.
            while !client
                .query_one(
                    "SELECT EXISTS (
                    SELECT 1 FROM pg_locks WHERE pid = $1 AND locktype = 'advisory' AND NOT granted
                 )",
                    &[&pid],
                )
                .await
                .expect("takeover queued")
                .get::<_, bool>(0)
            {
                tokio::task::yield_now().await;
            }
            execute(&client, "COMMIT").await;
        };
        tokio::join!(change, release);
    };
    let (outcome, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(save, change_owner)
    })
    .await
    .expect("bounded takeover");
    let saved = count(
        &client,
        "SELECT count(*) FROM metric_snapshots WHERE metrics_json ? 'saved'",
    )
    .await;
    let expired = count(
        &client,
        "SELECT count(*) FROM metric_snapshots WHERE timestamp = '2026-01-01'",
    )
    .await;
    let current = maintenance::snapshot_metrics(&pool, now, 24, &json!({"current": true})).await;
    drop(takeover);
    drop(pool);
    drop(client);
    connection
        .await
        .expect("connection task")
        .expect("connection");
    database.teardown().expect("drop OBS run database");
    assert!(
        matches!(
            outcome,
            SnapshotOutcome {
                save: Ok(()),
                trim: Err(IterationError::Database(TransactionError::Stale(_))),
            }
        ),
        "{outcome:?}"
    );
    assert!(current.save.is_ok());
    assert_eq!(current.trim.expect("new owner can trim"), 1);
    (saved, expired)
}

#[test]
fn obs_periodic_iterations_preserve_effects() {
    let database = ready_database().expect("OBS maintenance needs the isolated hub");
    let clock = DateTime::parse_from_rfc3339("2026-08-01T12:00:00Z")
        .expect("fixed clock")
        .with_timezone(&Utc);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("isolated test runtime");
    let snapshots_after_trim_error = runtime.block_on(async {
        let (client, connection) = tokio_postgres::connect(database.url(), NoTls)
            .await
            .expect("connect to migrated OBS fixture");
        let connection = tokio::spawn(connection);
        let pool = lease_writer(&client, database.url()).await;
        tool_cleanup(&pool, &client, clock).await;
        tool_archive(&pool, &client, clock).await;
        span_cleanup(&pool, &client, clock).await;
        observation_cleanup(&pool, &client, clock).await;
        let snapshots_after_trim_error = snapshot_iteration(&pool, &client, clock).await;
        drop(pool);
        drop(client);
        connection
            .await
            .expect("connection task")
            .expect("connection");
        snapshots_after_trim_error
    });
    database.teardown().expect("drop OBS run database");
    assert_eq!(snapshots_after_trim_error, 1, "save survives a trim error");
    resource_iteration();
    cadence_and_defaults();
}

async fn execute(client: &Client, sql: &str) {
    client.batch_execute(sql).await.expect("OBS fixture SQL");
}

async fn count(client: &Client, sql: &str) -> i64 {
    client
        .query_one(sql, &[])
        .await
        .expect("fixture count")
        .get(0)
}

async fn tool_cleanup(pool: &Pool, client: &Client, clock: DateTime<Utc>) {
    execute(client, r"
        INSERT INTO projects (id, name) VALUES ('00000000-0000-4000-8000-000000000101', 'obs-fixture');
        INSERT INTO tool_metrics (id, project_id, server_name, tool_name, call_count,
                                  success_count, failure_count, total_latency_ms, last_called_at)
        VALUES ('00000000-0000-4000-8000-000000000001', '00000000-0000-4000-8000-000000000101',
                'fixture', 'expired', 3, 2, 1, 66, '2026-07-25T11:59:59Z'),
               ('00000000-0000-4000-8000-000000000002', '00000000-0000-4000-8000-000000000101',
                'fixture', 'boundary', 1, 1, 0, 10, '2026-07-25T12:00:00Z');
        INSERT INTO tool_metrics_daily (project_id, server_name, tool_name, date, call_count,
                                        success_count, failure_count, total_latency_ms, avg_latency_ms)
        VALUES ('00000000-0000-4000-8000-000000000101', 'fixture', 'expired', '2026-07-25', 1, 1, 0, 14, 14);
    ").await;
    assert_eq!(
        maintenance::cleanup_tool_metrics(pool, clock, 7)
            .await
            .expect("tool cleanup"),
        1,
        "tool cleanup deletes exactly the expired source row"
    );
    let row = client
        .query_one(
            "SELECT call_count, success_count, failure_count, total_latency_ms, avg_latency_ms
         FROM tool_metrics_daily WHERE tool_name = 'expired' AND date = '2026-07-25'",
            &[],
        )
        .await
        .expect("daily rollup");
    let actual: (i32, i32, i32, f32, f32) =
        (row.get(0), row.get(1), row.get(2), row.get(3), row.get(4));
    assert_eq!(actual, (4, 3, 1, 80.0, 20.0));
    assert_eq!(
        count(
            client,
            "SELECT count(*) FROM tool_metrics WHERE tool_name = 'boundary'"
        )
        .await,
        1
    );
    assert!(matches!(
        maintenance::cleanup_tool_metrics(pool, clock, 0).await,
        Err(IterationError::InvalidToolRetention)
    ));

    execute(
        client,
        r"
        ALTER TABLE tool_metrics_daily ADD CHECK (tool_name <> 'reject-rollup');
        INSERT INTO tool_metrics (id, project_id, server_name, tool_name, last_called_at)
        VALUES ('00000000-0000-4000-8000-000000000003', '00000000-0000-4000-8000-000000000101',
                'fixture', 'reject-rollup', '2026-07-01T00:00:00Z');
    ",
    )
    .await;
    assert!(matches!(
        maintenance::cleanup_tool_metrics(pool, clock, 7).await,
        Err(IterationError::Database(TransactionError::Server(_)))
    ));
    assert_eq!(
        count(
            client,
            "SELECT count(*) FROM tool_metrics WHERE tool_name = 'reject-rollup'"
        )
        .await,
        1
    );
}

async fn tool_archive(pool: &Pool, client: &Client, clock: DateTime<Utc>) {
    execute(client, r"
        INSERT INTO metrics_events_archive (event_type, server_name, name, call_count,
                                            success_count, total_latency_ms, allow_count)
        VALUES ('rule', '', 'expired', 1, 1, 2, 1);
        INSERT INTO metrics_events (event_type, server_name, name, success, latency_ms, result, created_at)
        VALUES ('rule', NULL, 'expired', true, 5, 'allow', '2026-07-02T11:59:58Z'),
               ('rule', '', 'expired', false, NULL, 'block', '2026-07-02T11:59:59Z'),
               ('rule', NULL, 'boundary', true, 1, 'allow', '2026-07-02T12:00:00Z');
    ").await;
    assert_eq!(
        maintenance::archive_tool_events(pool, clock, 30)
            .await
            .expect("archive"),
        2
    );
    let row = client.query_one(
        "SELECT call_count, success_count, failure_count, total_latency_ms, block_count, allow_count
         FROM metrics_events_archive WHERE name = 'expired' AND project_id IS NULL AND server_name = ''", &[],
    ).await.expect("event rollup");
    let actual: (i32, i32, i32, f32, i32, i32) = (
        row.get(0),
        row.get(1),
        row.get(2),
        row.get(3),
        row.get(4),
        row.get(5),
    );
    assert_eq!(actual, (3, 2, 1, 7.0, 1, 2));
    assert_eq!(
        count(
            client,
            "SELECT count(*) FROM metrics_events WHERE name = 'boundary'"
        )
        .await,
        1
    );

    execute(
        client,
        r"
        ALTER TABLE metrics_events_archive ADD CHECK (name <> 'reject-archive');
        INSERT INTO metrics_events (event_type, name, created_at)
        VALUES ('rule', 'reject-archive', '2026-07-01T00:00:00Z');
    ",
    )
    .await;
    assert!(matches!(
        maintenance::archive_tool_events(pool, clock, 30).await,
        Err(IterationError::Database(TransactionError::Server(_)))
    ));
    assert_eq!(
        count(
            client,
            "SELECT count(*) FROM metrics_events WHERE name = 'reject-archive'"
        )
        .await,
        1
    );
}

async fn span_cleanup(pool: &Pool, client: &Client, clock: DateTime<Utc>) {
    execute(
        client,
        r"
        INSERT INTO spans (span_id, trace_id, name, start_time_ns, created_at)
        VALUES ('expired', 'fixture', 'first', 1, '2026-07-25T11:59:59Z'),
               ('boundary', 'fixture', 'second', 2, '2026-07-25T12:00:00Z'),
               ('undated', 'fixture', 'third', 3, NULL);
    ",
    )
    .await;
    assert_eq!(
        maintenance::cleanup_spans(pool, clock, 7)
            .await
            .expect("span trim"),
        1
    );
    assert_eq!(
        count(
            client,
            "SELECT count(*) FROM spans WHERE span_id IN ('boundary', 'undated')"
        )
        .await,
        2
    );
    assert_eq!(
        count(
            client,
            "SELECT count(*) FROM spans WHERE span_id = 'expired'"
        )
        .await,
        0
    );
}

async fn observation_cleanup(pool: &Pool, client: &Client, clock: DateTime<Utc>) {
    execute(client, r#"
        INSERT INTO unmodeled_observation_events
            (id, source, kind, name, source_ref, first_seen_at, last_seen_at, sample_keys, sample_hash)
        VALUES ('00000000-0000-4000-8000-000000000201', 'fixture', 'tool', 'mixed', '1',
                '2026-07-01T00:00:00Z', '2026-07-02T10:59:59Z', '["old"]', 'old'),
               ('00000000-0000-4000-8000-000000000202', 'fixture', 'tool', 'mixed', '2',
                '2026-07-02T00:00:00Z', '2026-07-02T11:00:00Z', '["grace"]', 'grace'),
               ('00000000-0000-4000-8000-000000000203', 'fixture', 'tool', 'mixed', '3',
                '2026-07-03T00:00:00Z', '2026-07-04T00:00:00Z', '["recent"]', 'recent'),
               ('00000000-0000-4000-8000-000000000204', 'fixture', 'tool', 'gone', '4',
                '2026-07-01T00:00:00Z', '2026-07-01T00:00:00Z', '[]', 'gone');
        INSERT INTO unmodeled_observations (source, kind, name, count, sample_hash)
        VALUES ('fixture', 'tool', 'mixed', 3, 'stale'), ('fixture', 'tool', 'gone', 1, 'gone'),
               ('fixture', 'tool', 'unrelated', 99, 'unchanged');
    "#).await;
    assert_eq!(
        maintenance::cleanup_observations(pool, clock, 30)
            .await
            .expect("prune occurrences"),
        2
    );
    assert_eq!(
        count(
            client,
            "SELECT count(*) FROM unmodeled_observation_events WHERE name = 'mixed'"
        )
        .await,
        2
    );
    assert_eq!(
        count(
            client,
            "SELECT count(*) FROM unmodeled_observations WHERE name = 'gone'"
        )
        .await,
        0
    );
    let row = client
        .query_one(
            "SELECT count, first_seen_at = '2026-07-02T00:00:00Z' AS first_ok,
                last_seen_at = '2026-07-04T00:00:00Z' AS last_ok, sample_keys, sample_hash
         FROM unmodeled_observations WHERE name = 'mixed'",
            &[],
        )
        .await
        .expect("recomputed occurrence aggregate");
    let actual: (i64, bool, bool, Value, &str) =
        (row.get(0), row.get(1), row.get(2), row.get(3), row.get(4));
    assert_eq!(actual, (2, true, true, json!(["recent"]), "recent"));
    assert_eq!(
        count(
            client,
            "SELECT count FROM unmodeled_observations WHERE name = 'unrelated'"
        )
        .await,
        99
    );

    execute(client, r"
        ALTER TABLE unmodeled_observations ADD CHECK (count <> 1);
        INSERT INTO unmodeled_observation_events (id, source, kind, name, source_ref, last_seen_at, sample_hash)
        VALUES ('00000000-0000-4000-8000-000000000205', 'fixture', 'tool', 'reject-prune', '5',
                '2026-07-31T10:59:59Z', 'expired'),
               ('00000000-0000-4000-8000-000000000206', 'fixture', 'tool', 'reject-prune', '6',
                '2026-07-31T11:00:00Z', 'grace');
        INSERT INTO unmodeled_observations (source, kind, name, count, sample_hash)
        VALUES ('fixture', 'tool', 'reject-prune', 2, 'stale');
    ").await;
    assert!(matches!(
        maintenance::cleanup_observations(pool, clock, 0).await,
        Err(IterationError::Database(TransactionError::Server(_)))
    ));
    assert_eq!(
        count(
            client,
            "SELECT count(*) FROM unmodeled_observation_events WHERE name = 'reject-prune'"
        )
        .await,
        2
    );
    assert_eq!(
        count(
            client,
            "SELECT count FROM unmodeled_observations WHERE name = 'reject-prune'"
        )
        .await,
        2
    );
}

async fn snapshot_iteration(pool: &Pool, client: &Client, clock: DateTime<Utc>) -> i64 {
    execute(client, r#"
        INSERT INTO metric_snapshots (timestamp, metrics_json)
        SELECT '2026-07-31T11:00:00Z'::timestamptz + n * INTERVAL '1 second', '{}'::jsonb
        FROM generate_series(1, 1001) AS n;
        INSERT INTO metric_snapshots (timestamp, metrics_json) VALUES ('2026-07-31T12:00:00Z', '{"boundary":true}');
        CREATE TABLE obs_snapshot_effects (seq bigint GENERATED ALWAYS AS IDENTITY, effect text);
        CREATE FUNCTION obs_snapshot_effect() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN
            IF TG_OP = 'DELETE' AND to_regclass('obs_reject_trim') IS NOT NULL THEN
                RAISE EXCEPTION 'fixture rejects trim';
            END IF;
            INSERT INTO obs_snapshot_effects (effect) VALUES (TG_OP);
            RETURN NULL;
        END;
        $$;
        CREATE TRIGGER obs_snapshot_history AFTER INSERT OR DELETE ON metric_snapshots
        FOR EACH STATEMENT EXECUTE FUNCTION obs_snapshot_effect();
        ALTER TABLE metric_snapshots ADD CHECK (NOT (metrics_json ? 'reject_save'));
    "#).await;
    let payload = json!({"counter": 12, "nested": ["fixture"]});
    let outcome = maintenance::snapshot_metrics(pool, clock, 24, &payload).await;
    outcome.save.expect("save snapshot");
    assert_eq!(outcome.trim.expect("trim snapshots"), 1_000);
    let row = client
        .query_one(
            "SELECT metrics_json, timestamp = '2026-08-01T12:00:00Z' AS fixed_clock
         FROM metric_snapshots WHERE metrics_json ? 'counter'",
            &[],
        )
        .await
        .expect("stored snapshot");
    assert_eq!(
        (row.get::<_, Value>(0), row.get::<_, bool>(1)),
        (payload, true)
    );
    assert_eq!(
        count(
            client,
            "SELECT count(*) FROM metric_snapshots WHERE timestamp = '2026-07-31T11:16:41Z'"
        )
        .await,
        1
    );
    let effects: Vec<String> = client
        .query("SELECT effect FROM obs_snapshot_effects ORDER BY seq", &[])
        .await
        .expect("snapshot effect order")
        .iter()
        .map(|row| row.get(0))
        .collect();
    assert_eq!(effects, ["INSERT", "DELETE"]);

    let failed_save =
        maintenance::snapshot_metrics(pool, clock, 24, &json!({"reject_save": true})).await;
    assert!(matches!(failed_save.save, Err(TransactionError::Server(_))));
    assert_eq!(
        failed_save.trim.expect("trim continues after failed save"),
        1
    );
    assert_eq!(
        count(
            client,
            "SELECT count(*) FROM metric_snapshots WHERE metrics_json ? 'boundary'"
        )
        .await,
        1
    );

    execute(client, "CREATE TABLE obs_reject_trim ()").await;
    let failed_trim =
        maintenance::snapshot_metrics(pool, clock, 24, &json!({"saved_before_trim_error": true}))
            .await;
    failed_trim.save.expect("save commits before trim error");
    assert!(matches!(
        failed_trim.trim,
        Err(IterationError::Database(TransactionError::Server(_)))
    ));
    count(
        client,
        "SELECT count(*) FROM metric_snapshots WHERE metrics_json ? 'saved_before_trim_error'",
    )
    .await
}

#[cfg(unix)]
fn resource_iteration() {
    let directory = tempfile::tempdir().expect("isolated OBS logs");
    let logs = directory.path();
    let runtime_log = logs.join("runtime.log");
    fs::write(&runtime_log, [0; 4]).expect("runtime output");
    fs::write(logs.join("active.log"), [0; 2]).expect("baseline log");
    let policy = ResourcePolicy {
        growth_warn_bytes: 80,
        runtime_max_bytes: 4,
    };
    let no_sample = || panic!("process sampling requires a growth warning");
    let baseline = resources::resource_monitor(logs, &runtime_log, None, policy, no_sample);
    assert_eq!(baseline.runtime_output, RuntimeOutput::WithinLimit);
    assert!(baseline.growth.is_none());

    fs::rename(logs.join("active.log"), logs.join("rotated.log")).expect("rotate log");
    fs::write(logs.join("active.log"), [0; 3]).expect("new active log");
    fs::write(&runtime_log, [0; 6]).expect("grow runtime output");
    for size in 1_u8..=12 {
        fs::write(
            logs.join(format!("worker-{size}.log")),
            vec![0; usize::from(size)],
        )
        .expect("worker output");
    }
    let process = ProcessUsage {
        rss_bytes: Some(2_048),
        open_fds: None,
    };
    let growth =
        resources::resource_monitor(logs, &runtime_log, Some(&baseline.sizes), policy, || {
            process
        });
    assert_eq!(growth.runtime_output, RuntimeOutput::OverLimit);
    let warning = growth.growth.expect("reported disk growth");
    assert_eq!(warning.total_bytes, 83);
    assert_eq!(warning.largest.len(), 10);
    assert_eq!(warning.largest[0].0, "worker-12.log");
    assert_eq!(warning.largest[0].1, 12);
    assert_eq!(warning.process, process);
    assert!(
        !warning
            .largest
            .iter()
            .any(|(name, _)| name == "rotated.log")
    );

    fs::remove_file(&runtime_log).expect("remove runtime output");
    let missing =
        resources::resource_monitor(logs, &runtime_log, Some(&growth.sizes), policy, no_sample);
    assert_eq!(missing.runtime_output, RuntimeOutput::WithinLimit);
    let unreadable = resources::resource_monitor(
        logs,
        Path::new("bad\0path"),
        Some(&missing.sizes),
        policy,
        no_sample,
    );
    assert_eq!(unreadable.runtime_output, RuntimeOutput::Unchanged);
}

#[cfg(windows)]
fn resource_iteration() {
    let directory = tempfile::tempdir().expect("isolated OBS logs");
    let runtime_log = directory.path().join("runtime.log");
    fs::write(&runtime_log, [0; 5]).expect("runtime output");
    let policy = ResourcePolicy {
        growth_warn_bytes: 0,
        runtime_max_bytes: 4,
    };
    let no_sample = || panic!("unsupported file identity must not sample the process");
    let outcome =
        resources::resource_monitor(directory.path(), &runtime_log, None, policy, no_sample);
    assert!(matches!(outcome.sizes, resources::LogSizes::Unsupported));
    assert!(outcome.growth.is_none());
    assert_eq!(outcome.runtime_output, RuntimeOutput::OverLimit);
    fs::remove_file(&runtime_log).expect("remove runtime output");
    let outcome = resources::resource_monitor(
        directory.path(),
        &runtime_log,
        Some(&outcome.sizes),
        policy,
        no_sample,
    );
    assert!(outcome.growth.is_none());
    assert_eq!(outcome.runtime_output, RuntimeOutput::WithinLimit);
}

fn cadence_and_defaults() {
    assert_eq!(
        [
            maintenance::TOOL_CLEANUP_INTERVAL,
            maintenance::TOOL_ARCHIVE_INTERVAL,
            maintenance::SPAN_CLEANUP_INTERVAL,
            maintenance::OBSERVATION_CLEANUP_INTERVAL,
            maintenance::METRIC_SNAPSHOT_INTERVAL,
            resources::RESOURCE_MONITOR_INTERVAL,
        ]
        .map(|duration| duration.as_secs()),
        [86_400, 86_400, 86_400, 86_400, 60, 300]
    );
    assert_eq!(maintenance::TOOL_STARTUP_WINDOW, Duration::from_secs(300));
    assert_eq!(
        maintenance::TOOL_CLEANUP_STARTUP_DELAY,
        Duration::from_secs(24)
    );
    assert_eq!(
        maintenance::TOOL_ARCHIVE_STARTUP_DELAY,
        Duration::from_secs(165)
    );
    assert_eq!(
        [
            maintenance::TOOL_CLEANUP_RETENTION_DAYS,
            maintenance::TOOL_ARCHIVE_RETENTION_DAYS,
            maintenance::SPAN_RETENTION_DAYS,
            maintenance::OBSERVATION_RETENTION_DAYS,
            maintenance::METRIC_SNAPSHOT_RETENTION_HOURS,
        ],
        [7, 30, 7, 30, 24]
    );
    assert_eq!(maintenance::METRIC_SNAPSHOT_CLEANUP_BATCH, 1_000);
    assert_eq!(resources::RESOURCE_GROWTH_TOP, 10);
    assert_eq!(
        ResourcePolicy::default(),
        ResourcePolicy {
            growth_warn_bytes: 100 * 1024 * 1024,
            runtime_max_bytes: 50 * 1024 * 1024,
        }
    );
}
