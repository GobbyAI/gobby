use std::time::{Duration, UNIX_EPOCH};

use gobby_agents::run_reads::{
    JoinedRunSummary, RunSummary, count_run_statuses, read_run_summary, select_run_summaries,
};
use gobby_agents::runs::{AgentRunRow, RunReadError, RunRowRead, RunStatus};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings, Transaction};
use gobby_core::route_family::BoxFut;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_sessions::store::{RowLock, SessionSelector, session_rows};
use gobby_test_support::database::start_migrated_run_database;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use uuid::Uuid;

fn row(id: u128, seconds: u64, status: RunStatus, child: Option<u128>) -> AgentRunRow {
    let created_at = UNIX_EPOCH + Duration::from_secs(seconds);
    AgentRunRow {
        id: Uuid::from_u128(id),
        parent_session_id: Uuid::from_u128(100),
        machine_id: Uuid::from_u128(200),
        provider: "fixture".into(),
        prompt: String::new(),
        status,
        created_at,
        updated_at: created_at,
        child_session_id: child.map(Uuid::from_u128),
        claimed_session_id: None,
        workflow_name: None,
        agent_name: None,
        model: None,
        requested_reasoning_effort: None,
        effective_reasoning_effort: None,
        reasoning_required: false,
        reasoning_status: String::new(),
        reasoning_message: None,
        result: None,
        error: None,
        tool_calls_count: 0,
        turns_used: 0,
        started_at: None,
        completed_at: None,
        sdk_session_id: None,
        continuation_prompt: None,
        task_id: None,
        pid: None,
        terminal_id: None,
        worktree_id: None,
        clone_id: None,
        timeout_seconds: None,
        terminal_reason: None,
        resume_metadata_json: None,
        capture_id: None,
        capture_revision: 0,
        pending_terminal_action: None,
        pending_terminal_reason: None,
        termination_requested_at: None,
        child_status: None,
        wait_kind: None,
        blocked_on_parent: None,
        last_progress_at: None,
    }
}

#[test]
fn summaries_filter_before_descending_limit() {
    let rows = [
        row(1, 10, RunStatus::Running, None),
        row(3, 30, RunStatus::Success, Some(300)),
        row(2, 20, RunStatus::Running, Some(201)),
    ];
    let summaries = select_run_summaries(&rows, Some(RunStatus::Running), 1);
    assert_eq!(
        summaries,
        [RunSummary {
            id: Uuid::from_u128(2),
            parent_session_id: Uuid::from_u128(100),
            child_session_id: Some(Uuid::from_u128(201)),
            status: RunStatus::Running,
            created_at: UNIX_EPOCH + Duration::from_secs(20),
        }]
    );
}

#[test]
fn summaries_preserve_optional_session_metadata_and_empty_list() {
    let rows = [
        row(1, 10, RunStatus::Success, Some(201)),
        row(2, 20, RunStatus::Pending, None),
    ];
    let summaries = select_run_summaries(&rows, None, 10);
    assert_eq!(
        summaries,
        [
            RunSummary {
                id: Uuid::from_u128(2),
                parent_session_id: Uuid::from_u128(100),
                child_session_id: None,
                status: RunStatus::Pending,
                created_at: UNIX_EPOCH + Duration::from_secs(20),
            },
            RunSummary {
                id: Uuid::from_u128(1),
                parent_session_id: Uuid::from_u128(100),
                child_session_id: Some(Uuid::from_u128(201)),
                status: RunStatus::Success,
                created_at: UNIX_EPOCH + Duration::from_secs(10),
            },
        ]
    );
    assert!(select_run_summaries(&[], None, 10).is_empty());
    assert!(select_run_summaries(&rows, None, 0).is_empty());
}

#[test]
fn counts_include_only_observed_statuses() {
    let rows = [
        row(1, 10, RunStatus::Running, None),
        row(2, 20, RunStatus::Success, None),
        row(3, 30, RunStatus::Running, None),
    ];
    let counts = count_run_statuses(&rows);
    assert_eq!(counts.len(), 2);
    assert!(counts.contains(&(RunStatus::Running, 2)));
    assert!(counts.contains(&(RunStatus::Success, 1)));
    assert!(count_run_statuses(&[]).is_empty());
}

const CHILD: Uuid = Uuid::from_u128(201);

struct TransitioningRunReader<'a> {
    pool: &'a Pool,
    run: AgentRunRow,
}

impl RunRowRead for TransitioningRunReader<'_> {
    fn run_row<'a>(
        &'a self,
        tx: &'a Transaction<'_>,
        run_id: Uuid,
    ) -> BoxFut<'a, Result<Option<AgentRunRow>, RunReadError>> {
        Box::pin(async move {
            assert_eq!(run_id, self.run.id);
            // Establish the first observation before the second connection commits.
            let first =
                session_rows(tx, SessionSelector::SessionIds(&[CHILD]), RowLock::None).await?;
            assert_eq!(first[0].status.as_deref(), Some("active"));
            self.pool
                .transaction(None, async |writer| -> Result<(), RunReadError> {
                    assert_eq!(
                        writer
                            .execute(
                                "UPDATE sessions SET status = 'paused' WHERE id = $1",
                                &[&CHILD]
                            )
                            .await?,
                        1
                    );
                    Ok(())
                })
                .await?;
            Ok(Some(self.run.clone()))
        })
    }
}

#[test]
fn split_reads_keep_first_snapshot() {
    let url = database_url_for_tests().expect("isolated test hub URL");
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
        .expect("protected test hub");
    let identity = schema_identity();
    let database = start_migrated_run_database(
        &guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |url| {
            let mut client = connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut client, "public")?.apply()?;
            Ok(())
        },
    )
    .expect("isolated migrated fixture");
    {
        let mut client = connect_readwrite_without_grant(database.url()).expect("seed connection");
        client.batch_execute(&format!(
            "INSERT INTO users (id, email, name, password_hash) VALUES
               ('50000000-0000-0000-0000-000000000001', 'run-reads@example.test', 'Synthetic', 'synthetic');
             INSERT INTO machines (id, hostname, owner_user_id) VALUES
               ('60000000-0000-0000-0000-000000000001', 'run-reads', '50000000-0000-0000-0000-000000000001');
             INSERT INTO projects (id, name) VALUES ('10000000-0000-0000-0000-000000000001', 'run-reads');
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status) VALUES
               ('{CHILD}', 'run-reads-child', '60000000-0000-0000-0000-000000000001', 'codex',
                '10000000-0000-0000-0000-000000000001', 1, 'active');"
        )).expect("ordinary session fixture");
    }
    let (summary, fresh) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("fixture runtime")
        .block_on(async {
            let pool = Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-run-reads-test".into(),
                    acquire_timeout: Duration::from_secs(10),
                },
            )
            .expect("fixture pool");
            let reader = TransitioningRunReader {
                pool: &pool,
                run: row(42, 10, RunStatus::Running, Some(201)),
            };
            let summary = read_run_summary(&pool, &reader, reader.run.id)
                .await
                .expect("joined run read");
            let fresh = pool
                .read_snapshot(async |tx| -> Result<_, RunReadError> {
                    Ok(
                        session_rows(tx, SessionSelector::SessionIds(&[CHILD]), RowLock::None)
                            .await?,
                    )
                })
                .await
                .expect("fresh snapshot");
            (summary, fresh)
        });
    database.teardown().expect("remove isolated fixture");
    assert_eq!(
        summary,
        Some(JoinedRunSummary {
            run: RunSummary {
                id: Uuid::from_u128(42),
                parent_session_id: Uuid::from_u128(100),
                child_session_id: Some(CHILD),
                status: RunStatus::Running,
                created_at: UNIX_EPOCH + Duration::from_secs(10),
            },
            child_status: Some("active".into()),
        })
    );
    assert_eq!(fresh[0].status.as_deref(), Some("paused"));
}

// Split reads over stored rows. The fixture reads runs from `agent_runs` inside the caller's
// snapshot, then a second connection commits ordinary writes before the caller reads the
// sessions. A child session goes the way spawn cleanup removes one: the run's reference is
// cleared, then the session is deleted (both foreign keys refuse any other order).

use gobby_agents::run_reads::read_run_list;
use gobby_agents::run_store::{RunCandidateRead, RunCandidates};
use gobby_test_support::database::RunDatabase;
use gobby_test_support::hub_guard::HubGuard;

const MACHINE: Uuid = Uuid::from_u128(0x6000_0000_0000_0000_0000_0000_0000_0001);
const PROJECT_P: Uuid = Uuid::from_u128(0x1000_0000_0000_0000_0000_0000_0000_0001);
const PROJECT_Q: Uuid = Uuid::from_u128(0x1000_0000_0000_0000_0000_0000_0000_0002);

struct StoredFixture {
    database: RunDatabase,
    _guard: HubGuard,
}

fn stored_fixture(rows: &[String]) -> StoredFixture {
    let url = database_url_for_tests().expect("isolated test hub URL");
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
        .expect("protected test hub");
    let identity = schema_identity();
    let database = start_migrated_run_database(
        &guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |url| {
            let mut client = connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut client, "public")?.apply()?;
            Ok(())
        },
    )
    .expect("isolated migrated fixture");
    let mut client = connect_readwrite_without_grant(database.url()).expect("seed connection");
    client
        .batch_execute(&format!(
            "INSERT INTO users (id, email, name, password_hash) VALUES
               ('50000000-0000-0000-0000-000000000001', 'run-reads@example.test', 'Synthetic', 'synthetic');
             INSERT INTO machines (id, hostname, owner_user_id) VALUES
               ('{MACHINE}', 'run-reads', '50000000-0000-0000-0000-000000000001');
             INSERT INTO projects (id, name) VALUES
               ('{PROJECT_P}', 'run-reads-p'), ('{PROJECT_Q}', 'run-reads-q');
             {}",
            rows.concat()
        ))
        .expect("ordinary fixture rows");
    StoredFixture {
        database,
        _guard: guard,
    }
}

fn session_insert(id: Uuid, project: Uuid, seq: i32) -> String {
    format!(
        "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
         VALUES ('{id}', 'run-reads-{seq}', '{MACHINE}', 'codex', '{project}', {seq}, 'active');"
    )
}

fn run_insert(id: Uuid, parent: Uuid, child: Option<Uuid>, status: &str, seconds: u64) -> String {
    let child = child.map_or_else(|| "NULL".to_owned(), |child| format!("'{child}'"));
    format!(
        "INSERT INTO agent_runs
           (id, machine_id, parent_session_id, child_session_id, provider, prompt, status,
            created_at, updated_at)
         VALUES ('{id}', '{MACHINE}', '{parent}', {child}, 'fixture', '', '{status}',
                 to_timestamp({seconds}), to_timestamp({seconds}));"
    )
}

fn status_text(status: RunStatus) -> &'static str {
    match status {
        RunStatus::Queued => "queued",
        RunStatus::Pending => "pending",
        RunStatus::Running => "running",
        RunStatus::Success => "success",
        RunStatus::Error => "error",
        RunStatus::Timeout => "timeout",
        RunStatus::Cancelled => "cancelled",
    }
}

fn status_from_text(text: &str) -> RunStatus {
    match text {
        "queued" => RunStatus::Queued,
        "pending" => RunStatus::Pending,
        "running" => RunStatus::Running,
        "success" => RunStatus::Success,
        "error" => RunStatus::Error,
        "timeout" => RunStatus::Timeout,
        "cancelled" => RunStatus::Cancelled,
        other => panic!("fixture run status {other}"),
    }
}

/// Reads stored runs, then has a second connection commit `between`, each statement with the
/// row count it must touch, before the caller goes on to read sessions.
struct StoredRuns<'a> {
    pool: &'a Pool,
    between: Vec<(String, u64)>,
}

impl StoredRuns<'_> {
    async fn select(
        &self,
        tx: &Transaction<'_>,
        filter: String,
    ) -> Result<Vec<AgentRunRow>, RunReadError> {
        let rows = tx
            .query(
                &format!(
                    "SELECT id, parent_session_id, child_session_id, status, created_at
                     FROM agent_runs {filter}"
                ),
                &[],
            )
            .await?;
        let stored = rows
            .iter()
            .map(|stored| {
                let created_at: std::time::SystemTime = stored.get("created_at");
                let status: String = stored.get("status");
                let child: Option<Uuid> = stored.get("child_session_id");
                AgentRunRow {
                    parent_session_id: stored.get("parent_session_id"),
                    created_at,
                    updated_at: created_at,
                    ..row(
                        stored.get::<_, Uuid>("id").as_u128(),
                        0,
                        status_from_text(&status),
                        child.map(|child| child.as_u128()),
                    )
                }
            })
            .collect();
        self.pool
            .transaction(None, async |writer| -> Result<(), RunReadError> {
                for (statement, touched) in &self.between {
                    assert_eq!(
                        writer.execute(statement, &[]).await?,
                        *touched,
                        "{statement}"
                    );
                }
                Ok(())
            })
            .await?;
        Ok(stored)
    }
}

impl RunRowRead for StoredRuns<'_> {
    fn run_row<'a>(
        &'a self,
        tx: &'a Transaction<'_>,
        run_id: Uuid,
    ) -> BoxFut<'a, Result<Option<AgentRunRow>, RunReadError>> {
        Box::pin(async move {
            Ok(self
                .select(tx, format!("WHERE id = '{run_id}'"))
                .await?
                .into_iter()
                .next())
        })
    }
}

impl RunCandidateRead for StoredRuns<'_> {
    fn run_candidates<'a>(
        &'a self,
        tx: &'a Transaction<'_>,
        selector: &'a RunCandidates,
    ) -> BoxFut<'a, Result<Vec<AgentRunRow>, RunReadError>> {
        let filter = selector.status.map_or_else(String::new, |status| {
            format!("WHERE status = '{}'", status_text(status))
        });
        Box::pin(self.select(tx, filter))
    }
}

fn fixture_pool(url: &str) -> Pool {
    Pool::build(
        url,
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-run-reads-test".into(),
            acquire_timeout: Duration::from_secs(10),
        },
    )
    .expect("fixture pool")
}

fn fixture_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("fixture runtime")
}

fn joined(
    id: Uuid,
    parent: Uuid,
    child: Option<Uuid>,
    seconds: u64,
    child_status: Option<&str>,
) -> JoinedRunSummary {
    JoinedRunSummary {
        run: RunSummary {
            id,
            parent_session_id: parent,
            child_session_id: child,
            status: RunStatus::Running,
            created_at: UNIX_EPOCH + Duration::from_secs(seconds),
        },
        child_status: child_status.map(Into::into),
    }
}

#[test]
fn split_reads_keep_deleted_child_from_first_snapshot() {
    let parent = Uuid::from_u128(301);
    let child = Uuid::from_u128(302);
    let run = Uuid::from_u128(401);
    let fixture = stored_fixture(&[
        session_insert(parent, PROJECT_P, 1),
        session_insert(child, PROJECT_P, 2),
        run_insert(run, parent, Some(child), "running", 10),
    ]);
    let (summary, fresh) = fixture_runtime().block_on(async {
        let pool = fixture_pool(fixture.database.url());
        let reader = StoredRuns {
            pool: &pool,
            between: vec![
                (
                    format!("UPDATE agent_runs SET child_session_id = NULL WHERE id = '{run}'"),
                    1,
                ),
                (format!("DELETE FROM sessions WHERE id = '{child}'"), 1),
            ],
        };
        let summary = read_run_summary(&pool, &reader, run)
            .await
            .expect("joined run read");
        let fresh = pool
            .read_snapshot(async |tx| -> Result<_, RunReadError> {
                let reference: Option<Uuid> = tx
                    .query_one(
                        &format!("SELECT child_session_id FROM agent_runs WHERE id = '{run}'"),
                        &[],
                    )
                    .await?
                    .get(0);
                let sessions =
                    session_rows(tx, SessionSelector::SessionIds(&[child]), RowLock::None)
                        .await?
                        .len();
                Ok((reference, sessions))
            })
            .await
            .expect("fresh snapshot");
        (summary, fresh)
    });
    fixture
        .database
        .teardown()
        .expect("remove isolated fixture");
    assert_eq!(
        summary,
        Some(joined(run, parent, Some(child), 10, Some("active")))
    );
    assert_eq!(fresh, (None, 0));
}

#[test]
fn split_list_read_keeps_snapshot_order_and_limit() {
    let parent_p1 = Uuid::from_u128(311);
    let parent_p2 = Uuid::from_u128(312);
    let parent_q1 = Uuid::from_u128(313);
    let child = Uuid::from_u128(314);
    let [newest, r1, r2, r3, r4, r5] = [410, 411, 412, 413, 414, 415].map(Uuid::from_u128);
    let fixture = stored_fixture(&[
        session_insert(parent_p1, PROJECT_P, 1),
        session_insert(parent_p2, PROJECT_P, 2),
        session_insert(parent_q1, PROJECT_Q, 3),
        session_insert(child, PROJECT_P, 4),
        run_insert(r1, parent_p1, None, "running", 50),
        run_insert(r2, parent_q1, None, "running", 40),
        run_insert(r3, parent_p2, Some(child), "running", 30),
        run_insert(r4, parent_p1, None, "pending", 20),
        run_insert(r5, parent_p1, None, "running", 10),
    ]);
    let (listed, fresh) = fixture_runtime().block_on(async {
        let pool = fixture_pool(fixture.database.url());
        let reader = StoredRuns {
            pool: &pool,
            between: vec![
                (
                    format!("UPDATE agent_runs SET status = 'cancelled' WHERE id = '{r1}'"),
                    1,
                ),
                (
                    format!("UPDATE agent_runs SET child_session_id = NULL WHERE id = '{r3}'"),
                    1,
                ),
                (format!("DELETE FROM sessions WHERE id = '{child}'"), 1),
                (run_insert(newest, parent_p1, None, "running", 60), 1),
            ],
        };
        let listed = read_run_list(
            &pool,
            &reader,
            &RunCandidates {
                status: Some(RunStatus::Running),
            },
            Some(PROJECT_P),
            2,
        )
        .await
        .expect("joined list read");
        let fresh = pool
            .read_snapshot(async |tx| -> Result<_, RunReadError> {
                Ok(tx
                    .query(
                        &format!(
                            "SELECT status FROM agent_runs WHERE id IN ('{newest}', '{r1}')
                             ORDER BY created_at DESC"
                        ),
                        &[],
                    )
                    .await?
                    .iter()
                    .map(|stored| stored.get::<_, String>(0))
                    .collect::<Vec<_>>())
            })
            .await
            .expect("fresh snapshot");
        (listed, fresh)
    });
    fixture
        .database
        .teardown()
        .expect("remove isolated fixture");
    assert_eq!(
        listed,
        vec![
            joined(r1, parent_p1, None, 50, None),
            joined(r3, parent_p2, Some(child), 30, Some("active")),
        ]
    );
    assert_eq!(fresh, ["running", "cancelled"]);
}
