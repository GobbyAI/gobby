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
