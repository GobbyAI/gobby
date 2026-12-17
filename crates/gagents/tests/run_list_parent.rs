//! The listed `parent_session_id` of `GET /api/agents/runs` against Python's
//! `load_agent_runs` (src/gobby/servers/routes/agents.py:641-665): each listed run shows
//! its stored parent's nearest live ancestor across every project, or null when the chain
//! ends on terminal sessions. The project filter still follows the stored parent.

use std::{collections::BTreeMap, time::Duration};

use axum::body::to_bytes;
use axum::http::StatusCode;
use chrono::{DateTime, TimeZone, Utc};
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
use serde_json::Value;
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const MACHINE: Uuid = Uuid::from_u128(1);
const OWNER: Uuid = Uuid::from_u128(2);
const PROJECT_P: Uuid = Uuid::from_u128(3);
const PROJECT_Q: Uuid = Uuid::from_u128(4);

/// Live, in `PROJECT_P`, with no parent: `KEPT`'s parent.
const LIVE_P: Uuid = Uuid::from_u128(10);
/// Live, in `PROJECT_P`: the parent of `DEAD_P`.
const GRAND_P: Uuid = Uuid::from_u128(11);
/// Deleted, in `PROJECT_P`, under `GRAND_P`: `GRANDPARENT`'s parent.
const DEAD_P: Uuid = Uuid::from_u128(12);
/// Live, in `PROJECT_Q`: the parent of `DEAD_Q`.
const GRAND_Q: Uuid = Uuid::from_u128(13);
/// Deleted, in `PROJECT_Q`, under `GRAND_Q`: the parent of `DEAD_CROSS`.
const DEAD_Q: Uuid = Uuid::from_u128(14);
/// Expired, in `PROJECT_P`, under `DEAD_Q`: `CROSS`'s parent.
const DEAD_CROSS: Uuid = Uuid::from_u128(15);
/// Deleted, in `PROJECT_P`, with no parent: the parent of `DEAD_END`.
const DEAD_ROOT: Uuid = Uuid::from_u128(16);
/// Expired, in `PROJECT_P`, under `DEAD_ROOT`: `ORPHAN`'s parent.
const DEAD_END: Uuid = Uuid::from_u128(17);

/// A run whose parent is live.
const KEPT: Uuid = Uuid::from_u128(100);
/// A run whose deleted parent has a live parent in the same project.
const GRANDPARENT: Uuid = Uuid::from_u128(101);
/// A run whose expired parent reaches a live ancestor in `PROJECT_Q` through a deleted one.
const CROSS: Uuid = Uuid::from_u128(102);
/// A run whose parent chain ends on terminal sessions.
const ORPHAN: Uuid = Uuid::from_u128(103);

fn at(minute: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 1, 1, 12, minute, 0).unwrap()
}

struct Fixture {
    pool: Pool,
    _database: RunDatabase,
}

impl Fixture {
    async fn open() -> TestResult<Self> {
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
                 VALUES ($1, 'run-parent@example.invalid', 'run parent', 'fixture')",
                &[&OWNER],
            )?;
            db.execute(
                "INSERT INTO machines (id, owner_user_id) VALUES ($1, $2)",
                &[&MACHINE, &OWNER],
            )?;
            db.execute(
                "INSERT INTO projects (id, name)
                 VALUES ($1, 'run-parent-p'), ($2, 'run-parent-q')",
                &[&PROJECT_P, &PROJECT_Q],
            )?;
            // Each parent is inserted before its children.
            let sessions: [(Uuid, Uuid, &str, Option<Uuid>); 8] = [
                (LIVE_P, PROJECT_P, "active", None),
                (GRAND_P, PROJECT_P, "active", None),
                (DEAD_P, PROJECT_P, "deleted", Some(GRAND_P)),
                (GRAND_Q, PROJECT_Q, "active", None),
                (DEAD_Q, PROJECT_Q, "deleted", Some(GRAND_Q)),
                (DEAD_CROSS, PROJECT_P, "expired", Some(DEAD_Q)),
                (DEAD_ROOT, PROJECT_P, "deleted", None),
                (DEAD_END, PROJECT_P, "expired", Some(DEAD_ROOT)),
            ];
            for (id, project, status, parent) in sessions {
                db.execute(
                    "INSERT INTO sessions (id, external_id, machine_id, source, project_id,
                                           status, parent_session_id)
                     VALUES ($1, $2, $3, 'test', $4, $5, $6)",
                    &[&id, &id.to_string(), &MACHINE, &project, &status, &parent],
                )?;
            }
            let runs: [(Uuid, Uuid, u32); 4] = [
                (KEPT, LIVE_P, 1),
                (GRANDPARENT, DEAD_P, 2),
                (CROSS, DEAD_CROSS, 3),
                (ORPHAN, DEAD_END, 4),
            ];
            for (id, parent, minute) in runs {
                db.execute(
                    "INSERT INTO agent_runs (id, machine_id, parent_session_id, provider, prompt,
                                             status, created_at, updated_at)
                     VALUES ($1, $2, $3, 'fixture', 'parent-prompt', 'success', $4, $4)",
                    &[&id, &MACHINE, &parent, &at(minute)],
                )?;
            }
            drop(db);
            let pool = Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-agents-run-parent-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?;
            Ok(Self {
                pool,
                _database: database,
            })
        })
        .await?
    }

    /// The listed runs of a 200 answer, in order.
    async fn runs(&self, query: Option<&str>) -> TestResult<Vec<Value>> {
        let home = tempfile::tempdir()?;
        let response = list_runs(&self.pool, home.path(), query).await;
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await?;
        let body: Value = serde_json::from_slice(&bytes)?;
        assert_eq!(status, StatusCode::OK, "{body}");
        Ok(body["runs"].as_array().cloned().unwrap_or_default())
    }
}

/// Each listed run's id with its listed `parent_session_id`, which must be present.
fn parents(runs: &[Value]) -> BTreeMap<String, Value> {
    runs.iter()
        .map(|run| {
            let id = run["id"].as_str().unwrap_or_default().to_owned();
            let parent = run
                .get("parent_session_id")
                .cloned()
                .unwrap_or_else(|| panic!("run {id} lists parent_session_id"));
            (id, parent)
        })
        .collect()
}

/// Every run, with the parent it should list: a live parent is kept, a terminal one
/// gives way to its nearest live ancestor in any project, and a chain of terminal
/// sessions lists null.
fn nearest_live() -> BTreeMap<String, Value> {
    [
        (KEPT, Some(LIVE_P)),
        (GRANDPARENT, Some(GRAND_P)),
        (CROSS, Some(GRAND_Q)),
        (ORPHAN, None),
    ]
    .into_iter()
    .map(|(run, parent)| {
        (
            run.to_string(),
            parent.map_or(Value::Null, |parent| Value::String(parent.to_string())),
        )
    })
    .collect()
}

#[tokio::test]
async fn listed_runs_show_the_nearest_live_parent_session() -> TestResult {
    let fixture = Fixture::open().await?;
    let runs = fixture.runs(None).await?;
    assert_eq!(parents(&runs), nearest_live());
    Ok(())
}

#[tokio::test]
async fn the_project_filter_follows_the_stored_parent_not_the_listed_one() -> TestResult {
    let fixture = Fixture::open().await?;
    // Every stored parent is in PROJECT_P, so PROJECT_Q lists nothing, though CROSS
    // lists a parent there.
    let in_q = fixture
        .runs(Some(&format!("project_id={PROJECT_Q}")))
        .await?;
    assert_eq!(parents(&in_q), BTreeMap::new());
    let in_p = fixture
        .runs(Some(&format!("project_id={PROJECT_P}")))
        .await?;
    assert_eq!(parents(&in_p), nearest_live());
    Ok(())
}
