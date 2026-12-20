//! HOOK-3's hook receipt retention and expired-session hook-effect retirement as native
//! periodic steps: their registration over the worker's slots and one native tick each.
//!
//! The SQL each step runs is pinned in crates/gingress/tests/hook_retention.rs. These tests
//! pin the binding: which worker slot each step overlays, at which cut, and that one tick
//! through the admitted pool and lease fence runs Python's pass.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gobby_core::family::{ConfigEpoch, ContextParts, FamilyContext, config_channel};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::write_fence::WriteFence;
use gobby_daemon::periodic::natives::{NATIVE_STEPS, NativeContext, NativeEntry};
use gobby_daemon::periodic::{NativeOutcome, NativeStop, SegmentSpec, steps};
use tokio::sync::watch;
use tokio_postgres::{Client, NoTls};

use crate::fixture_database;

const RECEIPT_RETENTION: &str = "hook-receipt-retention";
const RETIRE_HOOK_EFFECTS: &str = "retire-hook-effects";
/// HOOK-3's flip (docs/port/map-v2.md:289, D27), as the loop list gives both steps
/// (tests/contracts/periodic/loop_list.json).
const HOOKS_CUT: &str = "CP-WAVE4-CUT";
const DEPLOYMENT: &str = "hook-retention-fixture-deployment";
const EPOCH: i64 = 2;
/// 2026-02-01T00:00:00Z. The retention cutoff is 24 hours earlier, 2026-01-31T00:00:00Z.
const NOW_SECONDS: u64 = 1_769_904_000;
const USER: &str = "6f0c3c1e-4a2b-4c55-9d1e-0b7a2f1e5d01";
const MACHINE: &str = "6f0c3c1e-4a2b-4c55-9d1e-0b7a2f1e5d02";
const PROJECT: &str = "6f0c3c1e-4a2b-4c55-9d1e-0b7a2f1e5d03";
const EXPIRED: &str = "6f0c3c1e-4a2b-4c55-9d1e-0b7a2f1e5de1";
const ACTIVE: &str = "6f0c3c1e-4a2b-4c55-9d1e-0b7a2f1e5da1";

fn fixed_clock() -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(NOW_SECONDS)
}

fn entry(step: &str) -> &'static NativeEntry {
    let mut entries = NATIVE_STEPS.iter().filter(|entry| entry.step == step);
    let entry = entries
        .next()
        .unwrap_or_else(|| panic!("{step} must have a native entry"));
    assert!(
        entries.next().is_none(),
        "exactly one native entry owns {step}"
    );
    entry
}

/// Each step overlays its worker slot once, for the hooks family on a hub, at HOOK-3's cut.
/// Until that cut is active the slot stays the worker's: the static row keeps the step in a
/// Python segment, and the lease binds an overlay only when its family runs Native and its
/// cut is active (crates/gdaemon/src/lifecycle/backend/periodic.rs, `construct`).
#[test]
fn hook_maintenance_overlays_each_worker_slot_once_at_the_hooks_cut() {
    let unbound = NativeContext {
        database_url: "",
        home: Path::new("/unused"),
        fence: None,
        family: None,
        native_families: None,
        clock: None,
    };
    for (group, step) in [
        (RECEIPT_RETENTION, RECEIPT_RETENTION),
        ("session-expire", RETIRE_HOOK_EFFECTS),
    ] {
        let entry = entry(step);
        assert_eq!(entry.group, group, "{step}");
        assert_eq!(entry.family, Some("hooks"), "{step}");
        assert!(entry.hub_only, "{step} binds only on a hub");
        assert!(entry.spec.is_none(), "{step} overlays the existing row");
        assert!(entry.cadence.is_none(), "{step} keeps the row's cadence");
        assert!(entry.cohort.is_none(), "{step} binds independently");
        let cut = entry.cut.as_ref().expect("the step declares its cut");
        assert_eq!(cut.id, HOOKS_CUT, "{step}");
        assert!((cut.active)(HOOKS_CUT, &unbound), "{step} accepts its cut");
        assert!(
            !(cut.active)("CP-WAVE3-CUT", &unbound),
            "{step} accepts no earlier cut"
        );
        assert!(
            (entry.construct)(&unbound).is_err(),
            "{step} needs the lease fence and the shared pool"
        );

        let rows: Vec<_> = steps::groups()
            .into_iter()
            .filter(|row| row.group == group)
            .collect();
        let [row] = rows.as_slice() else {
            panic!("expected one worker row for {group}, got {}", rows.len());
        };
        let python: Vec<&str> = row
            .segments
            .iter()
            .filter_map(|segment| match segment {
                SegmentSpec::Python { steps } => Some(steps),
                SegmentSpec::Native { .. } => None,
            })
            .flatten()
            .map(String::as_str)
            .collect();
        assert!(
            python.contains(&step),
            "{step} stays a worker step in {group} until its overlay binds"
        );
    }
    let retention = steps::groups()
        .into_iter()
        .find(|row| row.group == RECEIPT_RETENTION)
        .expect("the receipt retention row");
    assert!(retention.hub_only);
    assert_eq!(retention.cadence.first_run, Duration::ZERO);
    assert_eq!(retention.cadence.next, Duration::from_secs(3600));
}

async fn connect(url: &str) -> (Client, tokio::task::JoinHandle<()>) {
    let (client, connection) = tokio_postgres::connect(url, NoTls)
        .await
        .expect("connect to the isolated database");
    let task = tokio::spawn(async move {
        connection.await.expect("the fixture connection");
    });
    (client, task)
}

async fn seed_deployment(client: &Client) {
    client
        .execute(
            "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
             VALUES ($1, $2, 'fixture-signing-placeholder')",
            &[&DEPLOYMENT, &EPOCH],
        )
        .await
        .expect("seed the deployment");
}

fn fixture_family(database_url: &str, fence: &WriteFence) -> FamilyContext {
    let pool = Pool::build(
        database_url,
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-hook-retention-fixture".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )
    .expect("construct the fixture's shared pool")
    .with_fence(fence.clone());
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    FamilyContext::new(ContextParts {
        publisher: FamilyContext::unconfigured().publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(Arc::new(pool)),
        config,
        home: Default::default(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions: Default::default(),
    })
}

/// One tick of `step` through the admitted pool and lease fence, at the fixed clock.
async fn tick(database_url: &str, step: &str) -> NativeOutcome {
    let fence = WriteFence::new(DEPLOYMENT, EPOCH);
    let family = fixture_family(database_url, &fence);
    let context = NativeContext {
        database_url: "invalid database URL",
        home: family.home(),
        fence: Some(&fence),
        family: Some(&family),
        native_families: None,
        clock: Some(fixed_clock),
    };
    let native = (entry(step).construct)(&context)
        .expect("construct the step from the admitted pool, never the raw URL");
    let (_stop, receiver) = watch::channel(false);
    native.run(NativeStop(receiver)).await
}

/// A native tick deletes what Python's `prune_hook_receipts` deletes
/// (src/gobby/storage/hook_receipts.py:404-448): settled receipts and any `live-` receipt, and
/// budgets, last moved strictly before the 24-hour cutoff. A row exactly at the cutoff stays,
/// as Python's `transition_at < %s` and `updated_at < %s` keep it (hook_receipts.py:426,
/// :439). Prepared and released spool receipts stay whatever their age.
#[tokio::test]
async fn a_native_tick_prunes_receipts_past_retention_and_keeps_the_rest() {
    let Some(database) = fixture_database::ready_database() else {
        return;
    };
    let (client, task) = connect(database.url()).await;
    seed_deployment(&client).await;
    client
        .batch_execute(&format!(
            "INSERT INTO hook_receipt_effects
               (receipt_id, original_envelope_id, current_envelope_id, session_id, state, transition_at)
             SELECT gen_random_uuid(), envelope, envelope, '{ACTIVE}', state, at::timestamptz
             FROM (VALUES
               ('n-acknowledged-past', 'acknowledged', '2026-01-30 23:59:59+00'),
               ('n-terminal-past', 'terminal-undelivered', '2026-01-30 23:59:59+00'),
               ('live-prepared-past', 'prepared', '2026-01-30 23:59:59+00'),
               ('n-prepared-past', 'prepared', '2026-01-30 23:59:59+00'),
               ('n-released-past', 'released', '2026-01-30 23:59:59+00'),
               ('n-acknowledged-boundary', 'acknowledged', '2026-01-31 00:00:00+00'),
               ('n-acknowledged-fresh', 'acknowledged', '2026-01-31 23:00:00+00')
             ) AS seed(envelope, state, at);
             INSERT INTO hook_force_continue_budgets (session_id, execution_num, count, updated_at)
             VALUES ('{ACTIVE}', 1, 1, '2026-01-30 23:59:59+00'),
                    ('{ACTIVE}', 2, 1, '2026-01-31 00:00:00+00');"
        ))
        .await
        .expect("seed the receipts and budgets");

    let outcome = tick(database.url(), RECEIPT_RETENTION).await;
    assert!(outcome.ok, "{:?}", outcome.error);

    let remaining: Vec<String> = client
        .query(
            "SELECT original_envelope_id FROM hook_receipt_effects ORDER BY original_envelope_id",
            &[],
        )
        .await
        .expect("read the receipts")
        .into_iter()
        .map(|row| row.get(0))
        .collect();
    assert_eq!(
        remaining,
        [
            "n-acknowledged-boundary",
            "n-acknowledged-fresh",
            "n-prepared-past",
            "n-released-past",
        ],
        "settled and live receipts past retention go; spool, boundary and fresh receipts stay"
    );
    let budgets: Vec<i32> = client
        .query(
            "SELECT execution_num FROM hook_force_continue_budgets ORDER BY execution_num",
            &[],
        )
        .await
        .expect("read the budgets")
        .into_iter()
        .map(|row| row.get(0))
        .collect();
    assert_eq!(
        budgets,
        [2],
        "the budget past retention goes; the boundary one stays"
    );
    drop(client);
    task.await.expect("the fixture connection task");
}

/// A native tick does what Python's `retire_expired_session_hook_effects` does
/// (src/gobby/storage/hook_receipts.py:385-401): an expired session's prepared and released
/// receipts become terminal-undelivered at the tick's clock and its budgets are deleted. Its
/// settled receipt, and a live session's receipts and budgets, stay as they are.
#[tokio::test]
async fn a_native_tick_retires_only_expired_sessions_hook_effects() {
    let Some(database) = fixture_database::ready_database() else {
        return;
    };
    let (client, task) = connect(database.url()).await;
    seed_deployment(&client).await;
    client
        .batch_execute(&format!(
            "INSERT INTO users (id, email, name, password_hash)
             VALUES ('{USER}', 'hook-retention@gobby.local', 'Hook Retention', 'unused');
             INSERT INTO machines (id, owner_user_id) VALUES ('{MACHINE}', '{USER}');
             INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'hook retention fixture');
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, status)
             VALUES ('{EXPIRED}', 'hook-retention-expired', '{MACHINE}', 'claude', '{PROJECT}', 'expired'),
                    ('{ACTIVE}', 'hook-retention-active', '{MACHINE}', 'claude', '{PROJECT}', 'active');
             INSERT INTO hook_receipt_effects
               (receipt_id, original_envelope_id, current_envelope_id, session_id, state, transition_at)
             SELECT gen_random_uuid(), envelope, envelope, session::uuid, state,
                    '2026-01-31 12:00:00+00'::timestamptz
             FROM (VALUES
               ('n-expired-prepared', '{EXPIRED}', 'prepared'),
               ('n-expired-released', '{EXPIRED}', 'released'),
               ('n-expired-acknowledged', '{EXPIRED}', 'acknowledged'),
               ('n-active-prepared', '{ACTIVE}', 'prepared')
             ) AS seed(envelope, session, state);
             INSERT INTO hook_force_continue_budgets (session_id, execution_num, count, updated_at)
             VALUES ('{EXPIRED}', 1, 1, '2026-01-31 12:00:00+00'),
                    ('{EXPIRED}', 2, 1, '2026-01-31 12:00:00+00'),
                    ('{ACTIVE}', 1, 1, '2026-01-31 12:00:00+00');"
        ))
        .await
        .expect("seed the sessions, receipts and budgets");

    let outcome = tick(database.url(), RETIRE_HOOK_EFFECTS).await;
    assert!(outcome.ok, "{:?}", outcome.error);

    let receipts: Vec<(String, String, bool)> = client
        .query(
            "SELECT original_envelope_id, state, transition_at = '2026-02-01 00:00:00+00'
             FROM hook_receipt_effects ORDER BY original_envelope_id",
            &[],
        )
        .await
        .expect("read the receipts")
        .into_iter()
        .map(|row| (row.get(0), row.get(1), row.get(2)))
        .collect();
    let receipt = |envelope: &str, state: &str, at_tick: bool| {
        (envelope.to_owned(), state.to_owned(), at_tick)
    };
    assert_eq!(
        receipts,
        [
            receipt("n-active-prepared", "prepared", false),
            receipt("n-expired-acknowledged", "acknowledged", false),
            receipt("n-expired-prepared", "terminal-undelivered", true),
            receipt("n-expired-released", "terminal-undelivered", true),
        ],
        "only the expired session's spool receipts terminalize, at the tick's clock"
    );
    let budgets: Vec<String> = client
        .query(
            "SELECT session_id::text FROM hook_force_continue_budgets ORDER BY session_id",
            &[],
        )
        .await
        .expect("read the budgets")
        .into_iter()
        .map(|row| row.get(0))
        .collect();
    assert_eq!(
        budgets,
        [ACTIVE],
        "only the expired session's budgets retire"
    );
    drop(client);
    task.await.expect("the fixture connection task");
}
