use std::num::NonZeroUsize;
use std::sync::Mutex;
use std::time::{Duration, UNIX_EPOCH};

use gobby_agents::run_reads::{
    JoinedRunSummary, RunSummary, count_run_statuses, has_active_agent_wait, read_run_summary,
    select_run_summaries,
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
use gobby_agents::run_store::{RunCandidateRead, RunCandidates, RunCursor};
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
    run_insert_at(id, parent, child, status, Duration::from_secs(seconds))
}

fn run_insert_at(
    id: Uuid,
    parent: Uuid,
    child: Option<Uuid>,
    status: &str,
    elapsed: Duration,
) -> String {
    let child = child.map_or_else(|| "NULL".to_owned(), |child| format!("'{child}'"));
    let seconds = elapsed.as_secs();
    let micros = elapsed.subsec_micros();
    format!(
        "INSERT INTO agent_runs
           (id, machine_id, parent_session_id, child_session_id, provider, prompt, status,
            created_at, updated_at)
         VALUES ('{id}', '{MACHINE}', '{parent}', {child}, 'fixture', '', '{status}',
                 to_timestamp({seconds}) + {micros} * INTERVAL '1 microsecond',
                 to_timestamp({seconds}) + {micros} * INTERVAL '1 microsecond');"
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
    selectors: Mutex<Vec<RunCandidates>>,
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
        self.apply_between().await?;
        Ok(stored)
    }

    async fn apply_between(&self) -> Result<(), RunReadError> {
        if self.between.is_empty() {
            return Ok(());
        }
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
            .await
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
    ) -> BoxFut<'a, Result<Vec<RunSummary>, RunReadError>> {
        Box::pin(async move {
            let first = {
                let mut selectors = self.selectors.lock().expect("candidate selectors");
                let first = selectors.is_empty();
                selectors.push(*selector);
                first
            };
            let status = selector.status.map(status_text);
            let at = selector.after.map(|cursor| cursor.created_at);
            let id = selector.after.map(|cursor| cursor.id);
            let limit = i64::try_from(selector.batch.get()).expect("fixture batch fits bigint");
            let rows = tx
                .query(
                    "SELECT id, parent_session_id, child_session_id, status, created_at
                     FROM agent_runs
                     WHERE ($1::text IS NULL OR status = $1)
                       AND ($2::timestamptz IS NULL OR (created_at, id) < ($2, $3::uuid))
                     ORDER BY created_at DESC, id DESC LIMIT $4",
                    &[&status, &at, &id, &limit],
                )
                .await?;
            let summaries = rows
                .iter()
                .map(|row| RunSummary {
                    id: row.get("id"),
                    parent_session_id: row.get("parent_session_id"),
                    child_session_id: row.get("child_session_id"),
                    status: status_from_text(row.get("status")),
                    created_at: row.get("created_at"),
                })
                .collect();
            if first {
                self.apply_between().await?;
            }
            Ok(summaries)
        })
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
            selectors: Mutex::default(),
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
            selectors: Mutex::default(),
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
            Some(RunStatus::Running),
            Some(PROJECT_P),
            2,
            NonZeroUsize::new(8).unwrap(),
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

const PAGING_PARENT_P: Uuid = Uuid::from_u128(321);
const PAGING_PARENT_Q: Uuid = Uuid::from_u128(322);
const PAGE_SIZE: NonZeroUsize = NonZeroUsize::new(2).unwrap();

fn paging_fixture(runs: &[(Uuid, Uuid, Duration)]) -> StoredFixture {
    let mut rows = vec![
        session_insert(PAGING_PARENT_P, PROJECT_P, 1),
        session_insert(PAGING_PARENT_Q, PROJECT_Q, 2),
    ];
    rows.extend(
        runs.iter()
            .map(|&(id, parent, time)| run_insert_at(id, parent, None, "running", time)),
    );
    stored_fixture(&rows)
}

fn page_selector(after: Option<(Uuid, Duration)>) -> RunCandidates {
    RunCandidates {
        status: Some(RunStatus::Running),
        after: after.map(|(id, time)| RunCursor {
            created_at: UNIX_EPOCH + time,
            id,
        }),
        batch: PAGE_SIZE,
    }
}

fn read_paged_fixture(
    fixture: StoredFixture,
    project: Option<Uuid>,
    limit: usize,
) -> (Vec<JoinedRunSummary>, Vec<RunCandidates>) {
    let observed = fixture_runtime().block_on(async {
        let pool = fixture_pool(fixture.database.url());
        let reader = StoredRuns {
            pool: &pool,
            between: Vec::new(),
            selectors: Mutex::default(),
        };
        let rows = read_run_list(
            &pool,
            &reader,
            Some(RunStatus::Running),
            project,
            limit,
            PAGE_SIZE,
        )
        .await
        .expect("paged list");
        (
            rows,
            reader.selectors.into_inner().expect("candidate selectors"),
        )
    });
    fixture.database.teardown().expect("remove paged fixture");
    observed
}

fn listed_ids(rows: &[JoinedRunSummary]) -> Vec<Uuid> {
    rows.iter().map(|row| row.run.id).collect()
}

#[test]
fn full_project_miss_batch_does_not_end_the_list() {
    let [q1, q2, p1, p2] = [421, 422, 423, 424].map(Uuid::from_u128);
    let [t1, t2, t3, t4] = [40, 30, 20, 10].map(Duration::from_secs);
    let fixture = paging_fixture(&[
        (q1, PAGING_PARENT_Q, t1),
        (q2, PAGING_PARENT_Q, t2),
        (p1, PAGING_PARENT_P, t3),
        (p2, PAGING_PARENT_P, t4),
    ]);
    let (rows, selectors) = read_paged_fixture(fixture, Some(PROJECT_P), 2);
    assert_eq!(listed_ids(&rows), [p1, p2]);
    assert_eq!(
        selectors,
        [page_selector(None), page_selector(Some((q2, t2)))]
    );
}

#[test]
fn equal_created_at_crosses_the_cursor_in_descending_id_order() {
    let [a, b, c, d] = [431, 432, 433, 434].map(Uuid::from_u128);
    let time = Duration::from_secs(40);
    let fixture = paging_fixture(&[b, d, a, c].map(|id| (id, PAGING_PARENT_P, time)));
    let (rows, selectors) = read_paged_fixture(fixture, None, 4);
    assert_eq!(listed_ids(&rows), [d, c, b, a]);
    assert_eq!(
        selectors,
        [page_selector(None), page_selector(Some((c, time)))]
    );
}

#[test]
fn sub_millisecond_cursor_keeps_adjacent_microsecond_runs() {
    let [a, b, c, d] = [441, 442, 443, 444].map(Uuid::from_u128);
    let [t1, t2, t3, t4] =
        [40_000_004, 40_000_003, 40_000_002, 40_000_001].map(Duration::from_micros);
    let fixture = paging_fixture(&[
        (a, PAGING_PARENT_P, t1),
        (b, PAGING_PARENT_P, t2),
        (c, PAGING_PARENT_P, t3),
        (d, PAGING_PARENT_P, t4),
    ]);
    let (rows, selectors) = read_paged_fixture(fixture, None, 4);
    assert_eq!(listed_ids(&rows), [a, b, c, d]);
    assert_eq!(
        selectors,
        [page_selector(None), page_selector(Some((b, t2)))]
    );
}

#[test]
fn fills_limit_without_requesting_another_batch() {
    let [a, b, c, d, e, f] = [451, 452, 453, 454, 455, 456].map(Uuid::from_u128);
    let [t1, t2, t3, t4, t5, t6] = [60, 50, 40, 30, 20, 10].map(Duration::from_secs);
    let fixture = paging_fixture(&[
        (a, PAGING_PARENT_P, t1),
        (b, PAGING_PARENT_P, t2),
        (c, PAGING_PARENT_P, t3),
        (d, PAGING_PARENT_P, t4),
        (e, PAGING_PARENT_P, t5),
        (f, PAGING_PARENT_P, t6),
    ]);
    let (rows, selectors) = read_paged_fixture(fixture, None, 3);
    assert_eq!(
        selectors,
        [page_selector(None), page_selector(Some((b, t2)))]
    );
    assert_eq!(listed_ids(&rows), [a, b, c]);
}

#[test]
fn exact_multiple_below_limit_requests_final_empty_batch() {
    let [a, b, c, d] = [461, 462, 463, 464].map(Uuid::from_u128);
    let [t1, t2, t3, t4] = [40, 30, 20, 10].map(Duration::from_secs);
    let fixture = paging_fixture(&[
        (a, PAGING_PARENT_P, t1),
        (b, PAGING_PARENT_P, t2),
        (c, PAGING_PARENT_P, t3),
        (d, PAGING_PARENT_P, t4),
    ]);
    let (rows, selectors) = read_paged_fixture(fixture, None, 5);
    assert_eq!(
        selectors,
        [
            page_selector(None),
            page_selector(Some((b, t2))),
            page_selector(Some((d, t4))),
        ]
    );
    assert_eq!(listed_ids(&rows), [a, b, c, d]);
}

#[test]
fn second_batch_stays_in_the_first_batch_snapshot() {
    let [a, b, c, d, inserted] = [471, 472, 473, 474, 475].map(Uuid::from_u128);
    let [t1, t2, t3, t4] = [40, 30, 20, 10].map(Duration::from_secs);
    let fixture = paging_fixture(&[
        (a, PAGING_PARENT_P, t1),
        (b, PAGING_PARENT_P, t2),
        (c, PAGING_PARENT_P, t3),
        (d, PAGING_PARENT_P, t4),
    ]);
    let second = page_selector(Some((b, t2)));
    let (rows, selectors, fresh) = fixture_runtime().block_on(async {
        let pool = fixture_pool(fixture.database.url());
        let reader = StoredRuns {
            pool: &pool,
            between: vec![
                (
                    run_insert(inserted, PAGING_PARENT_P, None, "running", 25),
                    1,
                ),
                (
                    format!("UPDATE agent_runs SET status = 'cancelled' WHERE id = '{c}'"),
                    1,
                ),
            ],
            selectors: Mutex::default(),
        };
        let rows = read_run_list(
            &pool,
            &reader,
            Some(RunStatus::Running),
            Some(PROJECT_P),
            4,
            PAGE_SIZE,
        )
        .await
        .expect("paged snapshot");
        let fresh_reader = StoredRuns {
            pool: &pool,
            between: Vec::new(),
            selectors: Mutex::default(),
        };
        let fresh = pool
            .read_snapshot(async |tx| fresh_reader.run_candidates(tx, &second).await)
            .await
            .expect("second batch from a fresh snapshot");
        (
            rows,
            reader.selectors.into_inner().expect("candidate selectors"),
            fresh,
        )
    });
    fixture.database.teardown().expect("remove paged fixture");
    assert_eq!(listed_ids(&rows), [a, b, c, d]);
    assert_eq!(selectors, [page_selector(None), second]);
    assert_eq!(
        fresh.iter().map(|row| row.id).collect::<Vec<_>>(),
        [inserted, d]
    );
}

#[test]
fn zero_limit_does_not_read_candidates() {
    let fixture = paging_fixture(&[(
        Uuid::from_u128(481),
        PAGING_PARENT_P,
        Duration::from_secs(10),
    )]);
    let (rows, selectors) = read_paged_fixture(fixture, None, 0);
    assert!(rows.is_empty());
    assert!(selectors.is_empty());
}

#[test]
fn nonempty_short_batch_ends_the_list_below_limit() {
    let [a, b, c] = [491, 492, 493].map(Uuid::from_u128);
    let [t1, t2, t3] = [30, 20, 10].map(Duration::from_secs);
    let fixture = paging_fixture(&[
        (a, PAGING_PARENT_P, t1),
        (b, PAGING_PARENT_P, t2),
        (c, PAGING_PARENT_P, t3),
    ]);
    let (rows, selectors) = read_paged_fixture(fixture, None, 5);
    assert_eq!(
        selectors,
        [page_selector(None), page_selector(Some((b, t2)))]
    );
    assert_eq!(listed_ids(&rows), [a, b, c]);
}

#[test]
fn agent_wait_requires_a_subscribed_active_or_recoverable_run() -> anyhow::Result<()> {
    let [parent, observer, run, orphan] = [501, 502, 503, 504].map(Uuid::from_u128);
    let fixture = stored_fixture(&[
        session_insert(parent, PROJECT_P, 21),
        session_insert(observer, PROJECT_Q, 22),
        run_insert(run, parent, None, "running", 10),
    ]);
    fixture_runtime().block_on(async {
        let pool = fixture_pool(fixture.database.url());
        let client = pool.get().await?;
        client
            .execute(
                "INSERT INTO completion_subscribers (completion_id, session_id) VALUES ($1, $2)",
                &[&orphan, &observer],
            )
            .await?;
        let orphan_only = has_active_agent_wait(&client, observer).await?;
        client
            .execute(
                "INSERT INTO completion_subscribers (completion_id, session_id) VALUES ($1, $2)",
                &[&run, &observer],
            )
            .await?;
        let parent_without_subscription = has_active_agent_wait(&client, parent).await?;
        let cases = [
            ("queued", None, None, true),
            ("pending", None, None, true),
            ("running", None, None, true),
            ("success", Some("daemon_stop"), None, false),
            ("cancelled", None, None, false),
            ("cancelled", Some("daemon_stop"), None, true),
            (
                "cancelled",
                Some("daemon_stop"),
                Some(r#"{"daemon_stop_resume_consumed_at":""}"#),
                true,
            ),
            (
                "cancelled",
                Some("daemon_stop"),
                Some(r#"{"daemon_stop_resume_consumed_at":"fixture"}"#),
                false,
            ),
            (
                "cancelled",
                Some("daemon_stop"),
                Some(r#"{"daemon_stop_orphan_reap_requested_at":"fixture"}"#),
                false,
            ),
            (
                "cancelled",
                Some("daemon_stop"),
                Some(r#"{"daemon_stop_orphan_reap_started_at":"fixture"}"#),
                false,
            ),
            (
                "cancelled",
                Some("daemon_stop"),
                Some(r#"{"daemon_stop_orphan_reaped_at":"fixture"}"#),
                false,
            ),
        ];
        let mut actual = Vec::with_capacity(cases.len());
        for (status, reason, metadata, _) in cases {
            client
                .execute(
                    "UPDATE agent_runs SET status = $2, terminal_reason = $3,
                         resume_metadata_json = $4::text::jsonb WHERE id = $1",
                    &[&run, &status, &reason, &metadata],
                )
                .await?;
            actual.push(has_active_agent_wait(&client, observer).await?);
        }
        assert_eq!(
            (orphan_only, parent_without_subscription, actual),
            (
                false,
                false,
                Vec::from(cases.map(|(_, _, _, expected)| expected))
            )
        );
        Ok(())
    })
}

// The hub's run row read. Each case reads stored rows through `HubRunRows` inside one
// snapshot of the fixture database.

use gobby_agents::runs::TerminalAction;
use gobby_agents::runs::hub_read::HubRunRows;

const ROW_TERMINAL: Uuid = Uuid::from_u128(0x8000_0000_0000_0000_0000_0000_0000_0001);
const ROW_TASK: Uuid = Uuid::from_u128(0x7000_0000_0000_0000_0000_0000_0000_0001);

/// A stored instant `seconds` and `micros` past the epoch, as SQL and as the row reads it.
fn stored_at(seconds: u64, micros: u32) -> (String, std::time::SystemTime) {
    (
        format!("to_timestamp({seconds}) + {micros} * INTERVAL '1 microsecond'"),
        UNIX_EPOCH + Duration::new(seconds, micros * 1_000),
    )
}

fn read_stored_row(
    fixture: &StoredFixture,
    run: Uuid,
) -> Result<Option<AgentRunRow>, RunReadError> {
    fixture_runtime().block_on(async {
        let pool = fixture_pool(fixture.database.url());
        pool.read_snapshot(async |tx| -> Result<_, RunReadError> {
            Ok(HubRunRows.run_row(tx, run).await)
        })
        .await
        .expect("fixture snapshot")
    })
}

#[test]
fn hub_row_read_returns_every_stored_column() {
    let parent = Uuid::from_u128(601);
    let child = Uuid::from_u128(602);
    let claimed = Uuid::from_u128(603);
    let worktree = Uuid::from_u128(604);
    let clone = Uuid::from_u128(605);
    let run = Uuid::from_u128(901);
    let (created_sql, created_at) = stored_at(1_000, 1);
    let (updated_sql, updated_at) = stored_at(1_001, 2);
    let (started_sql, started_at) = stored_at(1_002, 3);
    let (completed_sql, completed_at) = stored_at(1_003, 4);
    let (requested_sql, requested_at) = stored_at(1_004, 5);
    let fixture = stored_fixture(&[
        session_insert(parent, PROJECT_P, 11),
        session_insert(child, PROJECT_P, 12),
        session_insert(claimed, PROJECT_P, 13),
        format!(
            "INSERT INTO tasks (id, project_id, title, seq_num)
             VALUES ('{ROW_TASK}', '{PROJECT_P}', 'Synthetic task', 1);
             INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id,
                                    project_id)
             VALUES ('{ROW_TERMINAL}', 'native', 'gobby', 'pending', 'synthetic-spawn',
                     '{MACHINE}', '{PROJECT_P}');
             INSERT INTO agent_runs
               (id, machine_id, parent_session_id, child_session_id, claimed_session_id,
                workflow_name, agent_name, provider, model, is_local,
                requested_reasoning_effort, effective_reasoning_effort, reasoning_required,
                reasoning_status, reasoning_message, status, prompt, result, error,
                tool_calls_count, turns_used, started_at, completed_at, created_at,
                updated_at, sdk_session_id, continuation_prompt, task_id, pid, worktree_id,
                clone_id, timeout_seconds, terminal_reason, resume_metadata_json, capture_id,
                capture_revision, pending_terminal_action, pending_terminal_reason,
                termination_requested_at, terminal_id)
             VALUES ('{run}', '{MACHINE}', '{parent}', '{child}', '{claimed}',
                     'fixture-workflow', 'fixture-agent', 'fixture-provider', 'fixture-model',
                     TRUE, 'high', 'medium', TRUE, 'applied', 'fixture reasoning', 'running',
                     'fixture prompt', 'fixture result', 'fixture error', 7, 3,
                     {started_sql}, {completed_sql}, {created_sql}, {updated_sql},
                     'fixture-sdk', 'fixture continuation', '{ROW_TASK}', 4321, '{worktree}',
                     '{clone}', 90.5, 'fixture_reason',
                     '{{\"execution_mode\": \"interactive\"}}', 'fixture-capture', 5, 'cancel',
                     'fixture pending', {requested_sql}, '{ROW_TERMINAL}');"
        ),
    ]);
    let expected = AgentRunRow {
        id: run,
        parent_session_id: parent,
        machine_id: MACHINE,
        provider: "fixture-provider".into(),
        prompt: "fixture prompt".into(),
        status: RunStatus::Running,
        created_at,
        updated_at,
        child_session_id: Some(child),
        claimed_session_id: Some(claimed),
        workflow_name: Some("fixture-workflow".into()),
        agent_name: Some("fixture-agent".into()),
        model: Some("fixture-model".into()),
        requested_reasoning_effort: Some("high".into()),
        effective_reasoning_effort: Some("medium".into()),
        reasoning_required: true,
        reasoning_status: "applied".into(),
        reasoning_message: Some("fixture reasoning".into()),
        result: Some("fixture result".into()),
        error: Some("fixture error".into()),
        tool_calls_count: 7,
        turns_used: 3,
        started_at: Some(started_at),
        completed_at: Some(completed_at),
        sdk_session_id: Some("fixture-sdk".into()),
        continuation_prompt: Some("fixture continuation".into()),
        task_id: Some(ROW_TASK),
        pid: Some(4321),
        terminal_id: Some(ROW_TERMINAL.to_string()),
        worktree_id: Some(worktree),
        clone_id: Some(clone),
        timeout_seconds: Some(90.5),
        terminal_reason: Some("fixture_reason".into()),
        resume_metadata_json: Some(serde_json::json!({"execution_mode": "interactive"})),
        capture_id: Some("fixture-capture".into()),
        capture_revision: 5,
        pending_terminal_action: Some(TerminalAction::Cancel),
        pending_terminal_reason: Some("fixture pending".into()),
        termination_requested_at: Some(requested_at),
        child_status: None,
        wait_kind: None,
        blocked_on_parent: None,
        last_progress_at: None,
    };

    let read = read_stored_row(&fixture, run);

    assert!(
        matches!(&read, Ok(Some(stored)) if *stored == expected),
        "stored row read: {read:?}"
    );
}

#[test]
fn hub_row_read_keeps_sql_null_apart_from_json_null() {
    let parent = Uuid::from_u128(611);
    let bare = Uuid::from_u128(911);
    let json_null = Uuid::from_u128(912);
    let (created_sql, created_at) = stored_at(2_000, 6);
    let fixture = stored_fixture(&[
        session_insert(parent, PROJECT_P, 21),
        format!(
            "INSERT INTO agent_runs
               (id, machine_id, parent_session_id, provider, prompt, status, tool_calls_count,
                turns_used, created_at, updated_at, resume_metadata_json)
             VALUES ('{bare}', '{MACHINE}', '{parent}', 'fixture', '', 'pending', NULL, NULL,
                     {created_sql}, {created_sql}, NULL),
                    ('{json_null}', '{MACHINE}', '{parent}', 'fixture', '', 'pending', NULL,
                     NULL, {created_sql}, {created_sql}, 'null'::jsonb);"
        ),
    ]);
    let stored = |id: Uuid| AgentRunRow {
        id,
        parent_session_id: parent,
        machine_id: MACHINE,
        status: RunStatus::Pending,
        created_at,
        updated_at: created_at,
        reasoning_status: "not_requested".into(),
        ..row(0, 0, RunStatus::Pending, None)
    };
    let expected = (
        stored(bare),
        AgentRunRow {
            resume_metadata_json: Some(serde_json::Value::Null),
            ..stored(json_null)
        },
    );

    let read = (
        read_stored_row(&fixture, bare),
        read_stored_row(&fixture, json_null),
    );

    assert!(
        matches!(&read, (Ok(Some(first)), Ok(Some(second)))
            if (first, second) == (&expected.0, &expected.1)),
        "stored rows read: {read:?}"
    );
}

#[test]
fn hub_row_read_answers_none_for_a_missing_run() {
    let parent = Uuid::from_u128(621);
    let fixture = stored_fixture(&[
        session_insert(parent, PROJECT_P, 31),
        run_insert(Uuid::from_u128(921), parent, None, "running", 10),
    ]);

    let read = read_stored_row(&fixture, Uuid::from_u128(922));

    assert!(matches!(read, Ok(None)), "missing run read: {read:?}");
}

#[test]
fn hub_row_read_refuses_a_status_outside_the_run_statuses() {
    let parent = Uuid::from_u128(631);
    let run = Uuid::from_u128(931);
    let fixture = stored_fixture(&[
        session_insert(parent, PROJECT_P, 41),
        run_insert(run, parent, None, "paused", 10),
    ]);

    let read = read_stored_row(&fixture, run);

    assert!(
        matches!(read, Err(RunReadError::Decode { column: "status" })),
        "unknown status read: {read:?}"
    );
}
