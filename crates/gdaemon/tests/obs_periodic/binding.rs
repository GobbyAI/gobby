use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use chrono::DateTime;
use gobby_core::family::{ConfigEpoch, ContextParts, Extensions, FamilyContext, config_channel};
use gobby_core::periodic::{AttemptContext, NativeStop};
use gobby_core::postgres_pool::Pool;
use gobby_core::write_fence::WriteFence;
use gobby_daemon::periodic::natives::{NATIVE_STEPS, NativeContext, NativeEntry};
use gobby_daemon::periodic::{SegmentSpec, steps};
use gobby_test_support::database::RunDatabase;
use serde_json::{Value, json};
use tokio::sync::watch;
use tokio_postgres::{Client, NoTls};
use tracing::instrument::WithSubscriber;

use super::{count, execute, lease_writer, ready_database, stored_rows};

const OBS_ROWS: [(&str, &str); 6] = [
    ("metrics-cleanup", "tool-metrics-cleanup"),
    ("metrics-archive", "metrics-archive"),
    ("span-cleanup", "span-cleanup"),
    (
        "unmodeled-observation-cleanup",
        "unmodeled-observation-cleanup",
    ),
    ("metric-snapshot", "metric-snapshot"),
    ("resource-monitor", "resource-monitor"),
];

fn registration(group: &str, step: &str) -> &'static NativeEntry {
    let matching: Vec<_> = NATIVE_STEPS
        .iter()
        .filter(|entry| entry.group == group && entry.step == step)
        .collect();
    let [entry] = matching.as_slice() else {
        panic!(
            "expected exactly one native binding for {group}/{step}, got {}",
            matching.len()
        );
    };
    entry
}

#[test]
fn obs_periodic_rows_keep_their_python_owner_and_order() {
    let inventory: Value = serde_json::from_str(include_str!(
        "../../../../tests/contracts/periodic/loop_list.json"
    ))
    .expect("parse the recorded periodic inventory");
    let recorded_rows: Vec<_> = inventory["groups"]
        .as_array()
        .expect("recorded groups")
        .iter()
        .filter(|row| OBS_ROWS.iter().any(|(group, _)| row["group"] == *group))
        .collect();
    let rows: Vec<_> = steps::groups()
        .into_iter()
        .filter(|row| OBS_ROWS.iter().any(|(group, _)| row.group == *group))
        .collect();
    assert_eq!(rows.len(), OBS_ROWS.len());
    assert_eq!(recorded_rows.len(), OBS_ROWS.len());

    let family = FamilyContext::unconfigured();
    let native_families = BTreeSet::from(["obs"]);
    let context = NativeContext {
        database_url: "",
        home: Path::new("/unused"),
        fence: None,
        family: Some(&family),
        native_families: Some(&native_families),
        clock: None,
    };
    for (((group, step), row), recorded) in OBS_ROWS.into_iter().zip(rows).zip(recorded_rows) {
        assert_eq!(row.group, group);
        assert_eq!(recorded["group"], group);
        assert!(matches!(
            row.segments.as_slice(),
            [SegmentSpec::Python { steps }] if steps == &[step]
        ));
        assert_eq!(recorded["segments"][0]["steps"][0]["step"], step);
        assert_eq!(recorded["segments"][0]["steps"][0]["kind"], "op");

        let entry = registration(group, step);
        assert!(entry.spec.is_none(), "{step} must use the existing row");
        assert_eq!(
            Some(entry.hub_only),
            recorded["gates"]["hub_only"].as_bool()
        );
        let cut = entry.cut.as_ref().expect("an explicit dormant cut");
        assert_eq!(recorded["segments"][0]["steps"][0]["cut"], cut.id);
        assert!(
            !(cut.active)(cut.id, &context),
            "{step} selected before activation"
        );
    }
}

fn family(home: &Path, serve_pool: Option<Arc<Pool>>) -> FamilyContext {
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let mut extensions = Extensions::new();
    extensions.insert(gobby_obs::MetricsStarted(
        Instant::now() - Duration::from_secs(45),
    ));
    FamilyContext::new(ContextParts {
        publisher: FamilyContext::unconfigured().publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool,
        config,
        home: home.into(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions,
    })
}

fn attempt(revision: i64, values: Value) -> AttemptContext {
    AttemptContext {
        epoch: ConfigEpoch {
            revision,
            active_values: Arc::new(values.as_object().expect("config object").clone()),
        },
        utc_anchor: SystemTime::from(
            DateTime::parse_from_rfc3339("2026-08-01T12:00:00Z").expect("test clock"),
        ),
    }
}

async fn seed_cases(client: &Client) {
    const PROJECT: &str = "'00000000-0000-4000-8000-000000000101'";
    execute(
        client,
        &format!("INSERT INTO projects (id, name) VALUES ({PROJECT}, 'obs-binding-fixture')"),
    )
    .await;
    let cases: Value = serde_json::from_str(include_str!(
        "../../../../tests/contracts/periodic/cases/maintenance.json"
    ))
    .expect("parse the recorded maintenance cases");
    for (group, _) in OBS_ROWS {
        for sql in cases["groups"][group]["seed"]
            .as_array()
            .expect("recorded seed statements")
        {
            let sql = sql.as_str().expect("SQL seed");
            execute(client, &sql.replace("%(project_id)s", PROJECT)).await;
        }
    }
}

#[test]
fn obs_periodic_bindings_replay_recorded_effects_and_refuse_lost_lease() {
    let bindings: Vec<_> = OBS_ROWS[..5]
        .iter()
        .map(|(group, step)| registration(group, step))
        .collect();
    let database = ready_database().expect("OBS bindings need the isolated hub");
    let (before_rejected_save, after_rejected_save) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("isolated OBS runtime")
        .block_on(replay_bindings(&database, &bindings));
    database.teardown().expect("drop isolated fixture database");
    assert_eq!(
        after_rejected_save, before_rejected_save,
        "a failed snapshot save skips the trim"
    );
}

async fn replay_bindings(
    database: &RunDatabase,
    bindings: &[&NativeEntry],
) -> (Vec<String>, Vec<String>) {
    let (client, connection) = tokio_postgres::connect(database.url(), NoTls)
        .await
        .expect("connect to the migrated fixture");
    let connection = tokio::spawn(connection);
    let pool = Arc::new(lease_writer(&client, database.url()).await);
    let fence = WriteFence::new("obs-fence", 1);
    let home = tempfile::tempdir().expect("isolated daemon home");
    let family = family(home.path(), Some(pool.clone()));
    let context = NativeContext {
        database_url: database.url(),
        home: home.path(),
        fence: Some(&fence),
        family: Some(&family),
        native_families: None,
        clock: None,
    };
    let runners: Vec<_> = bindings
        .iter()
        .map(|entry| (entry.construct)(&context).expect("bind to the held lease"))
        .collect();

    seed_cases(&client).await;
    execute(
        &client,
        "INSERT INTO spans (span_id, trace_id, name, start_time_ns, created_at)
         VALUES ('retained-by-config', 'fixture', 'ten days old', 3, '2026-07-22T12:00:00Z')",
    )
    .await;
    let snapshot_seed = stored_rows(&client).await;
    for entry in bindings {
        let cut = entry.cut.as_ref().expect("deferred cut");
        assert!(!(cut.active)(cut.id, &context));
    }
    assert_eq!(stored_rows(&client).await, snapshot_seed);

    let current = attempt(1, json!({"telemetry.trace_retention_days": 11}));
    let (_stop_tx, stop) = watch::channel(false);
    for (entry, runner) in bindings.iter().zip(&runners) {
        let result = runner
            .run_attempt(NativeStop(stop.clone()), Some(&current))
            .await;
        assert!(result.ok, "{} failed: {:?}", entry.step, result.error);
    }

    for (query, expected) in [
        (
            "SELECT count(*) FROM tool_metrics WHERE tool_name = 'aged-tool'",
            0,
        ),
        (
            "SELECT count(*) FROM tool_metrics_daily WHERE tool_name = 'aged-tool' AND call_count = 3",
            1,
        ),
        (
            "SELECT count(*) FROM metrics_events WHERE name = 'fresh-tool'",
            1,
        ),
        (
            "SELECT count(*) FROM metrics_events_archive WHERE name = 'aged-tool' AND call_count = 2 AND total_latency_ms = 40",
            1,
        ),
        (
            "SELECT count(*) FROM spans WHERE span_id IN ('fresh-span', 'retained-by-config')",
            2,
        ),
        ("SELECT count(*) FROM spans WHERE span_id = 'aged-span'", 0),
        ("SELECT count(*) FROM unmodeled_observation_events", 1),
        (
            "SELECT count(*) FROM unmodeled_observations WHERE name = 'mixed-name' AND count = 1 AND sample_hash = 'fresh-hash'",
            1,
        ),
        ("SELECT count(*) FROM metric_snapshots WHERE id = 940001", 0),
        ("SELECT count(*) FROM metric_snapshots WHERE id = 940002", 1),
        (
            "SELECT count(*) FROM metric_snapshots
             WHERE timestamp = '2026-08-01T12:00:00Z'
               AND metrics_json ?& ARRAY['counters', 'gauges', 'histograms', 'uptime_seconds']
               AND (metrics_json ->> 'uptime_seconds')::float8 >= 45",
            1,
        ),
    ] {
        assert_eq!(count(&client, query).await, expected, "{query}");
    }

    execute(
        &client,
        "ALTER TABLE metric_snapshots ADD CONSTRAINT reject_native_capture
             CHECK (NOT (metrics_json ? 'counters')) NOT VALID;
         UPDATE metric_snapshots SET timestamp = '2024-01-01T00:00:00Z' WHERE id = 940002;",
    )
    .await;
    let before_rejected_save = stored_rows(&client).await;
    let snapshot = runners.last().expect("registered metric snapshot runner");
    let rejected = snapshot
        .run_attempt(NativeStop(stop.clone()), Some(&current))
        .await;
    assert!(!rejected.ok, "the snapshot save was rejected");
    let after_rejected_save = stored_rows(&client).await;
    execute(
        &client,
        "ALTER TABLE metric_snapshots DROP CONSTRAINT reject_native_capture",
    )
    .await;

    execute(
        &client,
        "UPDATE tool_metrics SET last_called_at = '2024-01-01T00:00:00Z';
         UPDATE metrics_events SET created_at = '2024-01-01T00:00:00Z';
         UPDATE unmodeled_observation_events SET last_seen_at = '2024-01-01T00:00:00Z';",
    )
    .await;
    let before_loss = stored_rows(&client).await;
    pool.revoke_fence();
    for replacement in [false, true] {
        if replacement {
            execute(&client, "UPDATE deployment_runtime SET fencing_epoch = 2").await;
            pool.rebind_fence(WriteFence::new("obs-fence", 2));
        }
        let later = attempt(2, json!({"telemetry.trace_retention_days": 1}));
        for (entry, runner) in bindings.iter().zip(&runners) {
            let result = runner
                .run_attempt(NativeStop(stop.clone()), Some(&later))
                .await;
            assert!(!result.ok, "{} ran after the lease changed", entry.step);
        }
        assert_eq!(stored_rows(&client).await, before_loss);
    }

    drop(runners);
    drop(family);
    drop(pool);
    drop(client);
    connection
        .await
        .expect("fixture connection task")
        .expect("fixture connection");
    (before_rejected_save, after_rejected_save)
}

#[tokio::test]
async fn obs_periodic_resource_binding_applies_each_captured_policy() {
    let entry = registration("resource-monitor", "resource-monitor");
    let home = tempfile::tempdir().expect("isolated daemon home");
    let logs = tempfile::tempdir().expect("isolated configured logs");
    let runtime_log = logs.path().join("runtime.log");
    let private_content = "private contents of fixture runtime log";
    fs::write(&runtime_log, private_content).expect("seed the temporary log file");
    let runtime_file = fs::OpenOptions::new()
        .write(true)
        .open(&runtime_log)
        .expect("open the temporary log for fixture growth");
    let diagnostics = tempfile::NamedTempFile::new().expect("capture resource diagnostics");
    let writer = diagnostics.reopen().expect("open diagnostics writer");
    let subscriber = tracing::Dispatch::new(
        tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(move || writer.try_clone().expect("clone diagnostics writer"))
            .finish(),
    );
    let family = family(home.path(), None);
    let fence = WriteFence::new("obs-fixture", 1);
    let context = NativeContext {
        database_url: "",
        home: home.path(),
        fence: Some(&fence),
        family: Some(&family),
        native_families: None,
        clock: None,
    };
    let runner = (entry.construct)(&context).expect("bind resource monitor");
    let (_stop_tx, stop) = watch::channel(false);
    for (revision, log_mb, max_mb, over_limit) in [(1, 2, 1, true), (2, 4, 5, false)] {
        runtime_file
            .set_len(log_mb * 1024 * 1024)
            .expect("grow the runtime log between attempts");
        let current = attempt(
            revision,
            json!({
                "logging.dir": logs.path(),
                "logging.runtime_max_size_mb": max_mb,
                "logging.growth_warn_mb_per_interval": 1,
            }),
        );
        let result = runner
            .run_attempt(NativeStop(stop.clone()), Some(&current))
            .with_subscriber(subscriber.clone())
            .await;
        assert!(result.ok);
        assert_eq!(result.error, None);
        assert_eq!(
            family.degraded().contains("runtime_output_over_limit"),
            over_limit
        );
    }
    let output = fs::read_to_string(diagnostics.path()).expect("read resource diagnostics");
    assert_eq!(output.matches("runtime output exceeded").count(), 1);
    #[cfg(unix)]
    assert_eq!(output.matches("growth_bytes=2097152").count(), 1);
    assert!(!output.contains(private_content));
    assert!(!output.contains(runtime_log.to_str().expect("temporary log path")));
    assert!(!output.contains("runtime.log"));
}
