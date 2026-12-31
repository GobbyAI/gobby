use std::fs::{self, File};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_ingress::maintenance::{
    DirectoryPrune, ReceiptPrune, prune_hook_receipts, prune_inbox_temps, prune_processed_markers,
    prune_quarantine, prune_thread_hosts,
};
use gobby_test_support::database::{RunDatabase, start_run_database};
use gobby_test_support::hub_guard::{GuardMode, check_test_hub, database_url_for_tests};

const DAY: Duration = Duration::from_secs(86_400);
const HOUR: Duration = Duration::from_secs(3_600);
const SECOND: Duration = Duration::from_secs(1);
const NOW: &str = "2026-02-01T00:00:00Z";

fn touch(path: &Path, modified: SystemTime) -> Result<()> {
    File::create(path)?.set_modified(modified)?;
    Ok(())
}

#[test]
fn retention_boundaries_match_fake_clock() -> Result<()> {
    let now = UNIX_EPOCH + Duration::from_secs(1_769_904_000);
    let markers = tempfile::tempdir()?;
    let temps = tempfile::tempdir()?;
    let quarantine = tempfile::tempdir()?;

    let old_marker = markers.path().join("n-1-old.json");
    let cutoff_marker = markers.path().join("n-2-cutoff.json");
    touch(&old_marker, now - DAY - SECOND)?;
    touch(&cutoff_marker, now - DAY)?;

    let old_temp = temps.path().join("n-1-old.tmp");
    let cutoff_temp = temps.path().join("n-2-cutoff.tmp");
    touch(&old_temp, now - HOUR - SECOND)?;
    touch(&cutoff_temp, now - HOUR)?;

    let old_payload = quarantine.path().join("n-1-old.json");
    let old_sidecar = quarantine.path().join("n-1-old.json.meta.json");
    let cutoff_payload = quarantine.path().join("n-2-cutoff.json");
    let cutoff_sidecar = quarantine.path().join("n-2-cutoff.json.meta.json");
    touch(&old_payload, now)?;
    touch(&cutoff_payload, now - DAY - SECOND)?;
    fs::write(&old_sidecar, r#"{"quarantined_at":"2026-01-30T23:59:59Z"}"#)?;
    fs::write(
        &cutoff_sidecar,
        r#"{"quarantined_at":"2026-01-31T00:00:00Z"}"#,
    )?;

    let marker_result = prune_processed_markers(markers.path(), now, 1);
    let temp_result = prune_inbox_temps(temps.path(), now, 1);
    let quarantine_result = prune_quarantine(quarantine.path(), now, 4);

    let one_old = DirectoryPrune {
        examined: 2,
        deleted: 1,
        truncated: false,
    };
    assert_eq!(
        (marker_result, temp_result, quarantine_result),
        (
            DirectoryPrune { ..one_old },
            one_old,
            DirectoryPrune {
                examined: 4,
                deleted: 2,
                truncated: false
            },
        ),
        "only entries strictly older than their retention cutoff are pruned"
    );
    assert!(cutoff_marker.try_exists()? && cutoff_temp.try_exists()?);
    assert!(cutoff_payload.try_exists()? && cutoff_sidecar.try_exists()?);
    assert!(!old_marker.try_exists()? && !old_temp.try_exists()?);
    assert!(!old_payload.try_exists()? && !old_sidecar.try_exists()?);
    Ok(())
}

fn test_database() -> Result<RunDatabase> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|key| std::env::var(key).ok(), None)?;
    anyhow::ensure!(
        guard.mode == GuardMode::TestHub,
        "use the isolated test hub"
    );
    Ok(start_run_database(&guard)?)
}

fn pool(database: &RunDatabase) -> Result<Pool> {
    Ok(Pool::build(
        database.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-hook-retention-test".to_owned(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?)
}

fn fixed_now() -> Result<DateTime<Utc>> {
    NOW.parse().context("parse fixed retention clock")
}

#[test]
fn expiry_does_not_prune_live_codex_owner() -> Result<()> {
    let database = test_database()?;
    let mut admin = connect_readwrite_without_grant(database.url())?;
    admin.batch_execute(
        "CREATE TABLE sessions (machine_id text, external_id text, source text, session_type text, status text);
         CREATE TABLE codex_thread_hosts (machine_id text, external_id text, host_pid integer,
            host_create_time double precision, seen_at timestamptz, PRIMARY KEY (machine_id, external_id));
         GRANT SELECT ON sessions TO gobby_daemon_runtime;
         GRANT SELECT, DELETE ON codex_thread_hosts TO gobby_daemon_runtime;
         INSERT INTO sessions VALUES ('machine-a', 'live', 'codex', 'terminal', 'waiting'),
            ('machine-b', 'foreign', 'codex', 'terminal', 'active'),
            ('machine-a', 'ended', 'codex', 'terminal', 'completed');
         INSERT INTO codex_thread_hosts VALUES
            ('machine-a', 'live', 21, 1, '2026-01-24 23:59:59+00'),
            ('machine-a', 'foreign', 22, 1, '2026-01-24 23:59:59+00'),
            ('machine-a', 'ended', 23, 1, '2026-01-24 23:59:59+00'),
            ('machine-a', 'cutoff', 24, 1, '2026-01-25 00:00:00+00');",
    )?;

    let pool = pool(&database)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let deleted = runtime.block_on(prune_thread_hosts(&pool, fixed_now()?))?;
    let retained: Vec<String> = admin
        .query(
            "SELECT external_id FROM codex_thread_hosts ORDER BY external_id",
            &[],
        )?
        .into_iter()
        .map(|row| row.get(0))
        .collect();

    assert_eq!(
        (deleted, retained),
        (2, vec!["cutoff".to_owned(), "live".to_owned()]),
        "an old host with a matching live Codex owner survives alongside the exact-cutoff host"
    );
    Ok(())
}

#[test]
fn retention_preserves_unsettled_receipts_and_claims() -> Result<()> {
    let database = test_database()?;
    let mut admin = connect_readwrite_without_grant(database.url())?;
    admin.batch_execute(
        "CREATE TABLE hook_receipt_effects (receipt_id uuid PRIMARY KEY,
           original_envelope_id text, transition_at timestamptz, state text);
         CREATE TABLE hook_force_continue_budgets (session_id uuid,
           execution_num integer, updated_at timestamptz, PRIMARY KEY(session_id, execution_num));
         GRANT SELECT, DELETE ON hook_receipt_effects, hook_force_continue_budgets TO gobby_daemon_runtime;
         INSERT INTO hook_receipt_effects VALUES
           ('00000000-0000-4000-8000-000000000001', 'n-1-prepared', '2026-01-30 23:59:56+00', 'prepared'),
           ('00000000-0000-4000-8000-000000000002', 'n-2-released', '2026-01-30 23:59:57+00', 'released'),
           ('00000000-0000-4000-8000-000000000003', 'n-3-terminal', '2026-01-30 23:59:58+00', 'acknowledged'),
           ('00000000-0000-4000-8000-000000000004', 'live-4-stale', '2026-01-30 23:59:59+00', 'prepared'),
           ('00000000-0000-4000-8000-000000000005', 'n-5-cutoff', '2026-01-31 00:00:00+00', 'terminal-undelivered');
         INSERT INTO hook_force_continue_budgets VALUES
           ('00000000-0000-4000-8000-000000000011', 1, '2026-01-30 23:59:59+00'),
           ('00000000-0000-4000-8000-000000000011', 2, '2026-01-31 00:00:00+00');",
    )?;
    let inbox = tempfile::tempdir()?;
    let claim = inbox.path().join("n-1-prepared.claimed.tmp");
    let orphan = inbox.path().join("n-2-orphan.tmp");
    let clock = UNIX_EPOCH + Duration::from_secs(1_769_904_000);
    touch(&claim, clock - DAY)?;
    touch(&orphan, clock - DAY)?;

    let pool = pool(&database)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let now = fixed_now()?;
    let first = runtime.block_on(prune_hook_receipts(&pool, now, 1))?;
    let second = runtime.block_on(prune_hook_receipts(&pool, now, 3))?;
    let retained: Vec<String> = admin
        .query(
            "SELECT original_envelope_id FROM hook_receipt_effects ORDER BY receipt_id",
            &[],
        )?
        .into_iter()
        .map(|row| row.get(0))
        .collect();
    let budgets: Vec<i32> = admin
        .query(
            "SELECT execution_num FROM hook_force_continue_budgets ORDER BY execution_num",
            &[],
        )?
        .into_iter()
        .map(|row| row.get(0))
        .collect();
    let files = prune_inbox_temps(inbox.path(), clock, 2);

    assert_eq!(
        (
            first,
            second,
            retained,
            budgets,
            files.deleted,
            claim.try_exists()?,
            orphan.try_exists()?
        ),
        (
            ReceiptPrune {
                deleted: 1,
                budgets_deleted: 1,
                truncated: true
            },
            ReceiptPrune {
                deleted: 1,
                budgets_deleted: 0,
                truncated: false
            },
            ["n-1-prepared", "n-2-released", "n-5-cutoff"]
                .map(str::to_owned)
                .to_vec(),
            vec![2],
            1,
            true,
            false,
        ),
        "pruning keeps recoverable spool state while removing stale terminal and live-delivery state"
    );
    Ok(())
}

#[test]
fn startup_marks_and_workflow_audit_prune_strictly_before_cutoff() -> Result<()> {
    let database = test_database()?;
    let mut admin = connect_readwrite_without_grant(database.url())?;
    admin.batch_execute(
        "CREATE TABLE session_startup_marks (machine_id text, source text, external_id text,
            created_at timestamptz, PRIMARY KEY (machine_id, source, external_id));
         CREATE TABLE workflow_audit_log (id integer PRIMARY KEY, \"timestamp\" timestamptz);
         GRANT SELECT, DELETE ON session_startup_marks, workflow_audit_log TO gobby_daemon_runtime;
         INSERT INTO session_startup_marks VALUES
            ('machine-a', 'codex', 'old', '2026-01-24 23:59:59+00'),
            ('machine-a', 'codex', 'cutoff', '2026-01-25 00:00:00+00');
         INSERT INTO workflow_audit_log VALUES
            (1, '2026-01-28 23:59:59+00'),
            (2, '2026-01-29 00:00:00+00'),
            (3, '2026-01-24 23:59:59+00');",
    )?;

    let pool = pool(&database)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let now = fixed_now()?;
    let marks = runtime.block_on(gobby_ingress::maintenance::prune_startup_marks(&pool, now))?;
    let audit = runtime.block_on(gobby_ingress::maintenance::prune_workflow_audit(
        &pool, now, 3,
    ))?;
    let retained_marks: Vec<String> = admin
        .query("SELECT external_id FROM session_startup_marks", &[])?
        .into_iter()
        .map(|row| row.get(0))
        .collect();
    let retained_audit: Vec<i32> = admin
        .query("SELECT id FROM workflow_audit_log ORDER BY id", &[])?
        .into_iter()
        .map(|row| row.get(0))
        .collect();

    assert_eq!(
        (marks, audit, retained_marks, retained_audit),
        (1, 2, vec!["cutoff".to_owned()], vec![2]),
        "startup marks keep seven days and audit keeps its configured days, cutoff inclusive"
    );
    Ok(())
}

#[test]
fn expired_session_retirement_terminalizes_spool_and_retires_budgets() -> Result<()> {
    let database = test_database()?;
    let mut admin = connect_readwrite_without_grant(database.url())?;
    admin.batch_execute(
        "CREATE TABLE sessions (id uuid PRIMARY KEY, status text);
         CREATE TABLE hook_receipt_effects (receipt_id uuid PRIMARY KEY, session_id uuid,
           state text, transition_at timestamptz);
         CREATE TABLE hook_force_continue_budgets (session_id uuid,
           execution_num integer, updated_at timestamptz, PRIMARY KEY(session_id, execution_num));
         GRANT SELECT ON sessions TO gobby_daemon_runtime;
         GRANT SELECT, UPDATE, DELETE ON hook_receipt_effects, hook_force_continue_budgets
           TO gobby_daemon_runtime;
         INSERT INTO sessions VALUES
           ('00000000-0000-4000-8000-0000000000e1', 'expired'),
           ('00000000-0000-4000-8000-0000000000a1', 'active');
         INSERT INTO hook_receipt_effects VALUES
           ('00000000-0000-4000-8000-000000000001', '00000000-0000-4000-8000-0000000000e1',
            'prepared', '2026-01-31 12:00:00+00'),
           ('00000000-0000-4000-8000-000000000002', '00000000-0000-4000-8000-0000000000e1',
            'released', '2026-01-31 12:00:00+00'),
           ('00000000-0000-4000-8000-000000000003', '00000000-0000-4000-8000-0000000000e1',
            'acknowledged', '2026-01-31 12:00:00+00'),
           ('00000000-0000-4000-8000-000000000004', '00000000-0000-4000-8000-0000000000a1',
            'prepared', '2026-01-31 12:00:00+00');
         INSERT INTO hook_force_continue_budgets VALUES
           ('00000000-0000-4000-8000-0000000000e1', 1, '2026-01-31 12:00:00+00'),
           ('00000000-0000-4000-8000-0000000000e1', 2, '2026-01-31 12:00:00+00'),
           ('00000000-0000-4000-8000-0000000000a1', 1, '2026-01-31 12:00:00+00');",
    )?;

    let pool = pool(&database)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let retired = runtime.block_on(
        gobby_ingress::maintenance::retire_expired_session_hook_effects(&pool, fixed_now()?),
    )?;
    let receipts: Vec<(String, bool)> = admin
        .query(
            "SELECT state, transition_at = '2026-02-01 00:00:00+00'
             FROM hook_receipt_effects ORDER BY receipt_id",
            &[],
        )?
        .into_iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();
    let budgets: i64 = admin
        .query_one("SELECT count(*) FROM hook_force_continue_budgets", &[])?
        .get(0);

    let terminal = ("terminal-undelivered".to_owned(), true);
    assert_eq!(
        (retired, receipts, budgets),
        (
            2,
            vec![
                terminal.clone(),
                terminal,
                ("acknowledged".to_owned(), false),
                ("prepared".to_owned(), false),
            ],
            1,
        ),
        "only an expired session's spool receipts terminalize at now and its budgets retire"
    );
    Ok(())
}

#[test]
fn workflow_audit_retention_beyond_timestamp_range_deletes_nothing() -> Result<()> {
    let database = test_database()?;
    let mut admin = connect_readwrite_without_grant(database.url())?;
    admin.batch_execute(
        "CREATE TABLE workflow_audit_log (id integer PRIMARY KEY, \"timestamp\" timestamptz);
         GRANT SELECT, DELETE ON workflow_audit_log TO gobby_daemon_runtime;
         INSERT INTO workflow_audit_log VALUES (1, '2000-01-01 00:00:00+00');",
    )?;

    let pool = pool(&database)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let now = fixed_now()?;
    // u32::MAX overflows chrono; 3,000,000 days stays in chrono's range but reaches BC, a
    // spelling PostgreSQL's timestamptz input refuses.
    let deleted = [u32::MAX, 3_000_000]
        .map(|days| {
            runtime.block_on(gobby_ingress::maintenance::prune_workflow_audit(
                &pool, now, days,
            ))
        })
        .into_iter()
        .collect::<anyhow::Result<Vec<u64>>>()?;
    let retained: i64 = admin
        .query_one("SELECT count(*) FROM workflow_audit_log", &[])?
        .get(0);

    assert_eq!(
        (deleted, retained),
        (vec![0, 0], 1),
        "a retention reaching past the timestamp range deletes nothing and does not fail"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn quarantine_prune_stays_with_the_open_directory() -> Result<()> {
    use gobby_ingress::inbox::retention::QuarantineDirectory;

    let home = tempfile::tempdir()?;
    let now = UNIX_EPOCH + Duration::from_secs(1_769_904_000);
    let inbox = home.path().join("hooks/inbox");
    let path = inbox.join("quarantine");
    let previous = inbox.join("previous");
    let name = "n-1-old.json";
    fs::create_dir_all(&path)?;
    touch(&path.join(name), now - DAY - SECOND)?;
    let opened = QuarantineDirectory::open(&path)?;
    fs::rename(&path, &previous)?;
    fs::create_dir(&path)?;
    touch(&path.join(name), now - DAY - SECOND)?;

    let result = opened.prune(now, DAY, 10, 64 * 1024, || false)?;

    assert_eq!(result.deleted, 1);
    assert!(!previous.join(name).try_exists()?);
    assert!(path.join(name).try_exists()?);
    Ok(())
}

#[cfg(unix)]
#[test]
fn quarantine_prune_ignores_oversize_sidecars_and_preserves_orphan_expiry() -> Result<()> {
    use gobby_ingress::inbox::retention::QuarantineDirectory;

    let home = tempfile::tempdir()?;
    let dir = home.path().join("hooks/inbox/quarantine");
    fs::create_dir_all(&dir)?;
    let now = UNIX_EPOCH + Duration::from_secs(1_769_904_000);
    let payload = dir.join("n-1-fresh.json");
    let meta = dir.join("n-1-fresh.json.meta.json");
    let orphan = dir.join("n-2-orphan.json");
    let legacy_orphan = dir.join("n-3-orphan.meta.json");
    touch(&payload, now)?;
    let old_metadata = r#"{"quarantined_at":"2026-01-30T23:59:59Z"}"#;
    fs::write(&meta, format!("{old_metadata}{:128}", ""))?;
    touch(&orphan, now - DAY - SECOND)?;
    touch(&legacy_orphan, now - DAY - SECOND)?;

    let result = QuarantineDirectory::open(&dir)?.prune(now, DAY, 10, 128, || false)?;

    assert_eq!(result.deleted, 2);
    assert!(payload.try_exists()? && meta.try_exists()?);
    assert!(!orphan.try_exists()?);
    assert!(!legacy_orphan.try_exists()?);
    Ok(())
}
