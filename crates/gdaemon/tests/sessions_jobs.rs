//! The owned session expiry steps as native steps: their fence, their settings, the real
//! terminal read and the driver's failure rules; the transcript processing step's placement,
//! cadence and cursor.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gobby_core::family::{ConfigEpoch, ContextParts, Extensions, FamilyContext, config_channel};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::process_identity::process_birth_identity;
use gobby_core::write_fence::WriteFence;
use gobby_daemon::lifecycle::worker_handshake::RunnerMode;
use gobby_daemon::periodic::natives::{NATIVE_STEPS, NativeContext};
use gobby_daemon::periodic::{
    self, AdmissionDeps, Cadence, GroupOrigin, GroupSpec, NativeFuture, NativeOutcome, NativeStep,
    NativeStop, Registry, SegmentSpec, steps,
};
use gobby_daemon::sessions_jobs::expiry_steps;
use gobby_daemon::websocket::broker::{BroadcastBroker, BroadcastBrokerPublisher};
use gobby_sessions::events::StatusEffects;
use gobby_sessions::jobs::ExpiryStep;
use gobby_sessions::mutate::StatusSink;
use gobby_sessions::transcript_service::TranscriptHost;
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};
use tokio_postgres::{Client, NoTls};
use uuid::Uuid;

use crate::fixture_database;

#[tokio::test]
async fn activity_pulse_tracks_committed_expiry_and_prune() {
    use gobby_daemon::sessions_jobs::{empty_sessions, idle_inactive, prune_empty, stale_sessions};
    use gobby_sessions::activity_pulse::ActivityPulse;

    let Some(database) = fixture_database::ready_database() else {
        return;
    };
    let client = connect(database.url()).await;
    seed_world(&client).await;
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("machine_id"), MACHINE.to_string()).unwrap();
    let pulse = ActivityPulse::default();
    let now = chrono::Utc::now();
    let cases = [
        ("stale", "paused", 1, 3000, 0),
        ("empty", "active", 0, 180, 0),
        ("pruned", "expired", 0, 0, 120),
        ("idle", "active", 1, 60, 0),
    ];
    let mut ids = BTreeMap::new();
    for (name, status, messages, activity_age, update_age) in cases {
        let id = seed_session(
            &client,
            &json!({
                "name": name, "status": status, "message_count": messages,
                "last_activity_minutes_ago": activity_age, "updated_minutes_ago": update_age,
            }),
            None,
        )
        .await;
        pulse.record(&id.to_string(), now);
        ids.insert(name, id.to_string());
    }

    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let mut extensions = Extensions::new();
    extensions.insert(pulse.clone());
    let family = FamilyContext::new(ContextParts {
        publisher: Arc::new(BroadcastBrokerPublisher::new(BroadcastBroker::default())),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: None,
        config,
        home: home.path().to_owned(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions,
    });
    let fence = WriteFence::new(DEPLOYMENT, EPOCH);
    let context = NativeContext {
        database_url: database.url(),
        home: home.path(),
        fence: Some(&fence),
        family: Some(&family),
        native_families: None,
        clock: None,
    };
    let steps = [
        stale_sessions(&context),
        empty_sessions(&context),
        prune_empty(&context),
        idle_inactive(&context),
    ];
    for step in steps {
        let outcome = run(&step.expect("construct the native expiry step")).await;
        assert!(outcome.ok, "{:?}", outcome.error);
    }
    assert_eq!(
        statuses(&client).await,
        BTreeMap::from([
            ("stale".to_owned(), "expired".to_owned()),
            ("empty".to_owned(), "expired".to_owned()),
            ("idle".to_owned(), "idle".to_owned()),
        ])
    );
    assert_eq!(pulse.last(&ids["idle"]), Some(now));
    let retained: Vec<_> = ["empty", "stale", "pruned"]
        .into_iter()
        .filter(|name| pulse.last(&ids[name]).is_some())
        .collect();
    assert!(
        retained.is_empty(),
        "committed terminal effects left pulses for {retained:?}"
    );
}

const CASES: &str = include_str!("../../../tests/contracts/sessions_3b/cases/jobs.json");
const DEPLOYMENT: &str = "expiry-fixture-deployment";
const EPOCH: i64 = 2;
const PROJECT: Uuid = Uuid::from_u128(0x3200_0000_0000_4000_8000_0000_0000_0002);
const MACHINE: Uuid = Uuid::from_u128(0x3200_0000_0000_4000_8000_0000_0000_0004);
const REMOTE: Uuid = Uuid::from_u128(0x3200_0000_0000_4000_8000_0000_0000_0005);
/// How long a test waits for another task or backend before it fails.
const PATIENCE: Duration = Duration::from_secs(20);

type Sent = Arc<Mutex<Vec<StatusEffects>>>;

async fn connect(url: &str) -> Client {
    let (client, connection) = tokio_postgres::connect(url, NoTls).await.unwrap();
    tokio::spawn(connection);
    client
}

async fn seed_world(client: &Client) {
    client
        .batch_execute(&format!(
            "INSERT INTO deployment_runtime
                 (deployment_token, fencing_epoch, grant_signing_secret)
             VALUES ('{DEPLOYMENT}', {EPOCH}, 'fixture-signing-placeholder');
             INSERT INTO users (id, email, name, password_hash)
             VALUES ('{PROJECT}', 'expiry@example.test', 'Synthetic', 'synthetic');
             INSERT INTO machines (id, hostname, owner_user_id)
             VALUES ('{MACHINE}', 'expiry', '{PROJECT}'),
                    ('{REMOTE}', 'expiry-remote', '{PROJECT}');
             INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'fixture-project');"
        ))
        .await
        .unwrap();
}

/// Seeds one terminal session from the recording's row shape.
async fn seed_session(client: &Client, row: &Value, context: Option<Value>) -> Uuid {
    let id = Uuid::new_v4();
    let age = |key: &str| row[key].as_f64().unwrap_or(0.0);
    let messages = row["message_count"]
        .as_i64()
        .and_then(|count| i32::try_from(count).ok())
        .unwrap_or(0);
    client
        .execute(
            "INSERT INTO sessions (id, external_id, machine_id, project_id, status, source,
                 message_count, terminal_context, updated_at, last_activity)
             VALUES ($1::text::uuid, $2, $3::text::uuid, $4::text::uuid, $5, $6, $7,
                 $8::text::jsonb,
                 now() - $9::float8 * interval '1 minute',
                 now() - $10::float8 * interval '1 minute')",
            &[
                &id.to_string(),
                &row["name"].as_str(),
                &MACHINE.to_string(),
                &PROJECT.to_string(),
                &row["status"].as_str(),
                &row["source"].as_str().unwrap_or("claude"),
                &messages,
                &context.map(|context| context.to_string()),
                &age("updated_minutes_ago"),
                &age("last_activity_minutes_ago"),
            ],
        )
        .await
        .unwrap();
    id
}

/// Every session's status by external ID.
async fn statuses(client: &Client) -> BTreeMap<String, String> {
    client
        .query("SELECT external_id, status FROM sessions", &[])
        .await
        .unwrap()
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect()
}

fn config(values: Value) -> ConfigEpoch {
    ConfigEpoch {
        revision: 1,
        active_values: Arc::new(values.as_object().unwrap().clone()),
    }
}

/// The adapter's steps under `epoch`, each with its segment.
fn native_steps(
    url: &str,
    epoch: i64,
    home: &Path,
    config: &watch::Receiver<ConfigEpoch>,
    sent: &Sent,
) -> Vec<(SegmentSpec, Arc<dyn NativeStep>)> {
    let fence = WriteFence::new(DEPLOYMENT, epoch);
    let context = NativeContext {
        database_url: url,
        home,
        fence: Some(&fence),
        family: None,
        native_families: None,
        clock: None,
    };
    let sent = Arc::clone(sent);
    let sink: StatusSink = Arc::new(move |effects| sent.lock().unwrap().push(effects));
    expiry_steps(&context, config, &sink).expect("construct the expiry steps")
}

fn pick(steps: &[(SegmentSpec, Arc<dyn NativeStep>)], wanted: ExpiryStep) -> Arc<dyn NativeStep> {
    let (_, native) = steps
        .iter()
        .find(|(segment, _)| {
            matches!(segment, SegmentSpec::Native { step, .. } if step == wanted.name())
        })
        .expect("an owned step");
    Arc::clone(native)
}

async fn seed_prune_candidate(client: &Client, name: &str) -> Uuid {
    seed_session(
        client,
        &json!({"name": name, "status": "expired", "updated_minutes_ago": 120}),
        None,
    )
    .await
}

async fn assert_prune_retained_ledger(client: &Client, id: Uuid, ledger: &Value) {
    let row = client
        .query_opt(
            "SELECT s.status, s.had_edits, v.variables -> 'session_unclaimed_edits'
             FROM sessions s JOIN session_variables v ON v.session_id = s.id
             WHERE s.id = $1",
            &[&id],
        )
        .await
        .unwrap()
        .expect("periodic prune deleted the ledger-only session");
    assert_eq!(row.get::<_, String>(0), "expired");
    assert!(!row.get::<_, bool>(1));
    assert_eq!(&row.get::<_, Value>(2), ledger);
}

#[tokio::test]
async fn periodic_prune_retains_sessions_with_unclaimed_edits() {
    let Some(database) = fixture_database::ready_database() else {
        return;
    };
    let client = connect(database.url()).await;
    seed_world(&client).await;
    let id = seed_prune_candidate(&client, "pending").await;
    let ledger = json!({
        "/empty": {},
        "/fixture": {"gone.rs": {"digest": null, "edited_at": 1.0}},
    });
    client
        .execute(
            "INSERT INTO session_variables (session_id, variables) VALUES ($1, $2)",
            &[&id, &json!({"session_unclaimed_edits": ledger})],
        )
        .await
        .unwrap();
    seed_prune_candidate(&client, "missing-row").await;
    for (name, variables) in [
        ("missing-key", json!({"unrelated": true})),
        ("null", json!({"session_unclaimed_edits": null})),
        ("empty", json!({"session_unclaimed_edits": {}})),
        (
            "outer-array",
            json!({"session_unclaimed_edits": [{"file.rs": {}}]}),
        ),
        (
            "empty-roots",
            json!({"session_unclaimed_edits": {"/empty": {}, "/scalar": "file.rs", "/array": [1]}}),
        ),
    ] {
        let control = seed_prune_candidate(&client, name).await;
        client
            .execute(
                "INSERT INTO session_variables (session_id, variables) VALUES ($1, $2)",
                &[&control, &variables],
            )
            .await
            .unwrap();
    }
    let home = tempfile::tempdir().unwrap();
    let (_, config) = watch::channel(ConfigEpoch::unpublished());
    let steps = native_steps(
        database.url(),
        EPOCH,
        home.path(),
        &config,
        &Sent::default(),
    );

    let outcome = run(&pick(&steps, ExpiryStep::PruneEmpty)).await;

    assert!(outcome.ok, "{:?}", outcome.error);
    assert_prune_retained_ledger(&client, id, &ledger).await;
    assert_eq!(
        statuses(&client).await,
        BTreeMap::from([("pending".to_owned(), "expired".to_owned())])
    );
}

#[tokio::test]
async fn periodic_prune_skips_a_session_locked_by_an_edit_writer() {
    let Some(database) = fixture_database::ready_database() else {
        return;
    };
    let client = connect(database.url()).await;
    seed_world(&client).await;
    let id = seed_prune_candidate(&client, "writer").await;
    seed_prune_candidate(&client, "empty").await;
    let home = tempfile::tempdir().unwrap();
    let (_, config) = watch::channel(ConfigEpoch::unpublished());
    let steps = native_steps(
        database.url(),
        EPOCH,
        home.path(),
        &config,
        &Sent::default(),
    );
    let prune = pick(&steps, ExpiryStep::PruneEmpty);
    let mut writer = connect(database.url()).await;
    let tx = writer.transaction().await.unwrap();
    tx.query_one("SELECT id FROM sessions WHERE id = $1 FOR UPDATE", &[&id])
        .await
        .unwrap();
    let ledger = json!({"/fixture": {"added.rs": {"digest": "synthetic", "edited_at": 1.0}}});
    tx.execute(
        "INSERT INTO session_variables (session_id, variables) VALUES ($1, $2)",
        &[&id, &json!({"session_unclaimed_edits": ledger})],
    )
    .await
    .unwrap();

    let bound = Duration::from_secs(5);
    let first_tick = run(&prune);
    tokio::pin!(first_tick);
    let outcome = match tokio::time::timeout(bound, &mut first_tick).await {
        Ok(outcome) => outcome,
        Err(_) => {
            tx.rollback().await.unwrap();
            // Allow the in-flight step to settle within the isolated fixture.
            let _ = tokio::time::timeout(bound, &mut first_tick)
                .await
                .expect("prune did not settle after writer rollback");
            panic!("periodic prune waited on the edit writer's session lock");
        }
    };
    assert!(outcome.ok, "{:?}", outcome.error);
    assert_eq!(
        statuses(&client).await,
        BTreeMap::from([("writer".to_owned(), "expired".to_owned())])
    );
    tx.commit().await.unwrap();

    let outcome = tokio::time::timeout(bound, run(&prune))
        .await
        .expect("periodic prune did not finish after writer commit");
    assert!(outcome.ok, "{:?}", outcome.error);
    assert_prune_retained_ledger(&client, id, &ledger).await;
}

async fn run(native: &Arc<dyn NativeStep>) -> NativeOutcome {
    let (_stop, receiver) = watch::channel(false);
    native.run(NativeStop(receiver)).await
}

/// Waits until `sql`, one boolean, turns true.
async fn wait_for(client: &Client, sql: &str) {
    tokio::time::timeout(PATIENCE, async {
        while !client.query_one(sql, &[]).await.unwrap().get::<_, bool>(0) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("never true: {sql}"));
}

#[tokio::test]
async fn expiry_cancellation_and_dormancy_match_registry() {
    // The Proxy inventory still leaves the expiry pass with Python.
    let groups = steps::groups();
    let expire = groups
        .iter()
        .find(|group| group.group == "session-expire")
        .expect("the expiry group");
    let Some(SegmentSpec::Python { steps: python }) = expire.segments.first() else {
        panic!("Python owns the first segment");
    };
    for step in ExpiryStep::ALL {
        let name = match step {
            ExpiryStep::ExpiredVariables => "expired-session-state",
            step => step.name(),
        };
        assert!(python.iter().any(|held| held == name), "{name}");
    }

    assert!(
        NATIVE_STEPS
            .iter()
            .all(|entry| entry.step != ExpiryStep::ExpiredVariables.name())
    );
    for step in ExpiryStep::ALL
        .into_iter()
        .filter(|step| *step != ExpiryStep::ExpiredVariables)
    {
        let name = step.name();
        let mut entries = NATIVE_STEPS.iter().filter(|entry| entry.step == name);
        let entry = entries
            .next()
            .unwrap_or_else(|| panic!("missing native entry for {name}"));
        assert!(
            entries.next().is_none(),
            "duplicate native entry for {name}"
        );
        assert_eq!(entry.group, "session-expire", "{name}");
        assert_eq!(entry.family, Some("sessions"), "{name}");
        assert_eq!(
            entry.cut.as_ref().map(|cut| cut.id),
            Some("CP-WAVE2-CUT"),
            "{name}"
        );
        assert!(entry.hub_only, "{name} must be hub-only");
    }

    let Some(database) = fixture_database::ready_database() else {
        return;
    };
    let client = connect(database.url()).await;
    seed_world(&client).await;
    let idle = json!({"name": "quiet", "status": "active", "message_count": 1,
                      "last_activity_minutes_ago": 31});
    seed_session(&client, &idle, None).await;
    let home = tempfile::tempdir().unwrap();
    let (_config, receiver) = watch::channel(ConfigEpoch::unpublished());
    let sent = Sent::default();
    let at = |epoch| native_steps(database.url(), epoch, home.path(), &receiver, &sent);
    let only = |status: &str| BTreeMap::from([("quiet".to_owned(), status.to_owned())]);

    // A replaced lease commits nothing and sends nothing.
    let stale = run(&pick(&at(EPOCH - 1), ExpiryStep::IdleInactive)).await;
    assert!(!stale.ok, "a stale lease must refuse the step");
    assert_eq!(statuses(&client).await, only("active"));
    assert!(sent.lock().unwrap().is_empty());

    // Neither does a run that is cancelled while it waits for a row.
    let current = pick(&at(EPOCH), ExpiryStep::IdleInactive);
    let locker = connect(database.url()).await;
    locker
        .batch_execute("BEGIN; SELECT 1 FROM sessions FOR UPDATE")
        .await
        .unwrap();
    let blocked = Arc::clone(&current);
    let task = tokio::spawn(async move { run(&blocked).await });
    wait_for(
        &client,
        "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
             WHERE datname = current_database() AND wait_event_type = 'Lock')",
    )
    .await;
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    locker.batch_execute("ROLLBACK").await.unwrap();
    wait_for(
        &client,
        "SELECT NOT EXISTS (SELECT 1 FROM pg_stat_activity
             WHERE datname = current_database() AND pid <> pg_backend_pid()
               AND backend_type = 'client backend' AND state <> 'idle')",
    )
    .await;
    assert_eq!(statuses(&client).await, only("active"));
    assert!(sent.lock().unwrap().is_empty());

    // The current lease commits the same step.
    let outcome = run(&current).await;
    assert!(outcome.ok, "{:?}", outcome.error);
    assert_eq!(statuses(&client).await, only("idle"));
    assert_eq!(sent.lock().unwrap().len(), 1);
}

/// Each expiring step, with the row that makes a session due for it.
fn expiring_steps() -> [(ExpiryStep, Value); 3] {
    [
        (
            ExpiryStep::OrphanedHandoffs,
            json!({"status": "awaiting_handoff", "message_count": 1, "updated_minutes_ago": 45}),
        ),
        (
            ExpiryStep::StaleSessions,
            json!({"status": "paused", "message_count": 1, "last_activity_minutes_ago": 3000}),
        ),
        (
            ExpiryStep::EmptySessions,
            json!({"status": "active", "message_count": 0, "last_activity_minutes_ago": 180}),
        ),
    ]
}

/// Replaces every session with one per name, each due under `row`.
async fn seed_due<const N: usize>(client: &Client, row: &Value, names: [&str; N]) {
    client.execute("DELETE FROM sessions", &[]).await.unwrap();
    for name in names {
        let mut row = row.clone();
        row["name"] = json!(name);
        seed_session(client, &row, None).await;
    }
}

/// Runs `change` in the commit of each expiry, so before the sweep turns to another session.
async fn on_expiry(client: &Client, change: &str) {
    client
        .batch_execute(&format!(
            "CREATE OR REPLACE FUNCTION on_expiry() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN {change}; RETURN NULL; END $$;
             DROP TRIGGER IF EXISTS on_expiry ON sessions;
             CREATE TRIGGER on_expiry AFTER UPDATE OF status ON sessions
             FOR EACH ROW WHEN (NEW.status = 'expired') EXECUTE FUNCTION on_expiry();"
        ))
        .await
        .unwrap();
}

async fn expired(client: &Client) -> usize {
    let found = statuses(client).await;
    found.values().filter(|status| *status == "expired").count()
}

#[tokio::test]
async fn a_lease_lost_between_two_sessions_ends_the_sweep_and_fails_the_step() {
    let Some(database) = fixture_database::ready_database() else {
        return;
    };
    let client = connect(database.url()).await;
    seed_world(&client).await;
    let home = tempfile::tempdir().unwrap();
    let (_config, receiver) = watch::channel(ConfigEpoch::unpublished());

    let mut wrong = Vec::new();
    for lost in ["fencing_epoch = 3", "deployment_token = 'revoked'"] {
        on_expiry(&client, &format!("UPDATE deployment_runtime SET {lost}")).await;
        for (step, row) in expiring_steps() {
            client
                .batch_execute(&format!(
                    "UPDATE deployment_runtime
                     SET fencing_epoch = {EPOCH}, deployment_token = '{DEPLOYMENT}'"
                ))
                .await
                .unwrap();
            seed_due(&client, &row, ["one", "two", "three"]).await;
            let sent = Sent::default();
            let steps = native_steps(database.url(), EPOCH, home.path(), &receiver, &sent);
            let outcome = run(&pick(&steps, step)).await;
            let found = (expired(&client).await, sent.lock().unwrap().len());
            if found != (1, 1) || outcome.ok {
                wrong.push((step.name(), lost, found, outcome.ok));
            }
        }
    }
    assert!(wrong.is_empty(), "after the lease was lost: {wrong:#?}");
}

#[tokio::test]
async fn a_session_no_longer_due_after_the_selection_is_left_alone() {
    let Some(database) = fixture_database::ready_database() else {
        return;
    };
    let client = connect(database.url()).await;
    seed_world(&client).await;
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("machine_id"), MACHINE.to_string()).unwrap();
    let (_config, receiver) = watch::channel(ConfigEpoch::unpublished());
    let sent = Sent::default();
    let steps = native_steps(database.url(), EPOCH, home.path(), &receiver, &sent);
    let pid = std::process::id();
    let started = process_birth_identity(pid)
        .expect("this process's birth")
        .created_at;
    let running = json!({"parent_pid": pid, "parent_create_time": started});
    let running = format!("terminal_context = '{running}'");
    let changes: [&[&str]; 3] = [
        &[
            "status = 'active'",
            "source = 'system'",
            "updated_at = now()",
            // A terminal that is not released.
            r#"terminal_context = '{"gobby_terminal_id": "synthetic-not-an-id"}'"#,
        ],
        &[
            "status = 'deleted'",
            "source = 'system'",
            "last_activity = now()",
            &running,
        ],
        &[
            "status = 'deleted'",
            "source = 'system'",
            "last_activity = now()",
            "message_count = 1",
        ],
    ];

    let mut wrong = Vec::new();
    for ((step, row), changes) in expiring_steps().into_iter().zip(changes) {
        for change in changes {
            // Whichever session goes first changes the other one.
            seed_due(&client, &row, ["one", "two"]).await;
            on_expiry(
                &client,
                &format!("UPDATE sessions SET {change} WHERE status <> 'expired'"),
            )
            .await;
            sent.lock().unwrap().clear();
            let outcome = run(&pick(&steps, step)).await;
            let found = (expired(&client).await, sent.lock().unwrap().len());
            if found != (1, 1) || !outcome.ok {
                wrong.push((step.name(), *change, found, outcome.error));
            }
        }
    }
    assert!(wrong.is_empty(), "expired though no longer due: {wrong:#?}");
}

#[tokio::test]
async fn stale_sessions_that_share_a_running_process_all_expire() {
    let Some(database) = fixture_database::ready_database() else {
        return;
    };
    let client = connect(database.url()).await;
    seed_world(&client).await;
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("machine_id"), MACHINE.to_string()).unwrap();
    let (_config, receiver) = watch::channel(ConfigEpoch::unpublished());
    let sent = Sent::default();
    let steps = native_steps(database.url(), EPOCH, home.path(), &receiver, &sent);
    let pid = std::process::id();
    let started = process_birth_identity(pid)
        .expect("this process's birth")
        .created_at;
    for name in ["one", "two", "three"] {
        let row = json!({"name": name, "status": "paused", "message_count": 1,
                         "last_activity_minutes_ago": 3000});
        let running = json!({"parent_pid": pid, "parent_create_time": started});
        seed_session(&client, &row, Some(running)).await;
    }

    let outcome = run(&pick(&steps, ExpiryStep::StaleSessions)).await;

    // Expiring the others must not make the last one look like the process's only session.
    assert!(outcome.ok, "{:?}", outcome.error);
    assert_eq!((expired(&client).await, sent.lock().unwrap().len()), (3, 3));
}

#[tokio::test]
async fn one_session_that_cannot_expire_does_not_hold_back_the_others() {
    let Some(database) = fixture_database::ready_database() else {
        return;
    };
    let client = connect(database.url()).await;
    seed_world(&client).await;
    client
        .batch_execute(
            "CREATE FUNCTION refuse_stuck_expiry() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN RAISE EXCEPTION 'synthetic refusal'; END $$;
             CREATE TRIGGER refuse_stuck_expiry AFTER UPDATE OF status ON sessions
             FOR EACH ROW WHEN (NEW.status = 'expired' AND NEW.external_id = 'stuck')
             EXECUTE FUNCTION refuse_stuck_expiry();",
        )
        .await
        .unwrap();
    let home = tempfile::tempdir().unwrap();
    let (_config, receiver) = watch::channel(ConfigEpoch::unpublished());
    let sent = Sent::default();
    let steps = native_steps(database.url(), EPOCH, home.path(), &receiver, &sent);

    let mut wrong = Vec::new();
    for (step, row) in expiring_steps() {
        seed_due(&client, &row, ["first", "stuck", "last"]).await;
        sent.lock().unwrap().clear();
        let outcome = run(&pick(&steps, step)).await;
        let expected = BTreeMap::from(
            [
                ("first", "expired"),
                ("stuck", row["status"].as_str().unwrap()),
                ("last", "expired"),
            ]
            .map(|(name, status)| (name.to_owned(), status.to_owned())),
        );
        let found = statuses(&client).await;
        let effects = sent.lock().unwrap().len();
        // A failed step skips the rest of the pass, and so the sessions due in later steps.
        if found != expected || effects != 2 || !outcome.ok {
            wrong.push((step.name(), found, effects, outcome.error));
        }
    }
    assert!(wrong.is_empty(), "held back: {wrong:#?}");
}

#[tokio::test]
async fn a_stopped_sweep_finishes_its_session_and_starts_no_other() {
    let Some(database) = fixture_database::ready_database() else {
        return;
    };
    let client = connect(database.url()).await;
    seed_world(&client).await;
    let home = tempfile::tempdir().unwrap();
    let (_config, receiver) = watch::channel(ConfigEpoch::unpublished());
    let sent = Sent::default();
    let steps = native_steps(database.url(), EPOCH, home.path(), &receiver, &sent);

    let mut wrong = Vec::new();
    for (step, row) in expiring_steps() {
        seed_due(&client, &row, ["one", "two", "three"]).await;
        // Every row is held, so the sweep is inside its first session when the stop arrives.
        let locker = connect(database.url()).await;
        locker
            .batch_execute("BEGIN; SELECT 1 FROM sessions FOR UPDATE")
            .await
            .unwrap();
        let native = pick(&steps, step);
        let (stop, signal) = watch::channel(false);
        let sweep = tokio::spawn(async move { native.run(NativeStop(signal)).await });
        wait_for(
            &client,
            "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                 WHERE datname = current_database() AND wait_event_type = 'Lock')",
        )
        .await;
        stop.send_replace(true);
        locker.batch_execute("ROLLBACK").await.unwrap();
        tokio::time::timeout(PATIENCE, sweep)
            .await
            .expect("the stopped sweep ends")
            .unwrap();
        let expired = expired(&client).await;
        if expired != 1 {
            wrong.push((step.name(), expired));
        }
    }
    assert!(wrong.is_empty(), "expired after the stop: {wrong:?}");
}

#[tokio::test]
async fn expiry_steps_read_settings_and_machine_on_each_run() {
    let Some(database) = fixture_database::ready_database() else {
        return;
    };
    let client = connect(database.url()).await;
    seed_world(&client).await;
    let quiet = json!({"name": "quiet", "status": "active", "message_count": 1,
                       "last_activity_minutes_ago": 20});
    seed_session(&client, &quiet, None).await;
    let pid = std::process::id();
    let started = process_birth_identity(pid)
        .expect("this process's birth")
        .created_at;
    let stale = |name: &str| {
        json!({"name": name, "status": "paused", "message_count": 1,
               "last_activity_minutes_ago": 180})
    };
    let running = json!({"parent_pid": pid, "parent_create_time": started});
    seed_session(&client, &stale("running"), Some(running)).await;
    seed_session(&client, &stale("gone"), None).await;

    let home = tempfile::tempdir().unwrap();
    let (publish, receiver) = watch::channel(ConfigEpoch::unpublished());
    let sent = Sent::default();
    let steps = native_steps(database.url(), EPOCH, home.path(), &receiver, &sent);
    let sweep = async || {
        for step in [ExpiryStep::IdleInactive, ExpiryStep::StaleSessions] {
            let outcome = run(&pick(&steps, step)).await;
            assert!(outcome.ok, "{:?}", outcome.error);
        }
        statuses(&client).await
    };
    let expected = |quiet: &str, running: &str, gone: &str| {
        BTreeMap::from(
            [("quiet", quiet), ("running", running), ("gone", gone)]
                .map(|(name, status)| (name.to_owned(), status.to_owned())),
        )
    };

    // Unset keys mean Python's defaults, 30 minutes and 24 hours.
    assert_eq!(sweep().await, expected("active", "paused", "paused"));

    // A later revision and a later machine identity reach the next run.
    publish.send_replace(config(json!({
        "session_lifecycle.active_session_pause_minutes": 10,
        "session_lifecycle.stale_session_timeout_hours": 2,
    })));
    std::fs::write(home.path().join("machine_id"), MACHINE.to_string()).unwrap();
    assert_eq!(sweep().await, expected("idle", "paused", "expired"));

    // Another machine's identity vouches for nothing here.
    std::fs::write(home.path().join("machine_id"), REMOTE.to_string()).unwrap();
    assert_eq!(sweep().await, expected("idle", "expired", "expired"));
}

#[tokio::test]
async fn orphaned_handoffs_follow_the_terminals_table() {
    let Some(database) = fixture_database::ready_database() else {
        return;
    };
    let client = connect(database.url()).await;
    seed_world(&client).await;
    let cases: Value = serde_json::from_str(CASES).unwrap();
    let case = &cases["expiry.released_handoff_only"];
    let request = &case["request"];
    let terminals: BTreeMap<&str, Uuid> = request["terminals"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| (row["name"].as_str().unwrap(), Uuid::new_v4()))
        .collect();
    let mut sessions = BTreeMap::new();
    for row in request["sessions"].as_array().unwrap() {
        let context = row["terminal_context"]["gobby_terminal"]
            .as_str()
            .map(|name| json!({"gobby_terminal_id": terminals[name]}));
        let id = seed_session(&client, row, context).await;
        sessions.insert(row["name"].as_str().unwrap(), id);
    }
    for row in request["terminals"].as_array().unwrap() {
        let name = row["name"].as_str().unwrap();
        let machine = if row["machine"] == "remote" {
            REMOTE
        } else {
            MACHINE
        };
        let session = row["session"].as_str().map(|name| sessions[name]);
        client
            .execute(
                "INSERT INTO terminals (id, backend, ownership, state, machine_id, project_id,
                     spawn_key, session_id)
                 VALUES ($1::text::uuid, 'native', 'gobby', $2, $3::text::uuid, $4::text::uuid,
                     $5, $6::text::uuid)",
                &[
                    &terminals[name].to_string(),
                    &row["state"].as_str(),
                    &machine.to_string(),
                    &PROJECT.to_string(),
                    &name,
                    &session.map(|id| id.to_string()),
                ],
            )
            .await
            .unwrap();
    }
    // A context that names no terminal ID is not released, and it fails nothing.
    let malformed = json!({"name": "synthetic-malformed", "status": "awaiting_handoff",
                           "updated_minutes_ago": 45});
    let context = json!({"gobby_terminal_id": "synthetic-not-an-id"});
    seed_session(&client, &malformed, Some(context)).await;

    let home = tempfile::tempdir().unwrap();
    let (_config, receiver) = watch::channel(ConfigEpoch::unpublished());
    let sent = Sent::default();
    let steps = native_steps(database.url(), EPOCH, home.path(), &receiver, &sent);
    let outcome = run(&pick(&steps, ExpiryStep::OrphanedHandoffs)).await;

    assert!(outcome.ok, "{:?}", outcome.error);
    let body = &case["response"]["body"];
    let mut expected = body["state"]["sessions"].clone();
    expected["synthetic-malformed"] = json!("awaiting_handoff");
    assert_eq!(json!(statuses(&client).await), expected);
    let released: BTreeSet<Uuid> = sent
        .lock()
        .unwrap()
        .iter()
        .map(|effects| effects.session_id)
        .collect();
    let recorded: BTreeSet<Uuid> = body["transitions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|transition| sessions[transition[0].as_str().unwrap()])
        .collect();
    assert_eq!(released, recorded);
}

/// The last scope of the group: it reports that the iteration reached it.
struct LaterScope(mpsc::UnboundedSender<()>);

impl NativeStep for LaterScope {
    fn run(&self, _stop: NativeStop) -> NativeFuture {
        let _ = self.0.send(());
        Box::pin(async {
            NativeOutcome {
                ok: true,
                error: None,
                next_delay: None,
                count: None,
            }
        })
    }
}

/// One row per owned step, named after the step, that only that step may change.
async fn seed_work(client: &Client) {
    client
        .batch_execute("TRUNCATE sessions, synthetic_fault CASCADE")
        .await
        .unwrap();
    for step in ExpiryStep::ALL {
        let mut row = match step {
            ExpiryStep::IdleInactive => {
                json!({"status": "active", "message_count": 3, "last_activity_minutes_ago": 31})
            }
            ExpiryStep::OrphanedHandoffs => {
                json!({"status": "awaiting_handoff", "message_count": 3, "updated_minutes_ago": 45})
            }
            ExpiryStep::ExpiredVariables => {
                json!({"status": "expired", "message_count": 3, "updated_minutes_ago": 1560})
            }
            ExpiryStep::StaleSessions => {
                json!({"status": "paused", "message_count": 3, "last_activity_minutes_ago": 1441})
            }
            ExpiryStep::EmptySessions => {
                json!({"status": "paused", "message_count": 0, "last_activity_minutes_ago": 121})
            }
            ExpiryStep::PruneEmpty => {
                json!({"status": "expired", "message_count": 0, "updated_minutes_ago": 120})
            }
        };
        row["name"] = json!(step.name());
        let id = seed_session(client, &row, None).await;
        if step == ExpiryStep::ExpiredVariables {
            client
                .execute(
                    "INSERT INTO session_variables (session_id, variables)
                     VALUES ($1::text::uuid, '{}')",
                    &[&id.to_string()],
                )
                .await
                .unwrap();
        }
    }
}

/// The owned steps whose row changed, in pass order.
async fn completed(client: &Client) -> Vec<&'static str> {
    let statuses = statuses(client).await;
    let variables: i64 = client
        .query_one("SELECT count(*) FROM session_variables", &[])
        .await
        .unwrap()
        .get(0);
    ExpiryStep::ALL
        .into_iter()
        .filter(|step| {
            let status = statuses.get(step.name()).map(String::as_str);
            match step {
                ExpiryStep::IdleInactive => status == Some("idle"),
                ExpiryStep::ExpiredVariables => variables == 0,
                ExpiryStep::PruneEmpty => status.is_none(),
                ExpiryStep::OrphanedHandoffs
                | ExpiryStep::StaleSessions
                | ExpiryStep::EmptySessions => status == Some("expired"),
            }
        })
        .map(ExpiryStep::name)
        .collect()
}

#[tokio::test]
async fn a_failed_expiry_step_skips_only_its_later_siblings() {
    let Some(database) = fixture_database::ready_database() else {
        return;
    };
    let client = connect(database.url()).await;
    seed_world(&client).await;
    // A change to the row named in synthetic_fault fails as a lost connection does. An ordinary
    // refusal would skip only that session.
    client
        .batch_execute(
            "CREATE TABLE synthetic_fault (step text NOT NULL);
             CREATE FUNCTION synthetic_fault() RETURNS trigger LANGUAGE plpgsql AS $$
             DECLARE owner uuid;
             BEGIN
                 IF TG_TABLE_NAME = 'sessions' THEN
                     owner := OLD.id;
                 ELSE
                     owner := OLD.session_id;
                 END IF;
                 IF EXISTS (SELECT 1 FROM sessions s
                            JOIN synthetic_fault f ON f.step = s.external_id
                            WHERE s.id = owner) THEN
                     RAISE EXCEPTION 'synthetic fault' USING ERRCODE = 'connection_failure';
                 END IF;
                 IF TG_OP = 'DELETE' THEN
                     RETURN OLD;
                 END IF;
                 RETURN NEW;
             END $$;
             CREATE TRIGGER synthetic_fault BEFORE UPDATE OR DELETE ON sessions
                 FOR EACH ROW EXECUTE FUNCTION synthetic_fault();
             CREATE TRIGGER synthetic_fault BEFORE DELETE ON session_variables
                 FOR EACH ROW EXECUTE FUNCTION synthetic_fault();",
        )
        .await
        .unwrap();
    let cases: Value = serde_json::from_str(CASES).unwrap();
    let home = tempfile::tempdir().unwrap();
    let (_config, receiver) = watch::channel(ConfigEpoch::unpublished());

    for (case, fault) in [
        ("expiry.owned_step_order", None),
        ("expiry.idle_failure", Some(ExpiryStep::IdleInactive)),
        (
            "expiry.orphan_handoff_failure",
            Some(ExpiryStep::OrphanedHandoffs),
        ),
        (
            "expiry.guarded_variable_deletion_failure",
            Some(ExpiryStep::ExpiredVariables),
        ),
        ("expiry.stale_failure", Some(ExpiryStep::StaleSessions)),
        (
            "expiry.empty_expiry_failure",
            Some(ExpiryStep::EmptySessions),
        ),
        ("expiry.empty_prune_failure", Some(ExpiryStep::PruneEmpty)),
    ] {
        seed_work(&client).await;
        if let Some(step) = fault {
            client
                .execute(
                    "INSERT INTO synthetic_fault (step) VALUES ($1)",
                    &[&step.name()],
                )
                .await
                .unwrap();
        }
        let sent = Sent::default();
        let steps = native_steps(database.url(), EPOCH, home.path(), &receiver, &sent);
        let (reached, mut iterations) = mpsc::unbounded_channel();
        let mut segments: Vec<SegmentSpec> =
            steps.iter().map(|(segment, _)| segment.clone()).collect();
        segments.push(SegmentSpec::Native {
            step: "synthetic-later-scope".to_owned(),
            skip_rest_on_error: false,
            error_scope: "synthetic-later".to_owned(),
        });
        let registry = Arc::new(Registry::new(vec![GroupSpec {
            group: "synthetic-expire".to_owned(),
            // Starts at lease entry, with no worker schedule to agree with.
            origin: GroupOrigin::LeaseNative,
            segments,
            slots: Vec::new(),
            node_slots: None,
            hub_only: false,
            iteration_timeout: None,
            cadence: Cadence {
                first_run: Duration::ZERO,
                next: Duration::from_secs(3600),
            },
        }]));
        for (segment, native) in steps {
            let SegmentSpec::Native { step, .. } = segment else {
                panic!("an owned step is native");
            };
            registry.bind_native(&step, native).expect("bind the step");
        }
        registry
            .bind_native("synthetic-later-scope", Arc::new(LaterScope(reached)))
            .expect("bind the later scope");
        let driver = periodic::start(RunnerMode::Rust, registry, AdmissionDeps { hub: true })
            .expect("Rust mode starts the periodic driver");
        tokio::time::timeout(PATIENCE, iterations.recv())
            .await
            .unwrap_or_else(|_| panic!("{case}: the later scope never ran"))
            .expect("the later scope reports once");
        driver.drain().await;

        let recorded: Vec<&str> = cases[case]["effects"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|effect| effect["failed"] == false)
            .filter_map(|effect| match effect["step"].as_str()? {
                "expired-session-state" => Some(ExpiryStep::ExpiredVariables.name()),
                step => ExpiryStep::ALL
                    .into_iter()
                    .map(ExpiryStep::name)
                    .find(|owned| *owned == step),
            })
            .collect();
        assert_eq!(completed(&client).await, recorded, "{case}");
    }
}

const PROCESS_GROUP: &str = "session-process";
const PROCESS_STEP: &str = "transcript-processing";

fn process_interval(minutes: i64) -> ConfigEpoch {
    config(json!({"session_lifecycle.transcript_processing_interval_minutes": minutes}))
}

#[test]
fn processing_cadence_keeps_its_default_outside_one_to_1440_minutes() {
    let cadence = NATIVE_STEPS
        .iter()
        .find(|entry| entry.step == PROCESS_STEP)
        .and_then(|entry| entry.cadence)
        .expect("the processing cadence");
    assert_eq!(
        cadence(&process_interval(24 * 60)),
        (Duration::from_secs(86_400), None)
    );
    for minutes in [0, -1, 24 * 60 + 1, i64::MAX] {
        assert_eq!(
            cadence(&process_interval(minutes)),
            (Duration::from_secs(300), None),
            "{minutes} minutes falls back to the default"
        );
    }
}

#[test]
fn processing_adapter_preserves_config_and_single_owner() {
    // The Proxy inventory still leaves transcript processing with Python.
    let groups = steps::groups();
    let process = groups
        .iter()
        .find(|group| group.group == PROCESS_GROUP)
        .expect("the processing group");
    let Some(SegmentSpec::Python { steps: python }) = process.segments.first() else {
        panic!("Python owns the first segment");
    };
    assert!(python.iter().any(|held| held == PROCESS_STEP));

    let mut entries = NATIVE_STEPS
        .iter()
        .filter(|entry| entry.step == PROCESS_STEP);
    let entry = entries
        .next()
        .unwrap_or_else(|| panic!("missing native entry for {PROCESS_STEP}"));
    assert!(
        entries.next().is_none(),
        "duplicate native entry for {PROCESS_STEP}"
    );
    assert_eq!(entry.group, PROCESS_GROUP);
    assert_eq!(entry.family, Some("sessions"));
    assert_eq!(entry.cut.as_ref().map(|cut| cut.id), Some("CP-WAVE2-CUT"));
    assert!(entry.hub_only, "{PROCESS_STEP} must be hub-only");

    // Each attempt sleeps the interval its own epoch names; Python's default is five minutes.
    let cadence = entry
        .cadence
        .expect("the interval follows each attempt's config");
    assert_eq!(
        cadence(&ConfigEpoch::unpublished()),
        (Duration::from_secs(300), None)
    );
    assert_eq!(
        [cadence(&process_interval(3)), cadence(&process_interval(2))],
        [
            (Duration::from_secs(180), None),
            (Duration::from_secs(120), None)
        ]
    );
}

/// A transcript whose second record is not JSON.
fn write_corrupt_transcript(path: &Path) {
    let tail = json!({"type": "user", "uuid": "synthetic-2",
                      "timestamp": "2026-01-01T00:00:02Z",
                      "message": {"role": "user", "content": "A record after the corrupt one."}});
    fs::write(
        path,
        format!("{{\"type\":\"summary\",\"pad\":\"xxxxxxxx\"}}\nnot json\n{tail}\n"),
    )
    .unwrap();
}

/// An expired human session on this machine whose transcript is corrupt, created
/// `minutes_ago`.
async fn seed_corrupt(client: &Client, folder: &Path, name: &str, minutes_ago: f64) {
    let transcript = folder.join(format!("{name}.jsonl"));
    write_corrupt_transcript(&transcript);
    client
        .execute(
            "INSERT INTO sessions (id, external_id, machine_id, project_id, status, source,
                 transcript_path, turn_count, created_at)
             VALUES ($1::text::uuid, $2, $3::text::uuid, $4::text::uuid, 'expired', 'claude',
                 $5, 5, now() - $6::float8 * interval '1 minute')",
            &[
                &Uuid::new_v4().to_string(),
                &name,
                &MACHINE.to_string(),
                &PROJECT.to_string(),
                &transcript.to_str(),
                &minutes_ago,
            ],
        )
        .await
        .unwrap();
}

/// Every session's processing failure count by external ID.
async fn failures(client: &Client) -> BTreeMap<String, i32> {
    client
        .query(
            "SELECT external_id, transcript_processing_failure_count FROM sessions",
            &[],
        )
        .await
        .unwrap()
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect()
}

/// The family context a lease hands the step, with `values` as its config.
fn processing_family(home: &Path, pool: &Arc<Pool>, values: Value) -> FamilyContext {
    let mut epoch = ConfigEpoch::unpublished();
    Arc::make_mut(&mut epoch.active_values).extend(values.as_object().unwrap().clone());
    let (config_publisher, config) = config_channel(epoch);
    let mut extensions = Extensions::new();
    extensions.insert(
        TranscriptHost::new(Arc::clone(pool), home.to_path_buf())
            .with_user_home(home.to_path_buf()),
    );
    FamilyContext::new(ContextParts {
        publisher: Arc::new(BroadcastBrokerPublisher::new(BroadcastBroker::default())),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(Arc::clone(pool)),
        config,
        home: home.to_path_buf(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions,
    })
}

/// The periodic corpus's `process-keeps-its-cursor`: with a page of one, the bound step
/// keeps its cursor between passes, so the second pass reaches the second session.
#[tokio::test]
async fn processing_keeps_its_cursor_across_passes() {
    let entry = NATIVE_STEPS
        .iter()
        .find(|entry| entry.step == PROCESS_STEP)
        .unwrap_or_else(|| panic!("missing native entry for {PROCESS_STEP}"));
    let Some(database) = fixture_database::ready_database() else {
        return;
    };
    let client = connect(database.url()).await;
    seed_world(&client).await;
    let home = tempfile::tempdir().unwrap();
    fs::write(home.path().join("machine_id"), MACHINE.to_string()).unwrap();
    let folder = home.path().join(".claude/projects");
    fs::create_dir_all(&folder).unwrap();
    seed_corrupt(&client, &folder, "f1", 2.0).await;
    seed_corrupt(&client, &folder, "f2", 1.0).await;
    let pool = Arc::new(
        Pool::build(
            database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-processing-cursor-test".into(),
                acquire_timeout: PATIENCE,
            },
        )
        .unwrap(),
    );
    let family = processing_family(
        home.path(),
        &pool,
        json!({"session_lifecycle.transcript_processing_batch_size": 1}),
    );
    let fence = WriteFence::new(DEPLOYMENT, EPOCH);
    let native = (entry.construct)(&NativeContext {
        database_url: database.url(),
        home: home.path(),
        fence: Some(&fence),
        family: Some(&family),
        native_families: None,
        clock: None,
    })
    .expect("construct the processing step");
    let counts =
        |first, second| BTreeMap::from([("f1".to_owned(), first), ("f2".to_owned(), second)]);

    // A corrupt transcript counts once and stays queued.
    let outcome = run(&native).await;
    assert!(outcome.ok, "{:?}", outcome.error);
    assert_eq!(failures(&client).await, counts(1, 0));

    // A pass that restarted at the first page would count f1 twice.
    let outcome = run(&native).await;
    assert!(outcome.ok, "{:?}", outcome.error);
    assert_eq!(failures(&client).await, counts(1, 1));
}
