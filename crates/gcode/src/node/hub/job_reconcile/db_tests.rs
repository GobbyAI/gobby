use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_test_support::database::{RunDatabase, start_run_database};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use postgres::Client;
use serde_json::{Value, json};

use super::*;

const MACHINE: &str = "3c7e9d14-5b2a-4f86-a0d1-9e8f7a6b5c42";

fn run_database() -> RunDatabase {
    let base = database_url_for_tests().expect("isolated DATABASE_URL");
    let guard = check_test_hub(Some(&base), &|name| std::env::var(name).ok(), None)
        .expect("guarded test hub");
    let run = start_run_database(&guard).expect("run database");
    let mut conn = connect_readwrite_without_grant(run.url()).expect("fixture database");
    gobby_core::schema::SchemaRunner::new(&mut conn, "public")
        .expect("schema runner")
        .with_catalog_lock_wait(
            gobby_core::schema::SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
            gobby_core::schema::SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
        )
        .apply()
        .expect("apply schema");
    run
}

/// Seeds the hub machine and one indexed project; returns the project id.
fn seed_project(conn: &mut Client) -> String {
    let project: String = conn
        .query_one(
            "INSERT INTO projects (id, name) VALUES (gen_random_uuid(), 'reconcile receipt fixture')
             RETURNING id::text",
            &[],
        )
        .expect("registry project")
        .get(0);
    conn.execute(
        "WITH owner AS (
            INSERT INTO users (id, email, name, password_hash)
            VALUES (gen_random_uuid(), 'reconcile-receipt@example.invalid', 'Fixture user', 'unused')
            RETURNING id
         ) INSERT INTO machines (id, hostname, owner_user_id)
           SELECT $1::text::uuid, 'reconcile-receipt-fixture', id FROM owner",
        &[&MACHINE],
    )
    .expect("hub machine");
    conn.execute(
        "INSERT INTO code_indexed_projects (id) VALUES ($1::text::uuid)",
        &[&project],
    )
    .expect("index project");
    project
}

fn receipt(project: &str) -> NightlyReconcileReceipt {
    NightlyReconcileReceipt {
        run_id: "nightly-42".into(),
        project_id: project.to_owned(),
        mode: MODE_APPLY,
        digest: Some("sha256:abc".into()),
        class_counts: json!({
            "points_scanned": 3,
            "pg_symbols": 4,
            "orphans": {"stale_symbol": 1},
            "missing": {},
        }),
        outcome: OUTCOME_FAILED,
        retries: 2,
        error: Some("apply: gcode did not report a complete apply".into()),
        started_at: "2026-12-18T06:00:00.000001+00:00".into(),
        finished_at: "2026-12-18T06:00:05.250000+00:00".into(),
    }
}

#[test]
fn a_receipt_row_keeps_every_field() {
    let run = run_database();
    let mut conn = connect_readwrite_without_grant(run.url()).expect("fixture database");
    let project = seed_project(&mut conn);
    let written = receipt(&project);

    record_receipt(&mut conn, MACHINE, &written).expect("record receipt");

    let row = conn
        .query_one(
            "SELECT machine_id::text, run_id, project_id::text, mode, digest,
                    class_counts::text, outcome, retries, error,
                    started_at = $1::text::timestamptz, finished_at = $2::text::timestamptz
               FROM code_index_reconcile_receipts",
            &[&written.started_at, &written.finished_at],
        )
        .expect("one receipt row");
    assert_eq!(row.get::<_, String>(0), MACHINE);
    assert_eq!(row.get::<_, String>(1), "nightly-42");
    assert_eq!(row.get::<_, String>(2), project);
    assert_eq!(row.get::<_, String>(3), MODE_APPLY);
    assert_eq!(
        row.get::<_, Option<String>>(4).as_deref(),
        Some("sha256:abc")
    );
    let counts: Value = serde_json::from_str(&row.get::<_, String>(5)).expect("jsonb object");
    assert_eq!(counts, written.class_counts);
    assert_eq!(row.get::<_, String>(6), OUTCOME_FAILED);
    assert_eq!(row.get::<_, i32>(7), 2);
    assert_eq!(
        row.get::<_, Option<String>>(8).as_deref(),
        Some("apply: gcode did not report a complete apply")
    );
    assert!(row.get::<_, bool>(9), "started_at round-trips");
    assert!(row.get::<_, bool>(10), "finished_at round-trips");
}

#[test]
fn a_dry_run_receipt_without_a_digest_records_nulls() {
    let run = run_database();
    let mut conn = connect_readwrite_without_grant(run.url()).expect("fixture database");
    let project = seed_project(&mut conn);
    let written = NightlyReconcileReceipt {
        mode: MODE_DRY_RUN,
        digest: None,
        class_counts: json!({}),
        outcome: OUTCOME_COMPLETED,
        retries: 0,
        error: None,
        ..receipt(&project)
    };

    record_receipt(&mut conn, MACHINE, &written).expect("record receipt");

    let row = conn
        .query_one(
            "SELECT mode, digest, class_counts::text, outcome, retries, error
               FROM code_index_reconcile_receipts WHERE run_id = 'nightly-42'",
            &[],
        )
        .expect("one receipt row");
    assert_eq!(row.get::<_, String>(0), MODE_DRY_RUN);
    assert_eq!(row.get::<_, Option<String>>(1), None);
    assert_eq!(row.get::<_, String>(2), "{}");
    assert_eq!(row.get::<_, String>(3), OUTCOME_COMPLETED);
    assert_eq!(row.get::<_, i32>(4), 0);
    assert_eq!(row.get::<_, Option<String>>(5), None);
}

#[test]
fn a_second_receipt_for_the_same_run_and_project_is_refused() {
    let run = run_database();
    let mut conn = connect_readwrite_without_grant(run.url()).expect("fixture database");
    let project = seed_project(&mut conn);
    let written = receipt(&project);
    record_receipt(&mut conn, MACHINE, &written).expect("first receipt");

    let second = record_receipt(&mut conn, MACHINE, &written);

    assert!(
        second.is_err(),
        "the run key admits one receipt per project"
    );
    let count: i64 = conn
        .query_one("SELECT count(*) FROM code_index_reconcile_receipts", &[])
        .expect("receipt count")
        .get(0);
    assert_eq!(count, 1);
}
