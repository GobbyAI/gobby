use std::num::NonZeroUsize;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gobby_agents::run_reads::RunSummary;
use gobby_agents::run_store::{RunCandidateRead, RunCandidates, RunCursor};
use gobby_agents::runs::{
    AgentRunRow, RunReadError, RunRowRead, RunStatus, TerminalAction, store::HubRuns,
};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings, TransactionError};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_test_support::database::start_migrated_run_database;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::{Value, json};
use uuid::Uuid;

const PROJECT: Uuid = Uuid::from_u128(101);
const MACHINE: Uuid = Uuid::from_u128(201);
const PARENT: Uuid = Uuid::from_u128(301);
const CHILD: Uuid = Uuid::from_u128(302);
const CLAIMED: Uuid = Uuid::from_u128(303);
const RUN: Uuid = Uuid::from_u128(401);
const TASK: Uuid = Uuid::from_u128(501);
const TERMINAL: Uuid = Uuid::from_u128(601);
const WORKTREE: Uuid = Uuid::from_u128(701);
const CLONE: Uuid = Uuid::from_u128(801);

#[path = "run_store/child_session.rs"]
mod child_session;

fn fixture(test: impl AsyncFnOnce(&Pool)) {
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
    .expect("migrated run-store fixture database");
    let pool = Pool::build(
        database.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-run-store-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )
    .expect("run-store fixture pool");
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("run-store fixture runtime")
        .block_on(async {
            let client = pool.get().await.expect("seed connection");
            client
                .batch_execute(&format!(
                    "INSERT INTO users (id, email, name, password_hash) VALUES
                       ('50000000-0000-0000-0000-000000000001', 'run-store@example.test', 'Synthetic', 'synthetic');
                     INSERT INTO machines (id, hostname, owner_user_id) VALUES
                       ('{MACHINE}', 'fixture-run-store', '50000000-0000-0000-0000-000000000001');
                     INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'fixture-run-store');
                     INSERT INTO sessions
                       (id, external_id, machine_id, source, project_id, seq_num, status, tool_call_count, turn_count) VALUES
                       ('{PARENT}', 'run-parent', '{MACHINE}', 'codex', '{PROJECT}', 1, 'active', 81, 83),
                       ('{CHILD}', 'run-child', '{MACHINE}', 'codex', '{PROJECT}', 2, 'active', 91, 93),
                       ('{CLAIMED}', 'run-claim', '{MACHINE}', 'codex', '{PROJECT}', 3, 'active', 0, 0);"
                ))
                .await
                .expect("seed run owner and sessions");
            drop(client);
            test(&pool).await;
        });
    drop(pool);
    database
        .teardown()
        .expect("drop run-store fixture database");
}

fn at(microseconds: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_micros(42_000_000 + microseconds)
}

async fn seed_run(pool: &Pool, id: Uuid, status: &str, created_at: SystemTime) {
    let client = pool.get().await.expect("run seed connection");
    client
        .execute(
            "INSERT INTO agent_runs
               (id, machine_id, parent_session_id, provider, prompt, status,
                created_at, updated_at, tool_calls_count, turns_used)
             VALUES ($1, $2, $3, 'fixture-provider', 'fixture prompt', $4, $5, $5, NULL, NULL)",
            &[&id, &MACHINE, &PARENT, &status, &created_at],
        )
        .await
        .expect("seed synthetic run");
}

fn minimal_row(id: Uuid, status: RunStatus, created_at: SystemTime) -> AgentRunRow {
    AgentRunRow {
        id,
        parent_session_id: PARENT,
        machine_id: MACHINE,
        provider: "fixture-provider".into(),
        prompt: "fixture prompt".into(),
        status,
        created_at,
        updated_at: created_at,
        child_session_id: None,
        claimed_session_id: None,
        workflow_name: None,
        agent_name: None,
        model: None,
        requested_reasoning_effort: None,
        effective_reasoning_effort: None,
        reasoning_required: false,
        reasoning_status: "not_requested".into(),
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
    }
}

fn candidate(id: Uuid, status: RunStatus, created_at: SystemTime) -> RunSummary {
    RunSummary {
        id,
        parent_session_id: PARENT,
        child_session_id: None,
        status,
        created_at,
    }
}

fn cursor(row: &RunSummary) -> RunCursor {
    RunCursor {
        created_at: row.created_at,
        id: row.id,
    }
}

fn select(batch: usize, status: Option<RunStatus>, after: Option<RunCursor>) -> RunCandidates {
    RunCandidates {
        status,
        project: None,
        after,
        batch: NonZeroUsize::new(batch).expect("positive batch"),
    }
}

async fn read_row(pool: &Pool, id: Uuid) -> Result<Option<AgentRunRow>, RunReadError> {
    pool.read_snapshot(async |tx| HubRuns.run_row(tx, id).await)
        .await
}

async fn read_candidates(
    pool: &Pool,
    selector: RunCandidates,
) -> Result<Vec<RunSummary>, RunReadError> {
    pool.read_snapshot(async |tx| HubRuns.run_candidates(tx, &selector).await)
        .await
}

#[test]
fn populated_row_decodes_every_stored_field() {
    fixture(async |pool| {
        seed_run(pool, RUN, "error", at(101)).await;
        let client = pool.get().await.expect("populated row seed connection");
        client
            .batch_execute(&format!(
                "INSERT INTO tasks (id, project_id, title, seq_num)
                   VALUES ('{TASK}', '{PROJECT}', 'fixture task', 11);
                 INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id, project_id)
                   VALUES ('{TERMINAL}', 'native', 'gobby', 'pending', 'fixture-run-store', '{MACHINE}', '{PROJECT}');"
            ))
            .await
            .expect("seed task and terminal references");
        let metadata = json!({"fixture_token": "resume-value"});
        client
            .execute(
                "UPDATE agent_runs SET child_session_id = $2, claimed_session_id = $3,
                 workflow_name = 'fixture-workflow', agent_name = 'fixture-run-agent', model = 'fixture-model',
                 requested_reasoning_effort = 'medium', effective_reasoning_effort = 'high',
                 reasoning_required = true, reasoning_status = 'applied', reasoning_message = 'reasoning note',
                 result = 'fixture result', error = 'fixture error', tool_calls_count = 23, turns_used = 17,
                 updated_at = $4, started_at = $5, completed_at = $6, sdk_session_id = 'fixture-sdk-id',
                 continuation_prompt = 'fixture continuation', task_id = $7, pid = 4242, terminal_id = $8,
                 worktree_id = $9, clone_id = $10, timeout_seconds = 0.1, terminal_reason = 'fixture terminal reason',
                 resume_metadata_json = $11, capture_id = 'fixture capture', capture_revision = 4294967300,
                 pending_terminal_action = 'fail', pending_terminal_reason = 'fixture pending reason',
                 termination_requested_at = $12 WHERE id = $1",
                &[&RUN, &CHILD, &CLAIMED, &at(501), &at(201), &at(401), &TASK, &TERMINAL,
                  &WORKTREE, &CLONE, &metadata, &at(301)],
            )
            .await
            .expect("populate all stored run fields");
        drop(client);
        let expected = AgentRunRow {
            child_session_id: Some(CHILD),
            claimed_session_id: Some(CLAIMED),
            workflow_name: Some("fixture-workflow".into()),
            agent_name: Some("fixture-run-agent".into()),
            model: Some("fixture-model".into()),
            requested_reasoning_effort: Some("medium".into()),
            effective_reasoning_effort: Some("high".into()),
            reasoning_required: true,
            reasoning_status: "applied".into(),
            reasoning_message: Some("reasoning note".into()),
            result: Some("fixture result".into()),
            error: Some("fixture error".into()),
            tool_calls_count: 23,
            turns_used: 17,
            updated_at: at(501),
            started_at: Some(at(201)),
            completed_at: Some(at(401)),
            sdk_session_id: Some("fixture-sdk-id".into()),
            continuation_prompt: Some("fixture continuation".into()),
            task_id: Some(TASK),
            pid: Some(4242),
            terminal_id: Some(TERMINAL.to_string()),
            worktree_id: Some(WORKTREE),
            clone_id: Some(CLONE),
            timeout_seconds: Some(0.1),
            terminal_reason: Some("fixture terminal reason".into()),
            resume_metadata_json: Some(metadata),
            capture_id: Some("fixture capture".into()),
            capture_revision: 4_294_967_300,
            pending_terminal_action: Some(TerminalAction::Fail),
            pending_terminal_reason: Some("fixture pending reason".into()),
            termination_requested_at: Some(at(301)),
            ..minimal_row(RUN, RunStatus::Error, at(101))
        };
        assert_eq!(read_row(pool, RUN).await.unwrap(), Some(expected));
    });
}

#[test]
fn minimal_row_preserves_nulls_and_defaults_null_counts_to_zero() {
    fixture(async |pool| {
        seed_run(pool, RUN, "pending", at(601)).await;
        let row = read_row(pool, RUN).await.expect("minimal run query");
        assert_eq!(row, Some(minimal_row(RUN, RunStatus::Pending, at(601))));
    });
}

#[test]
fn resume_metadata_distinguishes_sql_null_json_null_and_an_object() {
    fixture(async |pool| {
        let object = json!({"fixture": [false, 3]});
        for (offset, expected) in [None, Some(Value::Null), Some(object)]
            .into_iter()
            .enumerate()
        {
            let id = Uuid::from_u128(RUN.as_u128() + offset as u128);
            seed_run(pool, id, "queued", at(701)).await;
            let client = pool.get().await.expect("metadata seed connection");
            client
                .execute(
                    "UPDATE agent_runs SET resume_metadata_json = $2 WHERE id = $1",
                    &[&id, &expected],
                )
                .await
                .expect("seed resume metadata");
            drop(client);
            let row = read_row(pool, id)
                .await
                .unwrap()
                .expect("run with seeded metadata");
            assert_eq!(row.resume_metadata_json, expected);
        }
    });
}

#[test]
fn stored_statuses_and_pending_actions_keep_all_supported_spellings() {
    fixture(async |pool| {
        let statuses = [
            ("queued", RunStatus::Queued),
            ("pending", RunStatus::Pending),
            ("running", RunStatus::Running),
            ("success", RunStatus::Success),
            ("error", RunStatus::Error),
            ("timeout", RunStatus::Timeout),
            ("cancelled", RunStatus::Cancelled),
        ];
        let actions = [
            ("complete", TerminalAction::Complete),
            ("fail", TerminalAction::Fail),
            ("timeout", TerminalAction::Timeout),
            ("cancel", TerminalAction::Cancel),
        ];
        let mut expected = Vec::new();
        for (offset, (stored, status)) in statuses.into_iter().enumerate() {
            let id = Uuid::from_u128(RUN.as_u128() + offset as u128);
            let created_at = at(801 + offset as u64);
            seed_run(pool, id, stored, created_at).await;
            let action = actions.get(offset).copied();
            if let Some((text, _)) = action {
                let client = pool.get().await.expect("pending action seed connection");
                client
                    .execute(
                        "UPDATE agent_runs SET pending_terminal_action = $2 WHERE id = $1",
                        &[&id, &text],
                    )
                    .await
                    .expect("seed pending action");
            }
            let row = read_row(pool, id)
                .await
                .unwrap()
                .expect("run with supported status");
            assert_eq!(row.status, status, "stored status {stored}");
            assert_eq!(
                row.pending_terminal_action,
                action.map(|(_, action)| action)
            );
            expected.push(candidate(id, status, created_at));
        }
        expected.reverse();
        assert_eq!(
            read_candidates(pool, select(10, None, None)).await.unwrap(),
            expected
        );
    });
}

#[test]
fn unknown_status_fails_the_row_and_the_whole_candidate_batch() {
    fixture(async |pool| {
        seed_run(pool, RUN, "fixture-unknown-status", at(901)).await;
        seed_run(pool, Uuid::from_u128(402), "running", at(902)).await;
        let row = read_row(pool, RUN).await;
        let rows = read_candidates(pool, select(2, None, None)).await;
        assert!(
            matches!(row, Err(RunReadError::Decode { column: "status" })),
            "{row:?}"
        );
        assert!(
            matches!(rows, Err(RunReadError::Decode { column: "status" })),
            "{rows:?}"
        );
    });
}

#[test]
fn missing_id_returns_none() {
    fixture(async |pool| {
        seed_run(pool, RUN, "queued", at(1001)).await;
        assert_eq!(read_row(pool, Uuid::from_u128(404)).await.unwrap(), None);
    });
}

#[test]
fn running_row_keeps_stored_counts_despite_a_live_child_session() {
    fixture(async |pool| {
        seed_run(pool, RUN, "running", at(1101)).await;
        let client = pool.get().await.expect("counts seed connection");
        client.execute("UPDATE agent_runs SET child_session_id = $2, tool_calls_count = 19, turns_used = 13 WHERE id = $1", &[&RUN, &CHILD])
            .await.expect("seed stored counts distinct from the child session's counts");
        drop(client);
        let row = read_row(pool, RUN).await.unwrap().expect("running row");
        assert_eq!(row.child_session_id, Some(CHILD));
        assert_eq!((row.tool_calls_count, row.turns_used), (19, 13));
    });
}

#[test]
fn candidates_page_by_timestamp_then_id_without_skips_or_repeats() {
    fixture(async |pool| {
        let older = Uuid::from_u128(410);
        let tied_lower = Uuid::from_u128(411);
        let tied_higher = Uuid::from_u128(412);
        let newer = Uuid::from_u128(409);
        for (id, time) in [
            (older, at(1200)),
            (tied_lower, at(1201)),
            (tied_higher, at(1201)),
            (newer, at(1202)),
        ] {
            seed_run(pool, id, "running", time).await;
        }
        let client = pool.get().await.expect("candidate child seed connection");
        client
            .execute(
                "UPDATE agent_runs SET child_session_id = $2 WHERE id = $1",
                &[&tied_higher, &CHILD],
            )
            .await
            .expect("seed candidate child");
        drop(client);
        let expected = [
            candidate(newer, RunStatus::Running, at(1202)),
            RunSummary {
                child_session_id: Some(CHILD),
                ..candidate(tied_higher, RunStatus::Running, at(1201))
            },
            candidate(tied_lower, RunStatus::Running, at(1201)),
            candidate(older, RunStatus::Running, at(1200)),
        ];
        for batch in [1, 2] {
            let mut after = None;
            for expected_page in expected.chunks(batch) {
                let rows = read_candidates(pool, select(batch, None, after))
                    .await
                    .unwrap();
                assert_eq!(rows, expected_page, "batch {batch}, after {after:?}");
                after = rows.last().map(cursor);
            }
            assert!(
                read_candidates(pool, select(batch, None, after))
                    .await
                    .unwrap()
                    .is_empty()
            );
        }
    });
}

#[test]
fn candidates_apply_status_filter_and_cursor_together() {
    fixture(async |pool| {
        let matching = Uuid::from_u128(420);
        let different_status = Uuid::from_u128(421);
        let excluded_by_cursor = Uuid::from_u128(422);
        let newest = Uuid::from_u128(423);
        seed_run(pool, matching, "success", at(1300)).await;
        seed_run(pool, different_status, "pending", at(1301)).await;
        seed_run(pool, excluded_by_cursor, "success", at(1301)).await;
        seed_run(pool, newest, "success", at(1302)).await;
        let after = RunCursor {
            id: excluded_by_cursor,
            created_at: at(1301),
        };
        let rows = read_candidates(pool, select(3, Some(RunStatus::Success), Some(after)))
            .await
            .unwrap();
        assert_eq!(rows, [candidate(matching, RunStatus::Success, at(1300))]);
    });
}

#[test]
fn exact_batch_is_full_then_the_next_page_is_empty() {
    fixture(async |pool| {
        let older = Uuid::from_u128(430);
        let newer = Uuid::from_u128(431);
        seed_run(pool, older, "pending", at(1401)).await;
        seed_run(pool, newer, "pending", at(1402)).await;
        let rows = read_candidates(pool, select(2, None, None)).await.unwrap();
        assert_eq!(
            rows,
            [
                candidate(newer, RunStatus::Pending, at(1402)),
                candidate(older, RunStatus::Pending, at(1401))
            ]
        );
        let next = read_candidates(pool, select(2, None, rows.last().map(cursor)))
            .await
            .unwrap();
        assert!(next.is_empty());
        let clamped = read_candidates(pool, select(usize::MAX, None, None))
            .await
            .unwrap();
        assert_eq!(clamped, rows);
    });
}

#[test]
fn row_and_candidates_keep_the_callers_snapshot_after_another_commit() {
    fixture(async |pool| {
        let created_at = at(1501);
        seed_run(pool, RUN, "queued", created_at).await;
        let selector = select(2, None, None);
        pool.read_snapshot(async |tx| {
            let row = HubRuns
                .run_row(tx, RUN)
                .await?
                .expect("run before concurrent change");
            let rows = HubRuns.run_candidates(tx, &selector).await?;
            assert_eq!(row.status, RunStatus::Queued);
            assert_eq!(rows, [candidate(RUN, RunStatus::Queued, created_at)]);

            let other = pool.get().await.expect("second connection");
            let changed = other
                .execute(
                    "UPDATE agent_runs SET status = 'running' WHERE id = $1",
                    &[&RUN],
                )
                .await
                .expect("commit update on the second connection");
            assert_eq!(changed, 1);
            assert_eq!(HubRuns.run_row(tx, RUN).await?, Some(row));
            assert_eq!(HubRuns.run_candidates(tx, &selector).await?, rows);
            Ok::<(), RunReadError>(())
        })
        .await
        .unwrap();
        assert_eq!(
            read_row(pool, RUN).await.unwrap().unwrap().status,
            RunStatus::Running
        );
        assert_eq!(
            read_candidates(pool, selector).await.unwrap(),
            [candidate(RUN, RunStatus::Running, created_at)]
        );
    });
}

#[test]
fn failed_statement_in_the_callers_transaction_is_a_transaction_error() {
    fixture(async |pool| {
        seed_run(pool, RUN, "running", at(1601)).await;
        let result = pool
            .read_snapshot(async |tx| {
                let failure = tx
                    .query_one("SELECT 1 / 0", &[])
                    .await
                    .expect_err("abort the snapshot");
                let row = HubRuns.run_row(tx, RUN).await;
                let rows = HubRuns.run_candidates(tx, &select(2, None, None)).await;
                assert!(matches!(row, Err(RunReadError::Transaction(_))), "{row:?}");
                assert!(
                    matches!(rows, Err(RunReadError::Transaction(_))),
                    "{rows:?}"
                );
                Err::<(), RunReadError>(failure.into())
            })
            .await;
        assert!(matches!(
            result,
            Err(RunReadError::Transaction(TransactionError::Server(_)))
        ));
    });
}

/// Python's `parent_s.project_id = %s` sits in the WHERE before its LIMIT
/// (src/gobby/storage/agents/_queries.py:393-397).
#[test]
fn candidates_apply_the_parent_project_before_the_batch_limit() {
    fixture(async |pool| {
        let other_project = Uuid::from_u128(102);
        let other_parent = Uuid::from_u128(304);
        let in_project = Uuid::from_u128(430);
        let newer_elsewhere = Uuid::from_u128(431);
        let client = pool.get().await.expect("seed connection");
        client
            .batch_execute(&format!(
                "INSERT INTO projects (id, name) VALUES ('{other_project}', 'fixture-run-store-other');
                 INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
                   VALUES ('{other_parent}', 'run-other-parent', '{MACHINE}', 'codex',
                           '{other_project}', 4, 'active');"
            ))
            .await
            .expect("seed another project's parent session");
        client
            .execute(
                "INSERT INTO agent_runs
                   (id, machine_id, parent_session_id, provider, prompt, status,
                    created_at, updated_at)
                 VALUES ($1, $2, $3, 'fixture-provider', 'fixture prompt', 'success', $4, $4)",
                &[&newer_elsewhere, &MACHINE, &other_parent, &at(1401)],
            )
            .await
            .expect("seed the newer run in another project");
        drop(client);
        seed_run(pool, in_project, "success", at(1400)).await;
        let unfiltered = read_candidates(pool, select(1, None, None)).await.unwrap();
        assert_eq!(
            unfiltered.iter().map(|row| row.id).collect::<Vec<_>>(),
            [newer_elsewhere]
        );
        let in_scope = RunCandidates {
            project: Some(PROJECT),
            ..select(1, None, None)
        };
        let rows = read_candidates(pool, in_scope).await.unwrap();
        assert_eq!(rows, [candidate(in_project, RunStatus::Success, at(1400))]);
    });
}
