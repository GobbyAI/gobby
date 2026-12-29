use std::path::Path;
use std::process::Output;
use std::time::Duration;

use assert_cmd::Command;
use chrono::{TimeDelta, Utc};
use gobby_core::local_token::AGENT_API_TOKEN_ENV;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::{Value, json};

use super::fixture_database::migrated_database;

const PROJECT: &str = "c1000000-0000-4000-8000-000000000001";
const MACHINE: &str = "c1000000-0000-4000-8000-000000000011";
const SESSION: &str = "c1000000-0000-4000-8000-000000000021";
const REMOTE_SESSION: &str = "c1000000-0000-4000-8000-000000000022";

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

#[test]
fn audit_repair_stays_on_the_recorded_machine() -> anyhow::Result<()> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let database = migrated_database(&guard)?;
    let dir = tempfile::tempdir()?;
    let home = dir.path().canonicalize()?;
    let local_path = home.join(".claude/projects/fixture/token-a.jsonl");
    let remote_path = local_path.with_file_name("token-b.jsonl");
    let mut client = connect_readwrite_without_grant(database.url())?;
    seed_audit(&mut client, &home, &local_path)?;
    client.batch_execute(
        "INSERT INTO machines (id, hostname, owner_user_id) VALUES
          ('c1000000-0000-4000-8000-000000000012', 'token-ledger-remote',
           'c1000000-0000-4000-8000-000000000010')",
    )?;
    client.execute(
        "UPDATE sessions SET source = 'claude', transcript_path = $1,
           machine_id = 'c1000000-0000-4000-8000-000000000012' WHERE id = $2::text::uuid",
        &[
            &remote_path.to_str().expect("temporary path is UTF-8"),
            &REMOTE_SESSION,
        ],
    )?;
    let transcript = audit_transcript();
    std::fs::write(&local_path, &transcript)?;
    std::fs::write(&remote_path, &transcript)?;

    let before: String = client.query_one(AUDIT_STATE, &[])?.get(0);
    let preview = audit(&home, database.url(), &["--session", REMOTE_SESSION])?;
    assert!(preview.status.success());
    assert!(preview.stderr.is_empty());
    assert!(String::from_utf8(preview.stdout)?.contains("audited=1"));
    let after_preview: String = client.query_one(AUDIT_STATE, &[])?.get(0);
    assert_eq!(before, after_preview);

    let refused = audit(
        &home,
        database.url(),
        &["--session", REMOTE_SESSION, "--fix"],
    )?;
    assert_eq!(
        refused.status.code(),
        Some(1),
        "explicit foreign repair must refuse"
    );
    let refusal = String::from_utf8(refused.stderr)?;
    assert!(refusal.contains("token-ledger-remote"));
    assert!(!refusal.contains(remote_path.to_str().expect("temporary path is UTF-8")));
    let after_refusal: String = client.query_one(AUDIT_STATE, &[])?.get(0);
    assert_eq!(before, after_refusal);

    std::fs::remove_file(home.join("machine_id"))?;
    let no_machine = audit(&home, database.url(), &["--session", SESSION, "--fix"])?;
    assert_eq!(no_machine.status.code(), Some(1));
    assert!(String::from_utf8(no_machine.stderr)?.contains("local machine ID"));
    let after_no_machine: String = client.query_one(AUDIT_STATE, &[])?.get(0);
    assert_eq!(before, after_no_machine);
    std::fs::write(home.join("machine_id"), MACHINE)?;

    let remote_state = "SELECT jsonb_build_array(
         to_jsonb(s),
         (SELECT jsonb_agg(to_jsonb(e) ORDER BY id) FROM token_events e WHERE e.session_id = s.id),
         (SELECT jsonb_agg(to_jsonb(r) ORDER BY run_key) FROM session_reported_usage r WHERE r.session_id = s.id),
         (SELECT jsonb_agg(to_jsonb(a) ORDER BY message_key) FROM token_event_retention_totals a WHERE a.session_id = s.id)
         )::text FROM sessions s WHERE s.id = $1::text::uuid";
    let remote_before: String = client.query_one(remote_state, &[&REMOTE_SESSION])?.get(0);
    let batch = audit(&home, database.url(), &["--all", "--fix"])?;
    assert!(batch.status.success());
    assert!(String::from_utf8(batch.stderr)?.contains("token-ledger-remote"));
    assert!(String::from_utf8(batch.stdout)?.ends_with("audited=1 stale=1 missing=1 repaired=1\n"));
    let remote_after: String = client.query_one(remote_state, &[&REMOTE_SESSION])?.get(0);
    assert_eq!(remote_before, remote_after);
    let local_usage: i64 = client
        .query_one(
            "SELECT usage_input_tokens FROM sessions WHERE id = $1::text::uuid",
            &[&SESSION],
        )?
        .get(0);
    assert_eq!(local_usage, 53);
    drop(client);
    database.teardown()?;
    Ok(())
}

const AUDIT_STATE: &str = "SELECT jsonb_build_array(
    (SELECT jsonb_agg(to_jsonb(e) ORDER BY id) FROM token_events e),
    (SELECT jsonb_agg(to_jsonb(r) ORDER BY session_id, run_key) FROM session_reported_usage r),
    (SELECT jsonb_agg(to_jsonb(a) ORDER BY session_id, message_key) FROM token_event_retention_totals a),
    (SELECT jsonb_agg(to_jsonb(s) ORDER BY id) FROM sessions s)
)::text";

fn audit_command(home: &Path, url: &str, arguments: &[&str]) -> anyhow::Result<Command> {
    let mut command = Command::cargo_bin("gdaemon")?;
    command
        .arg("token-ledger-audit")
        .args(arguments)
        .current_dir(home)
        .env_clear()
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("GOBBY_HOME", home)
        .env("GOBBY_DATABASE_URL", url)
        .env("DATABASE_URL", url)
        .env("GOBBY_TEST_PROTECT", "1")
        .timeout(Duration::from_secs(15));
    Ok(command)
}

fn audit(home: &Path, url: &str, arguments: &[&str]) -> anyhow::Result<Output> {
    Ok(audit_command(home, url, arguments)?.output()?)
}

fn seed_audit(client: &mut postgres::Client, home: &Path, transcript: &Path) -> anyhow::Result<()> {
    std::fs::write(home.join("machine_id"), MACHINE)?;
    std::fs::create_dir_all(home.join(".claude/projects/fixture"))?;
    client.batch_execute(STATS_ROWS)?;
    client.execute(
        "UPDATE sessions SET source = 'claude', transcript_path = $1 WHERE id = $2::text::uuid",
        &[
            &transcript.to_str().expect("temporary path is UTF-8"),
            &SESSION,
        ],
    )?;
    client.batch_execute(
        "INSERT INTO token_event_retention_totals (session_id, message_key, input_tokens) VALUES
            ('c1000000-0000-4000-8000-000000000021', 'pruned', 13),
            ('c1000000-0000-4000-8000-000000000021', '', 17);
         INSERT INTO session_reported_usage
             (session_id, run_key, source, started_at, observed_at)
         VALUES ('c1000000-0000-4000-8000-000000000021', 'stale-run', 'claude', now(), now());",
    )?;
    Ok(())
}

fn audit_transcript() -> String {
    let now = Utc::now();
    let call = |id, timestamp, input| {
        json!({
            "type": "assistant",
            "uuid": format!("line-{id}"),
            "sessionId": "token-a",
            "timestamp": timestamp,
            "message": {
                "id": id, "role": "assistant", "model": "claude-opus-4-8",
                "content": [{"type": "text", "text": "Fixture."}],
                "usage": {"input_tokens": input, "output_tokens": 2}
            }
        })
    };
    let pruned = call("pruned", (now - TimeDelta::days(900)).to_rfc3339(), 13);
    let retained = call("new-call", now.to_rfc3339(), 12);
    let run = json!({
        "type": "cost-state",
        "startTime": now.timestamp_millis(),
        "totalCostUSD": 0.25,
        "totalDuration": 1000,
        "totalAPIDuration": 40,
        "modelUsage": {}
    });
    format!("{pruned}\n{retained}\n{run}\n")
}

#[test]
fn audit_preview_and_transactional_repair() -> anyhow::Result<()> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let database = migrated_database(&guard)?;
    let dir = tempfile::tempdir()?;
    let home = dir.path().canonicalize()?;
    let path = home.join(".claude/projects/fixture/token-a.jsonl");
    let mut client = connect_readwrite_without_grant(database.url())?;
    seed_audit(&mut client, &home, &path)?;
    std::fs::write(&path, audit_transcript())?;

    let before: String = client.query_one(AUDIT_STATE, &[])?.get(0);
    let preview = audit(&home, database.url(), &["--session", SESSION])?;
    assert!(
        preview.status.success(),
        "native audit preview must succeed"
    );
    assert!(preview.stderr.is_empty());
    let preview = String::from_utf8(preview.stdout)?;
    assert!(preview.contains("stale_runs=1 missing_runs=1 runs=1"));
    assert!(preview.ends_with("audited=1 stale=1 missing=1\n"));
    let after_preview: String = client.query_one(AUDIT_STATE, &[])?.get(0);
    assert_eq!(before, after_preview);

    let refused = audit(
        &home,
        database.url(),
        &["--all", "--project", "unknown project", "--fix"],
    )?;
    assert!(!refused.status.success(), "unknown scope must fail closed");
    let after_refusal: String = client.query_one(AUDIT_STATE, &[])?.get(0);
    assert_eq!(before, after_refusal);

    client.batch_execute(
        "CREATE FUNCTION reject_audit_run() RETURNS trigger LANGUAGE plpgsql AS
         $$ BEGIN RAISE EXCEPTION 'fixture rejects audit run'; END; $$;
         CREATE TRIGGER reject_audit_run BEFORE INSERT ON session_reported_usage
         FOR EACH ROW EXECUTE FUNCTION reject_audit_run();",
    )?;
    let failed = audit(&home, database.url(), &["--session", SESSION, "--fix"])?;
    assert!(
        !failed.stderr.is_empty(),
        "repair must report a rejected write"
    );
    let after_failed_write: String = client.query_one(AUDIT_STATE, &[])?.get(0);
    assert_eq!(
        before, after_failed_write,
        "the entire repair must roll back"
    );
    client.batch_execute("DROP TRIGGER reject_audit_run ON session_reported_usage")?;

    let mut lock = client.transaction()?;
    lock.query_one(
        "SELECT id FROM sessions WHERE id = $1::text::uuid FOR NO KEY UPDATE",
        &[&SESSION],
    )?;
    let busy = audit(
        &home,
        database.url(),
        &["--all", "--project", PROJECT, "--fix"],
    )?;
    assert!(String::from_utf8(busy.stderr)?.contains("or is busy"));
    lock.rollback()?;
    let after_busy: String = client.query_one(AUDIT_STATE, &[])?.get(0);
    assert_eq!(before, after_busy, "a busy session must not be repaired");

    let fixed = audit_command(&home, database.url(), &["--session", SESSION, "--fix"])?
        .env(AGENT_API_TOKEN_ENV, "synthetic-agent-token")
        .output()?;
    assert!(fixed.status.success(), "native audit repair must succeed");
    assert!(fixed.stderr.is_empty());
    assert!(String::from_utf8(fixed.stdout)?.ends_with("audited=1 stale=1 missing=1 repaired=1\n"));
    let retained: Vec<String> = client
        .query_one(
            "SELECT array_agg(message_id ORDER BY message_id) FROM token_events
             WHERE session_id = $1::text::uuid",
            &[&SESSION],
        )?
        .get(0);
    assert_eq!(retained, ["new-call", "old"]);
    let archived: Vec<String> = client
        .query_one(
            "SELECT array_agg(message_key ORDER BY message_key) FROM token_event_retention_totals
             WHERE session_id = $1::text::uuid",
            &[&SESSION],
        )?
        .get(0);
    assert_eq!(archived, ["", "pruned"]);
    let row = client.query_one(
        "SELECT s.usage_input_tokens, r.cost_amount::text FROM sessions s
         JOIN session_reported_usage r ON s.id = r.session_id
         WHERE s.id = $1::text::uuid",
        &[&SESSION],
    )?;
    assert_eq!(row.get::<_, i64>(0), 53);
    assert_eq!(row.get::<_, String>(1), "0.25");
    drop(client);
    database.teardown()?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn audit_follows_recorded_path_and_skips_malformed_lines() -> anyhow::Result<()> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let database = migrated_database(&guard)?;
    let dir = tempfile::tempdir()?;
    let home = dir.path().canonicalize()?;
    let path = home.join(".claude/projects/fixture/token-a.jsonl");
    let mut client = connect_readwrite_without_grant(database.url())?;
    seed_audit(&mut client, &home, &path)?;
    let before: String = client.query_one(AUDIT_STATE, &[])?.get(0);
    let missing = audit(&home, database.url(), &["--session", SESSION, "--fix"])?;
    assert!(!missing.stderr.is_empty());
    assert!(
        String::from_utf8(missing.stdout)?.ends_with("audited=0 stale=0 missing=0 repaired=0\n")
    );
    let after_missing: String = client.query_one(AUDIT_STATE, &[])?.get(0);
    assert_eq!(before, after_missing);

    let real = path.with_file_name("other.jsonl");
    let transcript = audit_transcript().replacen('\n', "\n{malformed}\n", 1);
    std::fs::write(&real, format!("{transcript}{{\"type\":"))?;
    std::os::unix::fs::symlink(&real, &path)?;
    let children = path.with_extension("").join("subagents");
    std::fs::create_dir_all(&children)?;
    let child_usage = json!({
        "type": "assistant",
        "uuid": "child-line",
        "sessionId": "fixture",
        "timestamp": Utc::now().to_rfc3339(),
        "message": {
            "id": "child-call", "role": "assistant", "model": "claude-opus-4-8",
            "content": [{"type": "text", "text": "Child fixture."}],
            "usage": {"input_tokens": 19, "output_tokens": 2}
        }
    });
    let mut child_transcript = b"{\xff}\n".to_vec();
    child_transcript.extend_from_slice(format!("{child_usage}\n").as_bytes());
    std::fs::write(children.join("agent-fixture.jsonl"), child_transcript)?;
    let assert_truncated_diagnostic = |output: &Output| {
        let diagnostic = String::from_utf8_lossy(&output.stderr)
            .replace(home.to_str().expect("temporary path is UTF-8"), "[home]")
            .replace(database.url(), "[database]");
        assert!(
            output.status.success()
                && diagnostic.lines().count() == 1
                && diagnostic.trim_end().ends_with(&format!(
                    " session:{SESSION} — Malformed line (truncated): \
                     Expecting value: line 1 column 9 (char 8) (8 bytes)"
                ))
                && !diagnostic.contains("[database]")
                && !diagnostic.contains("[home]"),
            "expected a successful audit with one truncation diagnostic ({}): {diagnostic}",
            output.status
        );
    };
    let preview = audit(&home, database.url(), &["--session", SESSION])?;
    assert_truncated_diagnostic(&preview);
    let preview_stdout = String::from_utf8(preview.stdout)?;
    assert!(preview_stdout.contains(&format!("{SESSION}: stale=2 missing=2 ")));
    assert!(preview_stdout.ends_with("audited=1 stale=1 missing=1\n"));
    let after_preview: String = client.query_one(AUDIT_STATE, &[])?.get(0);
    assert_eq!(before, after_preview);

    let fixed = audit(&home, database.url(), &["--session", SESSION, "--fix"])?;
    assert_truncated_diagnostic(&fixed);
    let fixed_stdout = String::from_utf8(fixed.stdout)?;
    assert!(fixed_stdout.contains(&format!("{SESSION}: stale=2 missing=2 ")));
    assert!(fixed_stdout.ends_with("audited=1 stale=1 missing=1 repaired=1\n"));
    let repaired = client.query_one(
        "SELECT input_tokens FROM token_events
         WHERE session_id = $1::text::uuid AND message_id = 'new-call'",
        &[&SESSION],
    )?;
    assert_eq!(repaired.get::<_, i32>(0), 12);
    let child = client.query_one(
        "SELECT input_tokens FROM token_events
         WHERE session_id = $1::text::uuid AND metadata->>'agent_id' = 'fixture'",
        &[&SESSION],
    )?;
    assert_eq!(child.get::<_, i32>(0), 19);
    drop(client);
    database.teardown()?;
    Ok(())
}
