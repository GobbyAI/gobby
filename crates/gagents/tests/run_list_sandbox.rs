//! The `sandbox` key of `GET /api/agents/runs` against Python's `sandbox_list_record`
//! (src/gobby/storage/agents/_sandbox_records.py:29-69), which `AgentRunListRow.from_row`
//! builds from the list query's `(ar.resume_metadata_json -> 'sandbox')::text` column
//! (src/gobby/storage/agents/_models.py:328-331, _selectors.py:53). An active run counts
//! its trusted violation log (`trusted_live_violation_path`, `_trusted_path` and
//! `_count_violation_lines`, :130-159, 237-282); every other run lists its frozen count.

use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::{Response, StatusCode};
use chrono::{TimeZone, Utc};
use gobby_agents::run_list_route::list_runs;
use gobby_core::{
    postgres::connect_readwrite_without_grant,
    postgres_pool::{Pool, PoolSettings},
    schema::{SchemaRunner, schema_identity},
};
use gobby_test_support::{
    database::{RunDatabase, start_migrated_run_database},
    hub_guard::{check_test_hub, database_url_for_tests},
};
use serde_json::{Value, json};
use tempfile::TempDir;
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
/// A fixture run: id, status and its stored `resume_metadata_json`.
type RunRow = (Uuid, &'static str, Option<Value>);

const MACHINE: Uuid = Uuid::from_u128(1);
const OWNER: Uuid = Uuid::from_u128(2);
const PROJECT: Uuid = Uuid::from_u128(3);
const PARENT: Uuid = Uuid::from_u128(4);
/// Python's `_MAX_COUNTED_VIOLATIONS`.
const CAP: usize = 10_000;

fn run(n: u128) -> Uuid {
    Uuid::from_u128(100 + n)
}

/// Writes `contents` at `relative` under the home, creating its parents, and returns the
/// path as stored metadata names it.
fn log(home: &TempDir, relative: &str, contents: &[u8]) -> TestResult<String> {
    let path = home.path().join(relative);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&path, contents)?;
    Ok(path.to_string_lossy().into_owned())
}

/// The metadata of a run whose only sandbox fields are `fields`.
fn sandbox(fields: Value) -> Option<Value> {
    Some(json!({"sandbox": fields}))
}

/// The summary keys every record carries, with `enforced` set.
fn summary(enforced: bool, count: Value) -> Value {
    json!({
        "backend": "fixture-backend",
        "enforced": enforced,
        "runtime_version": "1.2.3",
        "policy_hash": "policy-hash",
        "violation_count": count,
    })
}

/// `summary`'s stored form, extended with `extra`.
fn stored(extra: Value) -> Option<Value> {
    let mut fields = json!({
        "backend": "fixture-backend",
        "enforced": true,
        "runtime_version": "1.2.3",
        "policy_hash": "policy-hash",
    });
    if let (Some(fields), Value::Object(extra)) = (fields.as_object_mut(), extra) {
        fields.extend(extra);
    }
    sandbox(fields)
}

struct Fixture {
    pool: Pool,
    home: TempDir,
    _database: RunDatabase,
}

impl Fixture {
    async fn open(home: TempDir, runs: Vec<RunRow>) -> TestResult<Self> {
        let url = database_url_for_tests()?;
        let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
        tokio::task::spawn_blocking(move || -> TestResult<Self> {
            let identity = schema_identity();
            let database = start_migrated_run_database(
                &guard,
                identity.runner_protocol_version,
                &identity.root_hash,
                |url| {
                    let mut db = connect_readwrite_without_grant(url)?;
                    SchemaRunner::new(&mut db, "public")?.apply()?;
                    Ok(())
                },
            )?;
            let mut db = connect_readwrite_without_grant(database.url())?;
            db.execute(
                "INSERT INTO users (id, email, name, password_hash)
                 VALUES ($1, 'run-sandbox@example.invalid', 'run sandbox', 'fixture')",
                &[&OWNER],
            )?;
            db.execute(
                "INSERT INTO machines (id, owner_user_id) VALUES ($1, $2)",
                &[&MACHINE, &OWNER],
            )?;
            db.execute(
                "INSERT INTO projects (id, name) VALUES ($1, 'run-sandbox')",
                &[&PROJECT],
            )?;
            db.execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status)
                 VALUES ($1, $2, $3, 'test', $4, 'active')",
                &[&PARENT, &PARENT.to_string(), &MACHINE, &PROJECT],
            )?;
            let created = Utc.with_ymd_and_hms(2026, 1, 1, 12, 0, 0).unwrap();
            for (id, status, metadata) in runs {
                let metadata = metadata.map(|metadata| metadata.to_string());
                db.execute(
                    "INSERT INTO agent_runs (id, machine_id, parent_session_id, provider, prompt,
                                             status, resume_metadata_json, created_at,
                                             updated_at)
                     VALUES ($1, $2, $3, 'fixture', 'sandbox-prompt', $4, $5::text::jsonb,
                             $6, $6)",
                    &[&id, &MACHINE, &PARENT, &status, &metadata, &created],
                )?;
            }
            drop(db);
            let pool = Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-agents-run-sandbox-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?;
            Ok(Self {
                pool,
                home,
                _database: database,
            })
        })
        .await?
    }

    /// The listed `sandbox` key of run `id`, `None` when the key is missing.
    async fn sandbox(&self, id: Uuid) -> TestResult<Option<Value>> {
        let (status, body) = read(list_runs(&self.pool, self.home.path(), None).await).await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        let id = id.to_string();
        let runs = body["runs"].as_array().cloned().unwrap_or_default();
        let listed = runs
            .into_iter()
            .find(|run| run["id"] == json!(id))
            .unwrap_or_else(|| panic!("run {id} is listed"));
        Ok(listed.get("sandbox").cloned())
    }
}

async fn read(response: Response<Body>) -> TestResult<(StatusCode, Value)> {
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await?;
    Ok((status, serde_json::from_slice(&bytes)?))
}

fn live(id: Uuid) -> String {
    format!("runtime/managed-executions/{id}/logs/violations.jsonl")
}

#[tokio::test]
async fn a_run_without_an_object_sandbox_lists_a_null_sandbox() -> TestResult {
    let runs = vec![
        (run(1), "running", None),
        (run(2), "running", Some(json!({"other": 1}))),
        (run(3), "success", sandbox(json!("fixture-backend"))),
        (
            run(4),
            "running",
            sandbox(json!([{"backend": "fixture-backend"}])),
        ),
        (run(5), "error", sandbox(Value::Null)),
    ];
    let fixture = Fixture::open(tempfile::tempdir()?, runs).await?;
    for n in 1..=5 {
        assert_eq!(fixture.sandbox(run(n)).await?, Some(Value::Null), "run {n}");
    }
    Ok(())
}

#[tokio::test]
async fn a_finished_run_lists_its_frozen_count_and_never_reads_its_log() -> TestResult {
    let home = tempfile::tempdir()?;
    let path = log(&home, &live(run(1)), b"a\nb\nc\n")?;
    let runs = vec![
        (
            run(1),
            "success",
            stored(json!({
                "violation_path": path,
                "violation_count": 7,
                "violation_count_truncated": true,
            })),
        ),
        (run(2), "timeout", stored(json!({"violation_count": 0}))),
    ];
    let fixture = Fixture::open(home, runs).await?;
    let mut truncated = summary(true, json!(7));
    truncated["violation_count_truncated"] = json!(true);
    assert_eq!(fixture.sandbox(run(1)).await?, Some(truncated));
    assert_eq!(
        fixture.sandbox(run(2)).await?,
        Some(summary(true, json!(0)))
    );
    Ok(())
}

#[tokio::test]
async fn a_finished_run_without_a_whole_frozen_count_lists_a_null_count() -> TestResult {
    let counts = [
        Value::Null,
        json!(-1),
        json!(true),
        json!(2.5),
        json!(3.0),
        json!("3"),
    ];
    let mut runs: Vec<RunRow> = counts
        .iter()
        .zip(1..)
        .map(|(count, n)| (run(n), "success", stored(json!({"violation_count": count}))))
        .collect();
    runs.push((run(10), "cancelled", stored(json!({}))));
    // Only a stored `true` marks a frozen count truncated.
    runs.push((
        run(11),
        "success",
        stored(json!({"violation_count": 2, "violation_count_truncated": "true"})),
    ));
    let fixture = Fixture::open(tempfile::tempdir()?, runs).await?;
    for n in (1..=6).chain([10]) {
        assert_eq!(
            fixture.sandbox(run(n)).await?,
            Some(summary(true, Value::Null)),
            "run {n}"
        );
    }
    assert_eq!(
        fixture.sandbox(run(11)).await?,
        Some(summary(true, json!(2)))
    );
    Ok(())
}

#[tokio::test]
async fn an_active_run_counts_the_nonblank_lines_of_its_live_log() -> TestResult {
    let home = tempfile::tempdir()?;
    // Bytes `strip()` treats as blank, a vertical tab among them; the unterminated last line
    // counts.
    let contents = b"{\"a\":1}\n\n  \t\r\n\x0b\x0c\n{\"b\":2}\n {\"c\":3}";
    let mut runs = Vec::new();
    for (n, status) in [(1, "running"), (2, "queued"), (3, "pending")] {
        let path = log(&home, &live(run(n)), contents)?;
        runs.push((
            run(n),
            status,
            stored(json!({"violation_path": path, "violation_count": 99})),
        ));
    }
    let fixture = Fixture::open(home, runs).await?;
    for n in 1..=3 {
        assert_eq!(
            fixture.sandbox(run(n)).await?,
            Some(summary(true, json!(3))),
            "run {n}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn an_active_run_without_a_trusted_log_lists_its_frozen_count_or_zero() -> TestResult {
    let home = tempfile::tempdir()?;
    let outside = tempfile::tempdir()?;
    #[cfg(unix)]
    let link = {
        let target = log(&home, &live(run(9)), b"a\n")?;
        let link = home.path().join(live(run(2)));
        if let Some(parent) = link.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::os::unix::fs::symlink(&target, &link)?;
        link.to_string_lossy().into_owned()
    };
    let paths = [
        // Outside every trusted root.
        (1, log(&outside, &live(run(1)), b"a\n")?),
        // A symlink inside the root to a trusted log.
        #[cfg(unix)]
        (2, link),
        // The legacy two-part shape under the managed root.
        (
            3,
            log(
                &home,
                &format!("runtime/managed-executions/{}/violations.jsonl", run(3)),
                b"a\n",
            )?,
        ),
        // Another file name in the run's log directory.
        (
            4,
            log(
                &home,
                &format!("runtime/managed-executions/{}/logs/other.jsonl", run(4)),
                b"a\n",
            )?,
        ),
        // A trusted shape with no file.
        (
            5,
            home.path()
                .join(live(run(5)))
                .to_string_lossy()
                .into_owned(),
        ),
    ];
    let mut runs: Vec<RunRow> = paths
        .iter()
        .map(|(n, path)| (run(*n), "running", stored(json!({"violation_path": path}))))
        .collect();
    runs.push((
        run(6),
        "running",
        stored(json!({"violation_path": paths[0].1, "violation_count": 5})),
    ));
    let fixture = Fixture::open(home, runs).await?;
    for (n, _) in paths {
        assert_eq!(
            fixture.sandbox(run(n)).await?,
            Some(summary(true, json!(0))),
            "run {n}"
        );
    }
    assert_eq!(
        fixture.sandbox(run(6)).await?,
        Some(summary(true, json!(5)))
    );
    Ok(())
}

#[tokio::test]
async fn an_active_run_counts_its_retained_log_only_under_the_retention_root() -> TestResult {
    let home = tempfile::tempdir()?;
    let retained = log(&home, "logs/sandbox-violations/run-1.jsonl", b"a\nb\n")?;
    let elsewhere = log(&home, "logs/other/run-2.jsonl", b"a\nb\n")?;
    let runs = vec![
        (
            run(1),
            "running",
            stored(json!({"retained_violation_path": retained})),
        ),
        (
            run(2),
            "running",
            stored(json!({"retained_violation_path": elsewhere})),
        ),
        // A finished run never reads its retained log.
        (
            run(3),
            "success",
            stored(json!({"retained_violation_path": retained, "violation_count": 4})),
        ),
    ];
    let fixture = Fixture::open(home, runs).await?;
    assert_eq!(
        fixture.sandbox(run(1)).await?,
        Some(summary(true, json!(2)))
    );
    assert_eq!(
        fixture.sandbox(run(2)).await?,
        Some(summary(true, json!(0)))
    );
    assert_eq!(
        fixture.sandbox(run(3)).await?,
        Some(summary(true, json!(4)))
    );
    Ok(())
}

#[tokio::test]
async fn an_active_runs_count_stops_at_ten_thousand_and_flags_bytes_beyond() -> TestResult {
    let home = tempfile::tempdir()?;
    let full = "x\n".repeat(CAP);
    let logs = [
        // Exactly the cap: nothing follows, so nothing is truncated.
        full.clone(),
        // More lines follow the cap.
        format!("{full}y\nz\n"),
        // Any byte after the cap marks truncation, a blank line included.
        format!("{full}\n"),
        // The cap's last line is unterminated, so the count has not reached it.
        format!("{}x", "x\n".repeat(CAP - 1)),
    ];
    let mut runs = Vec::new();
    for (contents, n) in logs.iter().zip(1..) {
        let path = log(&home, &live(run(n)), contents.as_bytes())?;
        runs.push((run(n), "running", stored(json!({"violation_path": path}))));
    }
    let fixture = Fixture::open(home, runs).await?;
    let mut truncated = summary(true, json!(CAP));
    truncated["violation_count_truncated"] = json!(true);
    assert_eq!(
        fixture.sandbox(run(1)).await?,
        Some(summary(true, json!(CAP)))
    );
    assert_eq!(fixture.sandbox(run(2)).await?, Some(truncated.clone()));
    assert_eq!(fixture.sandbox(run(3)).await?, Some(truncated));
    assert_eq!(
        fixture.sandbox(run(4)).await?,
        Some(summary(true, json!(CAP)))
    );
    Ok(())
}

#[tokio::test]
async fn enforced_lists_the_truthiness_of_the_stored_value() -> TestResult {
    let truthy = [
        json!(true),
        json!(1),
        json!(-0.5),
        json!("no"),
        json!([0]),
        json!({"a": 0}),
    ];
    let falsy = [
        json!(false),
        json!(0),
        json!(0.0),
        json!(""),
        json!([]),
        json!({}),
        Value::Null,
    ];
    let mut runs: Vec<RunRow> = truthy
        .iter()
        .chain(&falsy)
        .zip(1..)
        .map(|(enforced, n)| (run(n), "success", sandbox(json!({"enforced": enforced}))))
        .collect();
    // Missing keys list null, and the other summary keys pass through whatever is stored.
    runs.push((run(20), "success", sandbox(json!({}))));
    runs.push((
        run(21),
        "success",
        sandbox(json!({"backend": 5, "runtime_version": ["1"], "policy_hash": {"h": 1}})),
    ));
    let fixture = Fixture::open(tempfile::tempdir()?, runs).await?;
    let bare = |enforced: bool| {
        json!({
            "backend": null,
            "enforced": enforced,
            "runtime_version": null,
            "policy_hash": null,
            "violation_count": null,
        })
    };
    for n in 1..=6 {
        assert_eq!(fixture.sandbox(run(n)).await?, Some(bare(true)), "run {n}");
    }
    for n in 7..=13 {
        assert_eq!(fixture.sandbox(run(n)).await?, Some(bare(false)), "run {n}");
    }
    assert_eq!(fixture.sandbox(run(20)).await?, Some(bare(false)));
    assert_eq!(
        fixture.sandbox(run(21)).await?,
        Some(json!({
            "backend": 5,
            "enforced": false,
            "runtime_version": ["1"],
            "policy_hash": {"h": 1},
            "violation_count": null,
        }))
    );
    Ok(())
}

#[tokio::test]
async fn an_active_run_counts_a_legacy_sandbox_log() -> TestResult {
    let home = tempfile::tempdir()?;
    let nested = log(
        &home,
        &format!("run/sandbox/{}/logs/violations.jsonl", run(1)),
        b"a\n",
    )?;
    let flat = log(
        &home,
        &format!("run/sandbox/{}/violations.jsonl", run(2)),
        b"a\nb\n",
    )?;
    let deeper = log(
        &home,
        &format!("run/sandbox/{}/extra/logs/violations.jsonl", run(3)),
        b"a\n",
    )?;
    let runs = vec![
        (run(1), "running", stored(json!({"violation_path": nested}))),
        (run(2), "running", stored(json!({"violation_path": flat}))),
        (run(3), "running", stored(json!({"violation_path": deeper}))),
    ];
    let fixture = Fixture::open(home, runs).await?;
    assert_eq!(
        fixture.sandbox(run(1)).await?,
        Some(summary(true, json!(1)))
    );
    assert_eq!(
        fixture.sandbox(run(2)).await?,
        Some(summary(true, json!(2)))
    );
    assert_eq!(
        fixture.sandbox(run(3)).await?,
        Some(summary(true, json!(0)))
    );
    Ok(())
}
