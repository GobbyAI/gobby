use std::path::Path;
use std::time::Duration;

use assert_cmd::Command;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::{Value, json};

use super::fixture_database::migrated_database;

const PROJECT: &str = "c1000000-0000-4000-8000-000000000001";

const STATS_ROWS: &str = r"
INSERT INTO users (id, email, name, password_hash)
VALUES ('c1000000-0000-4000-8000-000000000010', 'token-ledger@example.test', 'Fixture', 'synthetic');
INSERT INTO machines (id, hostname, owner_user_id)
VALUES ('c1000000-0000-4000-8000-000000000011', 'token-ledger', 'c1000000-0000-4000-8000-000000000010');
INSERT INTO projects (id, name) VALUES
    ('c1000000-0000-4000-8000-000000000001', 'Token Project'),
    ('c1000000-0000-4000-8000-000000000002', 'Other Project');
INSERT INTO sessions (id, external_id, source, project_id, machine_id) VALUES
    ('c1000000-0000-4000-8000-000000000021', 'token-a', 'codex', 'c1000000-0000-4000-8000-000000000001', 'c1000000-0000-4000-8000-000000000011'),
    ('c1000000-0000-4000-8000-000000000022', 'token-b', 'codex', 'c1000000-0000-4000-8000-000000000002', 'c1000000-0000-4000-8000-000000000011');
INSERT INTO token_events (session_id, project_id, message_id, source, origin, event_at,
    input_tokens, output_tokens, cache_creation_tokens, cache_read_tokens) VALUES
    ('c1000000-0000-4000-8000-000000000021', 'c1000000-0000-4000-8000-000000000001', 'old', 'codex', 'transcript', now() - interval '900 days', 11, 7, 5, 3),
    ('c1000000-0000-4000-8000-000000000021', 'c1000000-0000-4000-8000-000000000001', 'recent', 'codex', 'transcript', now(), 2, 4, 0, 6),
    ('c1000000-0000-4000-8000-000000000022', 'c1000000-0000-4000-8000-000000000002', 'foreign', 'codex', 'transcript', now(), 100, 90, 80, 70);
";

fn stats(home: &Path, url: &str, args: &[&str]) -> anyhow::Result<Value> {
    let mut command = Command::cargo_bin("gdaemon")?;
    command
        .arg("token-ledger-stats")
        .args(args)
        .current_dir(home)
        .env_clear()
        .env("GOBBY_HOME", home)
        .env("GOBBY_DATABASE_URL", url)
        .env("DATABASE_URL", url)
        .env("GOBBY_TEST_PROTECT", "1")
        .timeout(Duration::from_secs(15));
    let output = command.output()?;
    assert_eq!(output.status.code(), Some(0), "native stats should succeed");
    assert!(output.stderr.is_empty());
    Ok(serde_json::from_slice(&output.stdout)?)
}

#[test]
fn stats_counts_retained_rows_and_distinct_sessions_by_project() -> anyhow::Result<()> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let database = migrated_database(&guard)?;
    let home = tempfile::tempdir()?;
    std::fs::write(
        home.path().join("bootstrap.yaml"),
        format!("mode: standalone\ndatabase_url: {}\n", database.url()),
    )?;
    let report = |args: &[&str]| stats(home.path(), database.url(), args);
    assert_eq!(
        report(&[])?,
        json!({"rows": 0, "sessions": 0, "input_tokens": 0, "output_tokens": 0,
               "cache_creation_tokens": 0, "cache_read_tokens": 0})
    );
    let mut client = connect_readwrite_without_grant(database.url())?;
    client.batch_execute(STATS_ROWS)?;
    let snapshot = "SELECT jsonb_agg(to_jsonb(t) ORDER BY id)::text FROM token_events AS t";
    let before: String = client.query_one(snapshot, &[])?.get(0);
    assert_eq!(
        report(&[])?,
        json!({"rows": 3, "sessions": 2, "input_tokens": 113, "output_tokens": 101,
               "cache_creation_tokens": 85, "cache_read_tokens": 79})
    );
    for project in ["Token Project", PROJECT] {
        assert_eq!(
            report(&["--project", project])?,
            json!({"rows": 2, "sessions": 1, "input_tokens": 13, "output_tokens": 11,
                   "cache_creation_tokens": 5, "cache_read_tokens": 9})
        );
    }
    let after: String = client.query_one(snapshot, &[])?.get(0);
    assert_eq!(before, after, "stats must not modify retained token events");
    drop(client);
    database.teardown()?;
    Ok(())
}
