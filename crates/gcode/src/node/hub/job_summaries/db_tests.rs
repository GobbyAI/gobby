use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_test_support::database::{RunDatabase, start_run_database};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use postgres::Client;

use super::*;

const MACHINE: &str = "5d0c3e6a-8f21-4b7e-9a43-2c1f7e9b8d14";
const OTHER_MACHINE: &str = "b7e41f09-3a6d-4c25-8e1b-6f9d2a0c4e73";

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

fn seed_machine(conn: &mut Client, machine: &str, email: &str) {
    conn.execute(
        "WITH owner AS (
            INSERT INTO users (id, email, name, password_hash)
            VALUES (gen_random_uuid(), $2, 'Fixture user', 'unused') RETURNING id
         ) INSERT INTO machines (id, hostname, owner_user_id)
           SELECT $1::text::uuid, 'summary-fixture', id FROM owner",
        &[&machine, &email],
    )
    .expect("hub machine");
}

fn seed_project(conn: &mut Client, machines: &[&str]) -> String {
    let project: String = conn
        .query_one(
            "INSERT INTO projects (id, name) VALUES (gen_random_uuid(), 'summary fixture ' || gen_random_uuid())
             RETURNING id::text",
            &[],
        )
        .expect("registry project")
        .get(0);
    conn.execute(
        "INSERT INTO code_indexed_projects (id) VALUES ($1::text::uuid)",
        &[&project],
    )
    .expect("index project");
    for machine in machines {
        conn.execute(
            "INSERT INTO code_indexed_project_states (machine_id, project_id, root_path)
             VALUES ($1::text::uuid, $2::text::uuid, '/fixture/checkout')",
            &[machine, &project],
        )
        .expect("hub selector");
    }
    project
}

fn seed_file(conn: &mut Client, project: &str, path: &str, hash: &str, machine: Option<&str>) {
    conn.execute(
        "INSERT INTO code_indexed_files (id, project_id, file_path, language, content_hash)
         VALUES (gen_random_uuid(), $1::text::uuid, $2, 'python', $3)",
        &[&project, &path, &hash],
    )
    .expect("content version");
    if let Some(machine) = machine {
        conn.execute(
            "INSERT INTO code_indexed_file_states (machine_id, project_id, file_path, content_hash)
             VALUES ($1::text::uuid, $2::text::uuid, $3, $4)",
            &[&machine, &project, &path, &hash],
        )
        .expect("file state");
    }
}

struct Row<'a> {
    project: &'a str,
    file: &'a str,
    file_hash: &'a str,
    name: &'a str,
    kind: &'a str,
    summary: Option<&'a str>,
    attempted_ago_seconds: Option<i32>,
    updated_ago_seconds: i32,
}

fn seed_symbol(conn: &mut Client, row: &Row<'_>) -> String {
    conn.query_one(
        "INSERT INTO code_symbols
            (id, project_id, file_path, name, qualified_name, kind, language, byte_start,
             byte_end, line_start, line_end, signature, file_content_hash, content_hash,
             summary, summary_attempted_at, updated_at)
         VALUES
            (gen_random_uuid(), $1::text::uuid, $2, $3, $3, $4, 'python', 0, 10, 4, 12,
             'sig ' || $3, $5, 'body-' || $3, $6,
             now() - make_interval(secs => $7::int),
             now() - make_interval(secs => $8::int))
         RETURNING id::text",
        &[
            &row.project,
            &row.file,
            &row.name,
            &row.kind,
            &row.file_hash,
            &row.summary,
            &row.attempted_ago_seconds,
            &row.updated_ago_seconds,
        ],
    )
    .expect("symbol")
    .get(0)
}

fn row<'a>(project: &'a str, file: &'a str, file_hash: &'a str, name: &'a str) -> Row<'a> {
    Row {
        project,
        file,
        file_hash,
        name,
        kind: "function",
        summary: None,
        attempted_ago_seconds: None,
        updated_ago_seconds: 0,
    }
}

fn summary_state(conn: &mut Client, id: &str) -> (Option<String>, bool) {
    let row = conn
        .query_one(
            "SELECT summary, summary_attempted_at IS NOT NULL FROM code_symbols
             WHERE id = $1::text::uuid",
            &[&id],
        )
        .expect("symbol state");
    (row.get(0), row.get(1))
}

#[test]
fn pending_symbols_follow_python_filters_and_order() {
    let run = run_database();
    let mut conn = connect_readwrite_without_grant(run.url()).expect("fixture database");
    seed_machine(&mut conn, MACHINE, "summary-a@example.invalid");
    seed_machine(&mut conn, OTHER_MACHINE, "summary-b@example.invalid");
    let project = seed_project(&mut conn, &[MACHINE, OTHER_MACHINE]);
    let other_project = seed_project(&mut conn, &[MACHINE]);
    seed_file(&mut conn, &project, "a.py", "h1", Some(MACHINE));
    seed_file(&mut conn, &project, "a.py", "h0", None);
    seed_file(&mut conn, &project, "b.py", "h2", Some(MACHINE));
    seed_file(&mut conn, &project, "c.py", "h3", Some(OTHER_MACHINE));
    seed_file(&mut conn, &other_project, "a.py", "h1", Some(MACHINE));

    let newest = seed_symbol(
        &mut conn,
        &Row {
            kind: "method",
            ..row(&project, "a.py", "h1", "newest")
        },
    );
    let older = seed_symbol(
        &mut conn,
        &Row {
            updated_ago_seconds: 3600,
            ..row(&project, "a.py", "h1", "older")
        },
    );
    let retried = seed_symbol(
        &mut conn,
        &Row {
            kind: "class",
            attempted_ago_seconds: Some(600),
            updated_ago_seconds: 7200,
            ..row(&project, "b.py", "h2", "retried")
        },
    );
    for excluded in [
        Row {
            attempted_ago_seconds: Some(60),
            ..row(&project, "b.py", "h2", "cooling")
        },
        Row {
            kind: "variable",
            ..row(&project, "a.py", "h1", "variable")
        },
        row(&project, "a.py", "h0", "stale_file"),
        Row {
            summary: Some("done"),
            ..row(&project, "a.py", "h1", "summarized")
        },
        row(&other_project, "a.py", "h1", "other_project"),
        row(&project, "c.py", "h3", "other_machine"),
    ] {
        seed_symbol(&mut conn, &excluded);
    }

    let pending = unsummarized_symbols(&mut conn, MACHINE, &project, 10).expect("pending symbols");
    let ids: Vec<&str> = pending.iter().map(|symbol| symbol.id.as_str()).collect();
    assert_eq!(ids, [newest.as_str(), older.as_str(), retried.as_str()]);
    assert_eq!(
        pending[0],
        PendingSymbol {
            id: newest.clone(),
            file_path: "a.py".to_string(),
            name: "newest".to_string(),
            kind: "method".to_string(),
            signature: Some("sig newest".to_string()),
            line_start: 4,
            line_end: 12,
            content_hash: "body-newest".to_string(),
        }
    );
    let limited = unsummarized_symbols(&mut conn, MACHINE, &project, 2).expect("limited");
    assert_eq!(
        limited
            .iter()
            .map(|symbol| symbol.id.as_str())
            .collect::<Vec<_>>(),
        [newest.as_str(), older.as_str()]
    );
}

#[test]
fn summary_update_is_hash_guarded_sanitized_and_clears_the_attempt() {
    let run = run_database();
    let mut conn = connect_readwrite_without_grant(run.url()).expect("fixture database");
    let project = seed_project(&mut conn, &[]);
    seed_file(&mut conn, &project, "a.py", "h1", None);
    let id = seed_symbol(
        &mut conn,
        &Row {
            attempted_ago_seconds: Some(30),
            ..row(&project, "a.py", "h1", "target")
        },
    );

    assert!(
        update_symbol_summary(&mut conn, &id, "body-target", "  Reads   the `x`\n```code")
            .expect("matching update")
    );
    assert_eq!(
        summary_state(&mut conn, &id),
        (Some("Reads the 'x'".to_string()), false)
    );
    assert!(!update_symbol_summary(&mut conn, &id, "body-old", "Other.").expect("stale hash"));
    assert!(!update_symbol_summary(&mut conn, &id, "body-target", "```").expect("empty summary"));
    assert_eq!(
        summary_state(&mut conn, &id),
        (Some("Reads the 'x'".to_string()), false)
    );
}

#[test]
fn attempts_stamp_only_unsummarized_rows_with_a_matching_hash() {
    let run = run_database();
    let mut conn = connect_readwrite_without_grant(run.url()).expect("fixture database");
    let project = seed_project(&mut conn, &[]);
    seed_file(&mut conn, &project, "a.py", "h1", None);
    let pending = seed_symbol(&mut conn, &row(&project, "a.py", "h1", "pending"));
    let summarized = seed_symbol(
        &mut conn,
        &Row {
            summary: Some("done"),
            ..row(&project, "a.py", "h1", "summarized")
        },
    );
    let moved = seed_symbol(&mut conn, &row(&project, "a.py", "h1", "moved"));

    let stamped = mark_summaries_attempted(
        &mut conn,
        &[
            (pending.clone(), "body-pending".to_string()),
            (summarized.clone(), "body-summarized".to_string()),
            (moved.clone(), "body-old".to_string()),
        ],
    )
    .expect("mark attempts");
    assert_eq!(stamped, 1);
    assert_eq!(summary_state(&mut conn, &pending), (None, true));
    assert_eq!(
        summary_state(&mut conn, &summarized),
        (Some("done".to_string()), false)
    );
    assert_eq!(summary_state(&mut conn, &moved), (None, false));
    assert_eq!(
        mark_summaries_attempted(&mut conn, &[]).expect("empty batch"),
        0
    );
}

#[test]
fn summary_runner_persists_success_stamps_failures_and_fences_changed_content() {
    use super::super::job_sync::SyncHub;

    let run = run_database();
    let mut conn = connect_readwrite_without_grant(run.url()).unwrap();
    seed_machine(&mut conn, MACHINE, "summary-runner@fixture.invalid");
    let project = seed_project(&mut conn, &[MACHINE]);
    let root = tempfile::tempdir().unwrap();
    let path = "symbols.py";
    std::fs::write(root.path().join(path), "\n\n\nfixture source\n").unwrap();
    seed_file(&mut conn, &project, path, "file-hash", Some(MACHINE));
    let written = seed_symbol(&mut conn, &row(&project, path, "file-hash", "written"));
    let failed = seed_symbol(&mut conn, &row(&project, path, "file-hash", "failed"));
    let changed = seed_symbol(&mut conn, &row(&project, path, "file-hash", "changed"));
    seed_file(
        &mut conn,
        &project,
        "missing.py",
        "missing-hash",
        Some(MACHINE),
    );
    let missing = seed_symbol(
        &mut conn,
        &row(&project, "missing.py", "missing-hash", "missing"),
    );
    let hub = SyncHub::new(run.url(), MACHINE);

    let report = super::summarize_project(
        &hub,
        &project,
        root.path(),
        4,
        || true,
        |prompts| {
            assert_eq!(prompts.len(), 3);
            hub.with(|conn, _| {
                conn.execute(
                "UPDATE code_symbols SET content_hash = 'new-content' WHERE id = $1::text::uuid",
                &[&changed],
            )?;
                Ok(())
            })
            .unwrap();
            Some(
                prompts
                    .into_iter()
                    .map(|prompt| {
                        assert!(prompt.contains("fixture source"));
                        if prompt.contains("sig failed") {
                            None
                        } else {
                            Some("  A   fixture summary. ```discarded".to_owned())
                        }
                    })
                    .collect(),
            )
        },
    )
    .unwrap();

    assert_eq!((report.written, report.failed, report.skipped), (1, 1, 2));
    assert_eq!(
        summary_state(&mut conn, &written),
        (Some("A fixture summary.".into()), false)
    );
    assert_eq!(summary_state(&mut conn, &failed), (None, true));
    assert_eq!(summary_state(&mut conn, &changed), (None, false));
    assert_eq!(summary_state(&mut conn, &missing), (None, false));
    let pending = super::unsummarized_symbols(&mut conn, MACHINE, &project, 10).unwrap();
    assert_eq!(pending.len(), 2);
    assert!(pending.iter().any(|symbol| symbol.id == changed));
    assert!(pending.iter().any(|symbol| symbol.id == missing));

    let active = std::cell::Cell::new(true);
    let stopped = super::summarize_project(
        &hub,
        &project,
        root.path(),
        4,
        || active.get(),
        |prompts| {
            assert_eq!(prompts.len(), 1);
            active.set(false);
            Some(vec![Some("Late summary".to_owned())])
        },
    )
    .unwrap();
    assert_eq!((stopped.written, stopped.skipped), (0, 2));
    assert_eq!(summary_state(&mut conn, &changed), (None, false));
}
