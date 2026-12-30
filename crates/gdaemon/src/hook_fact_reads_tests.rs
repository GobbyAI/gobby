use std::ffi::OsString;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use super::HookFactReads;
use anyhow::Result;
use gobby_ai::llm::generation::{CapabilityUnavailable, GenerationError};
use gobby_core::git_child::{GitChildError, GitExit, run_git};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_runtime::classifier::ValidationDetectionConfig;
use gobby_sessions::transcripts::raw_read::TranscriptRoots;
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use gobby_workflows::engine::FactReads;
use gobby_workflows::engine::observers::Read;
use gobby_workflows::evidence::ReverseRequest;
use gobby_workflows::seams::{NodeCheckoutBackend, NodeReadError, NodeReply, NodeRequest};
use serde_json::{Map, json};
use uuid::Uuid;

#[cfg(unix)]
#[path = "hook_fact_reads_checkout_tests.rs"]
mod checkout_changes;

const PROJECT: Uuid = Uuid::from_u128(101);
const OTHER_PROJECT: Uuid = Uuid::from_u128(102);
const MACHINE: Uuid = Uuid::from_u128(201);
const SESSION: Uuid = Uuid::from_u128(301);
const REMOTE: Uuid = Uuid::from_u128(202);
const BUDGET: Duration = Duration::from_secs(10);

#[derive(Clone, Copy)]
struct UnreachableNode;

impl NodeCheckoutBackend for UnreachableNode {
    fn read(&mut self, machine: Uuid, _request: NodeRequest) -> Result<NodeReply, NodeReadError> {
        assert_eq!(machine, REMOTE);
        Err(NodeReadError::TransportClosed)
    }
}

fn pool(url: &str) -> Result<Arc<Pool>> {
    Ok(Arc::new(Pool::build(
        url,
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-hook-fact-reads-test".into(),
            acquire_timeout: Duration::from_secs(1),
        },
    )?))
}

fn host(pool: Arc<Pool>, scope: EpochScope, deadline: Instant) -> HookFactReads<UnreachableNode> {
    HookFactReads::new(
        pool,
        scope,
        PROJECT,
        SESSION,
        Some(MACHINE),
        deadline,
        || UnreachableNode,
    )
}

fn checkout_command(path: &Path, args: &[&str]) -> Result<()> {
    let args: Vec<_> = args.iter().copied().map(OsString::from).collect();
    let output = run_git(path, &args, None, BUDGET)?;
    anyhow::ensure!(output.status == GitExit::Code(0), "fixture Git: {output:?}");
    Ok(())
}

pub(super) async fn checkout_database() -> Result<(RunDatabase, Arc<Pool>)> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let database = tokio::task::spawn_blocking(move || {
        let identity = schema_identity();
        start_migrated_run_database(
            &guard,
            identity.runner_protocol_version,
            &identity.root_hash,
            |url| {
                let mut client = connect_readwrite_without_grant(url)?;
                SchemaRunner::new(&mut client, "public")?.apply()?;
                Ok(())
            },
        )
    })
    .await??;
    let pool = pool(database.url())?;
    pool.get().await?.batch_execute(&format!(
        "INSERT INTO users (id, email, name, password_hash) VALUES
             ('00000000-0000-0000-0000-000000000001', 'fact-reads@example.test', 'Fixture', 'fixture');
         INSERT INTO machines (id, hostname, owner_user_id) VALUES
             ('{MACHINE}', 'fact-local', '00000000-0000-0000-0000-000000000001'),
             ('{REMOTE}', 'fact-remote', '00000000-0000-0000-0000-000000000001');
         INSERT INTO projects (id, name) VALUES
             ('{PROJECT}', 'fact-home'), ('{OTHER_PROJECT}', 'fact-away');
         INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status) VALUES
             ('{SESSION}', 'fact-owner', '{MACHINE}', 'codex', '{PROJECT}', 1, 'active');"
    )).await?;
    Ok((database, pool))
}

#[tokio::test]
async fn checkout_root_uses_the_admitted_origin() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let outside = temp.path().canonicalize()?;
    let root = outside.join("checkout");
    std::fs::create_dir(&root)?;
    checkout_command(&root, &["init", "-b", "main"])?;
    let file = root.join("file");
    std::fs::write(&file, "fixture")?;
    let pool = pool("postgresql://test@127.0.0.1:1/test")?;
    let deadline = Instant::now() + BUDGET;
    let reads = host(Arc::clone(&pool), EpochScope::Local, deadline);
    let remote = host(pool, EpochScope::Remote(REMOTE), deadline);
    let results = [
        reads.checkout_root(&root.to_string_lossy()).await,
        reads.checkout_root(&file.to_string_lossy()).await,
        reads
            .checkout_root(&root.join("missing/child").to_string_lossy())
            .await,
        reads.checkout_root("relative/path").await,
        reads.checkout_root(&outside.to_string_lossy()).await,
        remote.checkout_root(&root.to_string_lossy()).await,
    ];
    let expected = Read::Available(root.to_string_lossy().into_owned());
    assert_eq!(
        results,
        [
            expected.clone(),
            expected.clone(),
            expected,
            Read::Missing,
            Read::Missing,
            Read::Unavailable
        ]
    );
    Ok(())
}

#[tokio::test]
async fn git_keeps_completed_failures_and_honors_the_delivery_deadline() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    checkout_command(&root, &["init", "-b", "main"])?;
    let file = root.join("file");
    std::fs::write(&file, "fixture")?;
    let pool = pool("postgresql://test@127.0.0.1:1/test")?;
    let deadline = Instant::now() + BUDGET;
    let reads = host(Arc::clone(&pool), EpochScope::Local, deadline);
    let remote = host(Arc::clone(&pool), EpochScope::Remote(REMOTE), deadline);
    let expired = host(pool, EpochScope::Local, Instant::now());
    let cwd = root.to_string_lossy();
    let good_args = ["rev-parse", "--is-inside-work-tree"];
    let success = reads.git(&cwd, &good_args, BUDGET).await;
    assert!(
        matches!(&success, Ok(output) if output.status == GitExit::Code(0) && output.stdout == b"true\n"),
        "{success:?}"
    );
    let failure = reads
        .git(
            &cwd,
            &["rev-parse", "--verify", "refs/heads/absent"],
            BUDGET,
        )
        .await;
    assert!(
        matches!(&failure, Ok(output) if matches!(output.status, GitExit::Code(code) if code != 0) && !output.stderr.is_empty()),
        "{failure:?}"
    );
    assert_eq!(
        reads.git(&file.to_string_lossy(), &good_args, BUDGET).await,
        Err(GitChildError::SpawnFailed)
    );
    assert_eq!(
        remote.git(&cwd, &good_args, BUDGET).await,
        Err(GitChildError::SpawnFailed)
    );
    assert_eq!(
        expired.git(&cwd, &good_args, BUDGET).await,
        Err(GitChildError::TimedOut)
    );
    Ok(())
}

#[tokio::test]
async fn branch_owners_keep_distinct_read_outcomes() -> Result<()> {
    let (_database, pool) = checkout_database().await?;
    pool.get().await?.batch_execute(&format!(
        "INSERT INTO worktrees (id, project_id, machine_id, branch_name, worktree_path, agent_session_id, status) VALUES
             (gen_random_uuid(), '{PROJECT}', '{MACHINE}', 'topic', '/fixture/merged', '{SESSION}', 'merged'),
             (gen_random_uuid(), '{PROJECT}', '{REMOTE}', 'topic', '/fixture/remote', NULL, 'active'),
             (gen_random_uuid(), '{OTHER_PROJECT}', '{MACHINE}', 'foreign', '/fixture/foreign', '{SESSION}', 'active');
         INSERT INTO clones (id, project_id, machine_id, branch_name, clone_path, agent_session_id, status) VALUES
             (gen_random_uuid(), '{PROJECT}', '{MACHINE}', 'unowned', '/fixture/unowned', NULL, 'active'),
             (gen_random_uuid(), '{PROJECT}', '{MACHINE}', 'cleanup', '/fixture/cleanup', '{SESSION}', 'cleanup'),
             (gen_random_uuid(), '{PROJECT}', '{MACHINE}', 'duplicate', '/fixture/duplicate-1', '{SESSION}', 'active'),
             (gen_random_uuid(), '{PROJECT}', '{MACHINE}', 'duplicate', '/fixture/duplicate-2', '{SESSION}', 'active');"
    )).await?;
    let deadline = Instant::now() + BUDGET;
    let reads = host(Arc::clone(&pool), EpochScope::Local, deadline);
    let remote = host(pool, EpochScope::Remote(REMOTE), deadline);
    let project = PROJECT.to_string();
    let results = [
        reads.worktree_branch_owner(&project, "topic").await,
        remote.worktree_branch_owner(&project, "topic").await,
        reads.worktree_branch_owner(&project, "foreign").await,
        reads
            .worktree_branch_owner(&OTHER_PROJECT.to_string(), "foreign")
            .await,
        reads.clone_branch_owner(&project, "unowned").await,
        reads.clone_branch_owner(&project, "cleanup").await,
        reads.clone_branch_owner(&project, "duplicate").await,
    ];
    assert_eq!(
        results,
        [
            Read::Available(Some(SESSION.to_string())),
            Read::Available(None),
            Read::Missing,
            Read::Unavailable,
            Read::Available(None),
            Read::Missing,
            Read::Unavailable
        ]
    );
    Ok(())
}

#[tokio::test]
async fn main_checkout_comes_from_the_registered_worktrees_common_directory() -> Result<()> {
    let (_database, pool) = checkout_database().await?;
    let temp = tempfile::tempdir()?;
    let base = temp.path().canonicalize()?;
    let primary = base.join("primary");
    let worktree = base.join("worktree");
    std::fs::create_dir(&primary)?;
    checkout_command(&primary, &["init", "-b", "main"])?;
    checkout_command(
        &primary,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.test",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--allow-empty",
            "-m",
            "fixture",
        ],
    )?;
    checkout_command(
        &primary,
        &[
            "worktree",
            "add",
            "-b",
            "topic",
            &worktree.to_string_lossy(),
        ],
    )?;
    pool.get()
        .await?
        .execute(
            "INSERT INTO project_checkouts (machine_id, project_id, root_path) VALUES ($1, $2, $3)",
            &[&MACHINE, &PROJECT, &worktree.to_string_lossy().as_ref()],
        )
        .await?;
    let deadline = Instant::now() + BUDGET;
    let reads = host(Arc::clone(&pool), EpochScope::Local, deadline);
    let remote = host(pool, EpochScope::Remote(REMOTE), deadline);
    let project = PROJECT.to_string();
    let registered = reads.main_checkout_target(&project).await;
    let absent = remote.main_checkout_target(&project).await;
    checkout_command(&primary, &["checkout", "--detach"])?;
    let detached = reads.main_checkout_target(&project).await;
    assert_eq!(
        [registered, absent, detached],
        [
            Read::Available((primary.to_string_lossy().into_owned(), "main".into())),
            Read::Missing,
            Read::Missing
        ]
    );
    Ok(())
}

#[tokio::test]
async fn invalid_enabled_definition_cannot_supply_a_capability() -> Result<()> {
    let (_database, pool) = checkout_database().await?;
    let client = pool.get().await?;
    client
        .execute(
            "INSERT INTO session_variables (session_id, variables)
         VALUES ($1, '{\"_agent_type\": \"invalid-fact-role\"}')",
            &[&SESSION],
        )
        .await?;
    client.execute(
        "INSERT INTO agent_definitions (id, project_id, name, definition_json, enabled)
         VALUES (gen_random_uuid(), $1, 'invalid-fact-role',
                 '{\"name\": \"invalid-fact-role\", \"capabilities\": [\"fixture:*\"], \"description\": {}}', true)",
        &[&PROJECT],
    ).await?;
    drop(client);
    let reads = host(pool, EpochScope::Local, Instant::now() + BUDGET);
    assert_eq!(
        reads
            .session_has_capability(&SESSION.to_string(), "fixture:write")
            .await,
        Read::Missing
    );
    Ok(())
}

#[tokio::test]
async fn stop_wait_counts_only_live_coordination_for_the_admitted_session() -> Result<()> {
    let (_database, pool) = checkout_database().await?;
    let owner = Uuid::from_u128(302);
    let terminal_owner = Uuid::from_u128(303);
    let client = pool.get().await?;
    // Preserve stale rows to prove the reader filters them independently of the resolver.
    client
        .batch_execute(&format!(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status) VALUES
                 ('{owner}', 'coordination-owner', '{MACHINE}', 'codex', '{PROJECT}', 2, 'active'),
                 ('{terminal_owner}', 'finished-owner', '{MACHINE}', 'codex', '{PROJECT}', 3, 'completed');
             INSERT INTO coordination_waits
                 (id, waiter_session_id, owner_session_id, condition_key, coordination_key, expires_at, outcome)
             VALUES
                 ('live', '{SESSION}', '{owner}', 'live', 'live', now() + interval '1 hour', 'waiting'),
                 ('expired', '{SESSION}', '{owner}', 'expired', 'expired', now() - interval '1 hour', 'waiting'),
                 ('released', '{SESSION}', '{owner}', 'released', 'released', now() + interval '1 hour', 'released'),
                 ('finished', '{SESSION}', '{terminal_owner}', 'finished', 'finished', now() + interval '1 hour', 'waiting'),
                 ('other', '{owner}', '{SESSION}', 'other', 'other', now() + interval '1 hour', 'waiting');"
        ))
        .await?;
    let reads = host(
        Arc::clone(&pool),
        EpochScope::Local,
        Instant::now() + BUDGET,
    );
    let session = SESSION.to_string();
    let live = reads.active_coordination_wait_count(&session).await;
    let outside = reads
        .active_coordination_wait_count(&owner.to_string())
        .await;
    client
        .execute("DELETE FROM coordination_waits WHERE id = 'live'", &[])
        .await?;
    let none = reads.active_coordination_wait_count(&session).await;
    assert_eq!(
        [live, outside, none],
        [Read::Available(1), Read::Unavailable, Read::Available(0)]
    );
    Ok(())
}

#[tokio::test]
async fn stop_wait_counts_only_live_agent_subscriptions_for_the_admitted_session() -> Result<()> {
    let (_database, pool) = checkout_database().await?;
    let parent = Uuid::from_u128(302);
    let run = Uuid::from_u128(401);
    let client = pool.get().await?;
    client
        .batch_execute(&format!(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status) VALUES
                 ('{parent}', 'observer-run-parent', '{MACHINE}', 'codex', '{PROJECT}', 2, 'active');
             INSERT INTO agent_runs (id, machine_id, parent_session_id, provider, status, prompt)
             VALUES ('{run}', '{MACHINE}', '{parent}', 'codex', 'running', 'fixture');
             INSERT INTO completion_subscribers (completion_id, session_id)
             VALUES ('{run}', '{parent}'), (gen_random_uuid(), '{SESSION}');"
        ))
        .await?;
    let reads = host(
        Arc::clone(&pool),
        EpochScope::Local,
        Instant::now() + BUDGET,
    );
    let session = SESSION.to_string();
    let unsubscribed = reads.has_active_agent_wait(&session).await;
    let outside = reads.has_active_agent_wait(&parent.to_string()).await;
    client
        .execute(
            "INSERT INTO completion_subscribers (completion_id, session_id) VALUES ($1, $2)",
            &[&run, &SESSION],
        )
        .await?;
    let active = reads.has_active_agent_wait(&session).await;
    client
        .execute(
            "UPDATE agent_runs SET status = 'cancelled' WHERE id = $1",
            &[&run],
        )
        .await?;
    let cancelled = reads.has_active_agent_wait(&session).await;
    client
        .execute(
            "UPDATE agent_runs SET terminal_reason = 'daemon_stop' WHERE id = $1",
            &[&run],
        )
        .await?;
    let recoverable = reads.has_active_agent_wait(&session).await;
    let mut results = vec![unsubscribed, outside, active, cancelled, recoverable];
    for key in [
        "daemon_stop_resume_consumed_at",
        "daemon_stop_orphan_reap_requested_at",
        "daemon_stop_orphan_reap_started_at",
        "daemon_stop_orphan_reaped_at",
    ] {
        client
            .execute(
                "UPDATE agent_runs SET resume_metadata_json = jsonb_build_object($2::text, 'fixture')
                 WHERE id = $1",
                &[&run, &key],
            )
            .await?;
        results.push(reads.has_active_agent_wait(&session).await);
    }
    assert_eq!(
        results,
        [
            Read::Available(false),
            Read::Unavailable,
            Read::Available(true),
            Read::Available(false),
            Read::Available(true),
            Read::Available(false),
            Read::Available(false),
            Read::Available(false),
            Read::Available(false),
        ]
    );
    Ok(())
}

#[tokio::test]
async fn stop_wait_requires_every_resolved_project_task_to_have_a_durable_wait() -> Result<()> {
    let (_database, pool) = checkout_database().await?;
    let blocked = Uuid::from_u128(401);
    let escalated = Uuid::from_u128(402);
    let ordinary = Uuid::from_u128(403);
    let blank = Uuid::from_u128(404);
    let foreign = Uuid::from_u128(405);
    let external = Uuid::from_u128(406);
    let internal = Uuid::from_u128(407);
    let closed = Uuid::from_u128(408);
    pool.get()
        .await?
        .batch_execute(&format!(
            "INSERT INTO tasks (id, project_id, seq_num, title, is_escalated, escalation_reason, closed_at, closed_reason)
             VALUES
                 ('{blocked}', '{PROJECT}', 13, 'blocked', false, NULL, NULL, NULL),
                 ('{escalated}', '{PROJECT}', 14, 'escalated', true, ' awaiting review ', NULL, NULL),
                 ('{ordinary}', '{PROJECT}', 15, 'ordinary', false, 'reason without flag', NULL, NULL),
                 ('{blank}', '{PROJECT}', 16, 'blank reason', true, E' \\t ', NULL, NULL),
                 ('{foreign}', '{OTHER_PROJECT}', 14, 'foreign escalation', true, 'awaiting review', NULL, NULL),
                 ('{external}', '{PROJECT}', 17, 'external dependency', false, NULL, NULL, NULL),
                 ('{closed}', '{PROJECT}', 18, 'closed dependency', false, NULL, now(), 'fixture closure');
             INSERT INTO tasks (id, project_id, seq_num, title, parent_task_id)
             VALUES ('{internal}', '{PROJECT}', 19, 'internal dependency', '{ordinary}');
             INSERT INTO task_dependencies (task_id, depends_on, dep_type) VALUES
                 ('{blocked}', '{external}', 'blocks'),
                 ('{ordinary}', '{internal}', 'blocks'),
                 ('{ordinary}', '{closed}', 'blocks');"
        ))
        .await?;
    let reads = host(pool, EpochScope::Local, Instant::now() + BUDGET);
    let escalated = escalated.to_string();
    let foreign = foreign.to_string();
    let mut results = Vec::new();
    for refs in [
        &["13", escalated.as_str()][..],
        &["#13"][..],
        &["#13", "#15"][..],
        &["#16"][..],
        &["#14"][..],
        &[foreign.as_str()][..],
        &["#999"][..],
        &[][..],
    ] {
        results.push(reads.all_tasks_have_durable_stop_wait(refs).await);
    }
    assert_eq!(
        results,
        [true, true, false, false, false, false, false, false].map(Read::Available)
    );
    Ok(())
}

#[tokio::test]
async fn found_work_candidates_use_the_admitted_creator_and_preserve_raw_rows() -> Result<()> {
    let (_database, pool) = checkout_database().await?;
    let delegate = Uuid::from_u128(501);
    let ended = Uuid::from_u128(502);
    pool.get()
        .await?
        .batch_execute(&format!(
            r#"
            INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
            VALUES ('{delegate}', 'found-work-live', '{MACHINE}', 'codex', '{PROJECT}', 2, 'awaiting_handoff'),
                   ('{ended}', 'found-work-ended', '{MACHINE}', 'codex', '{PROJECT}', 3, 'expired');
            INSERT INTO tasks (id, project_id, seq_num, title, task_type, created_in_session_id, created_at, labels)
            SELECT gen_random_uuid(), '{PROJECT}', seq, title, kind, creator::uuid, created::timestamptz, labels::jsonb
            FROM (VALUES
                (12, 'raw labels', 'task', '{SESSION}', '1970-01-01T00:00:01Z', '["needs-planning",9,"custom"]'),
                (3, 'ended delegation', 'task', '{SESSION}', '1970-01-01T00:00:01Z', '[]'),
                (4, 'live delegation', 'task', '{SESSION}', '1970-01-01T00:00:01Z', '[]'),
                (5, 'at cutoff', 'task', '{SESSION}', '1970-01-01T00:00:00Z', '[]'),
                (6, 'closed', 'task', '{SESSION}', '1970-01-01T00:00:01Z', '[]'),
                (7, 'claimed', 'task', '{SESSION}', '1970-01-01T00:00:01Z', '[]'),
                (8, 'authored epic', 'epic', '{SESSION}', '1970-01-01T00:00:01Z', '[]'),
                (9, 'expanded child', 'task', '{delegate}', '1970-01-01T00:00:01Z', '["expansion-run:fixture"]'),
                (10, 'authored descendant', 'task', '{SESSION}', '1970-01-01T00:00:01Z', '[]'),
                (11, 'other creator', 'task', '{ended}', '1970-01-01T00:00:01Z', '[]')
            ) AS fixture(seq, title, kind, creator, created, labels);
            UPDATE tasks SET delegated_to_session_id = '{ended}' WHERE seq_num = 3;
            UPDATE tasks SET delegated_to_session_id = '{delegate}' WHERE seq_num = 4;
            UPDATE tasks SET closed_at = now(), closed_reason = 'fixture closed' WHERE seq_num = 6;
            UPDATE tasks SET claimed_by_session_id = '{SESSION}' WHERE seq_num = 7;
            UPDATE tasks SET parent_task_id = (SELECT id FROM tasks WHERE seq_num = 8) WHERE seq_num = 9;
            UPDATE tasks SET parent_task_id = (SELECT id FROM tasks WHERE seq_num = 9) WHERE seq_num = 10;
            "#
        ))
        .await?;
    let reads = host(pool, EpochScope::Local, Instant::now() + BUDGET);
    let cutoff = time::OffsetDateTime::UNIX_EPOCH;
    let candidates = reads
        .unclaimed_found_work_candidates(&SESSION.to_string(), cutoff)
        .await;
    let foreign = reads
        .unclaimed_found_work_candidates(&ended.to_string(), cutoff)
        .await;
    let candidates = match candidates {
        Read::Available(rows) => Some(
            rows.into_iter()
                .map(|row| (row.seq_num, row.labels))
                .collect::<Vec<_>>(),
        ),
        Read::Missing | Read::Unavailable => None,
    };
    assert_eq!(
        (candidates, matches!(foreign, Read::Unavailable)),
        (
            Some(vec![
                (Some(3), serde_json::json!([])),
                (Some(12), serde_json::json!(["needs-planning", 9, "custom"])),
            ]),
            true
        )
    );
    Ok(())
}

#[tokio::test]
async fn found_work_assistant_reads_the_raw_admitted_row() -> Result<()> {
    let (_database, pool) = checkout_database().await?;
    let assistant = format!("  {}\n", "é".repeat(5000));
    let handoff = "  # Handoff\n\n";
    pool.get()
        .await?
        .execute(
            "UPDATE sessions SET last_assistant_content = $2, handoff_markdown = $3 WHERE id = $1",
            &[&SESSION, &assistant, &handoff],
        )
        .await?;
    let reads = host(
        Arc::clone(&pool),
        EpochScope::Local,
        Instant::now() + BUDGET,
    );
    let read = reads.found_work_assistant_row(&SESSION.to_string()).await;
    let malformed = reads.found_work_assistant_row("invalid-id").await;
    let foreign = reads
        .found_work_assistant_row(&Uuid::from_u128(999).to_string())
        .await;
    let preserves_text = matches!(read, Read::Available(row)
        if row.last_assistant_content.as_deref() == Some(assistant.as_str())
            && row.handoff_markdown.as_deref() == Some(handoff));
    assert_eq!(
        (
            preserves_text,
            matches!(malformed, Read::Unavailable),
            matches!(foreign, Read::Unavailable)
        ),
        (true, true, true)
    );
    pool.get()
        .await?
        .execute("DELETE FROM sessions WHERE id = $1", &[&SESSION])
        .await?;
    assert!(matches!(
        reads.found_work_assistant_row(&SESSION.to_string()).await,
        Read::Missing
    ));
    Ok(())
}

#[tokio::test]
async fn found_work_confirmation_without_a_provider_is_unavailable() -> Result<()> {
    let pool = pool("postgresql://test@127.0.0.1:1/test")?;
    let reads = host(pool, EpochScope::Local, Instant::now() + BUDGET);
    let verdict = reads
        .confirm_found_work_shirk("The build failed. Should I fix it?", "Check the build.")
        .await;
    assert_eq!(verdict, Read::Unavailable);
    Ok(())
}

const CONFIRMATION_MESSAGE: &str = "The build failed. Should I fix it?";
const CONFIRMATION_PROMPT: &str = "Check the build.";

fn confirmation_host(deadline: Instant) -> Result<HookFactReads<UnreachableNode>> {
    Ok(host(
        pool("postgresql://test@127.0.0.1:1/test")?,
        EpochScope::Local,
        deadline,
    ))
}

async fn confirmation_verdict(block: bool) -> Result<Read<bool>> {
    let mut reads = confirmation_host(Instant::now() + BUDGET)?;
    reads.stop_confirmation = Some(Box::new(move |message, prompt, remaining| {
        assert_eq!(
            (message, prompt),
            (CONFIRMATION_MESSAGE, CONFIRMATION_PROMPT)
        );
        assert!(!remaining.is_zero() && remaining <= BUDGET);
        Box::pin(async move {
            Ok(Map::from_iter([
                ("block".into(), json!(block)),
                ("reason".into(), json!("test verdict")),
            ]))
        })
    }));
    Ok(reads
        .confirm_found_work_shirk(CONFIRMATION_MESSAGE, CONFIRMATION_PROMPT)
        .await)
}

#[tokio::test]
async fn found_work_confirmation_accepts_explicit_block() -> Result<()> {
    assert_eq!(confirmation_verdict(true).await?, Read::Available(true));
    Ok(())
}

#[tokio::test]
async fn found_work_confirmation_accepts_explicit_allow() -> Result<()> {
    assert_eq!(confirmation_verdict(false).await?, Read::Available(false));
    Ok(())
}

#[tokio::test]
async fn found_work_confirmation_refuses_unusable_output() -> Result<()> {
    let cases = [
        Err(GenerationError::Unavailable(CapabilityUnavailable {
            provider: None,
            model: None,
            reason: None,
        })),
        Err(GenerationError::Failed("test failure".into())),
        Ok(Map::from_iter([("reason".into(), json!("test verdict"))])),
        Ok(Map::from_iter([
            ("block".into(), json!("true")),
            ("reason".into(), json!("test verdict")),
        ])),
    ];

    let mut received = Vec::new();
    for output in cases {
        let called = Arc::new(AtomicBool::new(false));
        let observed = Arc::clone(&called);
        let mut reads = confirmation_host(Instant::now() + BUDGET)?;
        reads.stop_confirmation = Some(Box::new(move |_, _, _| {
            observed.store(true, Ordering::Relaxed);
            let output = output.clone();
            Box::pin(async move { output })
        }));
        let verdict = reads
            .confirm_found_work_shirk(CONFIRMATION_MESSAGE, CONFIRMATION_PROMPT)
            .await;
        received.push((called.load(Ordering::Relaxed), verdict));
    }
    assert_eq!(received, vec![(true, Read::Unavailable); 4]);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn found_work_confirmation_refuses_after_deadline() -> Result<()> {
    let called = Arc::new(AtomicBool::new(false));
    let observed = Arc::clone(&called);
    let mut reads = confirmation_host(Instant::now() + BUDGET)?;
    reads.stop_confirmation = Some(Box::new(move |_, _, _| {
        observed.store(true, Ordering::Relaxed);
        Box::pin(std::future::pending())
    }));
    let verdict = tokio::time::timeout(
        BUDGET * 2,
        reads.confirm_found_work_shirk(CONFIRMATION_MESSAGE, CONFIRMATION_PROMPT),
    )
    .await?;
    assert_eq!(
        (called.load(Ordering::Relaxed), verdict),
        (true, Read::Unavailable)
    );
    Ok(())
}

#[tokio::test]
async fn found_work_confirmation_skips_provider_after_expiry() -> Result<()> {
    let mut reads = confirmation_host(Instant::now() - BUDGET)?;
    reads.stop_confirmation = Some(Box::new(|_, _, _| panic!("confirmation budget expired")));
    let verdict = reads
        .confirm_found_work_shirk(CONFIRMATION_MESSAGE, CONFIRMATION_PROMPT)
        .await;
    assert_eq!(verdict, Read::Unavailable);
    Ok(())
}

#[tokio::test]
async fn found_work_linked_tasks_return_admitted_close_and_deferral_fields() -> Result<()> {
    let (_database, pool) = checkout_database().await?;
    let reads = host(
        Arc::clone(&pool),
        EpochScope::Local,
        Instant::now() + BUDGET,
    );
    let session = SESSION.to_string();
    let empty = reads.found_work_linked_tasks(&session).await;
    pool.get()
        .await?
        .batch_execute(&format!(
            r#"
        INSERT INTO tasks (id, project_id, seq_num, title, created_in_session_id,
                           closed_in_session_id, closed_at, closed_reason, labels)
        VALUES (gen_random_uuid(), '{PROJECT}', 1, 'linked', '{SESSION}', '{SESSION}',
                '1970-01-01T00:00:05Z', 'fixture', '["needs-planning","custom"]'),
               (gen_random_uuid(), '{PROJECT}', 2, 'unlinked', '{SESSION}', '{SESSION}',
                '1970-01-01T00:00:06Z', 'fixture', '["needs-decision"]');
        INSERT INTO session_tasks (session_id, task_id, action)
        SELECT '{SESSION}', id, link.action
        FROM tasks CROSS JOIN (VALUES ('created'), ('closed')) AS link(action)
        WHERE seq_num = 1;
        "#
        ))
        .await?;
    let linked = reads.found_work_linked_tasks(&session).await;
    let foreign = reads
        .found_work_linked_tasks(&Uuid::from_u128(999).to_string())
        .await;
    let rows = match linked {
        Read::Available(rows) => Some(
            rows.into_iter()
                .map(|row| {
                    (
                        row.created_in_session_id,
                        row.closed_in_session_id,
                        row.closed_at,
                        row.labels,
                    )
                })
                .collect::<Vec<_>>(),
        ),
        Read::Missing | Read::Unavailable => None,
    };
    let row = (
        Some(session.clone()),
        Some(session),
        Some(time::OffsetDateTime::from_unix_timestamp(5)?),
        vec!["needs-planning".to_owned(), "custom".to_owned()],
    );
    assert_eq!(
        (
            rows,
            matches!(empty, Read::Available(rows) if rows.is_empty()),
            matches!(foreign, Read::Unavailable)
        ),
        (Some(vec![row.clone(), row]), true, true)
    );
    Ok(())
}

#[tokio::test]
async fn found_work_discovered_links_keep_foreign_disposition_fields() -> Result<()> {
    let (_database, pool) = checkout_database().await?;
    let other = Uuid::from_u128(303);
    pool.get()
        .await?
        .batch_execute(&format!(
        "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
         VALUES ('{other}', 'found-work-creator', '{MACHINE}', 'codex', '{PROJECT}', 2, 'active');
         INSERT INTO tasks (id, project_id, seq_num, title, description, created_in_session_id,
                            created_at, delegated_to_session_id)
         VALUES (gen_random_uuid(), '{PROJECT}', 1, 'Repair fixture.rs', 'Foreign validation',
                 '{other}', '1970-01-01T00:00:02.123456Z', '{SESSION}');
         INSERT INTO session_tasks (session_id, task_id, action, created_at)
         SELECT '{SESSION}', id, 'discovered', '1970-01-01T00:00:03.654321Z'
         FROM tasks WHERE seq_num = 1;"
    ))
        .await?;
    let reads = host(pool, EpochScope::Local, Instant::now() + BUDGET);
    let links = reads.found_work_linked_tasks(&SESSION.to_string()).await;
    let actual = match links {
        Read::Available(rows) => Some(
            rows.into_iter()
                .map(|row| {
                    (
                        row.action,
                        row.link_created_at,
                        row.created_at,
                        row.title,
                        row.description,
                        row.created_in_session_id,
                        row.delegated_to_session_id,
                    )
                })
                .collect::<Vec<_>>(),
        ),
        Read::Missing | Read::Unavailable => None,
    };
    assert_eq!(
        actual,
        Some(vec![(
            "discovered".to_owned(),
            Some(time::OffsetDateTime::from_unix_timestamp_nanos(
                3_654_321_000
            )?),
            Some(time::OffsetDateTime::from_unix_timestamp_nanos(
                2_123_456_000
            )?),
            "Repair fixture.rs".to_owned(),
            Some("Foreign validation".to_owned()),
            Some(other.to_string()),
            Some(SESSION.to_string()),
        )])
    );
    Ok(())
}

#[tokio::test]
async fn found_work_liveness_uses_foreign_session_status_and_distinguishes_missing() -> Result<()> {
    let (_database, pool) = checkout_database().await?;
    let live = Uuid::from_u128(303);
    let ended = Uuid::from_u128(304);
    pool.get().await?.batch_execute(&format!(
        "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
         VALUES ('{live}', 'found-work-live', '{MACHINE}', 'codex', '{PROJECT}', 2, 'awaiting_handoff'),
                ('{ended}', 'found-work-ended', '{MACHINE}', 'codex', '{PROJECT}', 3, 'expired');"
    )).await?;
    let reads = host(pool, EpochScope::Local, Instant::now() + BUDGET);
    assert_eq!(
        [
            reads.found_work_session_live(&live.to_string()).await,
            reads.found_work_session_live(&ended.to_string()).await,
            reads
                .found_work_session_live(&Uuid::from_u128(999).to_string())
                .await,
            reads.found_work_session_live("invalid-id").await,
        ],
        [
            Read::Available(true),
            Read::Available(false),
            Read::Missing,
            Read::Unavailable
        ]
    );
    Ok(())
}

#[tokio::test]
async fn found_work_scratchpad_scope_uses_local_temp_and_checkout_boundaries() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let scratch = root.join("CoDeX-ScRaTcHpAd-proof");
    let project = scratch.join("checkout");
    let scratch_test = scratch.join("probe.rs");
    let project_test = project.join("test.rs");
    let plain_temp = root.join("plain.rs");
    std::fs::create_dir_all(&project)?;
    std::fs::write(&scratch_test, "fixture")?;
    std::fs::write(&project_test, "fixture")?;
    std::fs::write(&plain_temp, "fixture")?;
    let project = project.to_str().expect("UTF-8 fixture");
    let scratch_test = scratch_test.to_str().expect("UTF-8 fixture");
    let project_test = project_test.to_str().expect("UTF-8 fixture");
    let plain_temp = plain_temp.to_str().expect("UTF-8 fixture");
    let pool = pool("postgresql://test@127.0.0.1:1/test")?;
    let local = host(
        Arc::clone(&pool),
        EpochScope::Local,
        Instant::now() + BUDGET,
    );
    let remote = host(pool, EpochScope::Remote(REMOTE), Instant::now() + BUDGET);
    assert_eq!(
        [
            local
                .found_work_scratchpad_scope(Some(project), &[scratch_test])
                .await,
            local
                .found_work_scratchpad_scope(Some(project), &[project_test])
                .await,
            local
                .found_work_scratchpad_scope(Some(project), &[scratch_test, plain_temp])
                .await,
            remote
                .found_work_scratchpad_scope(Some(project), &[scratch_test])
                .await,
        ],
        [
            Read::Available(true),
            Read::Available(false),
            Read::Available(false),
            Read::Unavailable
        ]
    );
    Ok(())
}

#[tokio::test]
async fn found_work_stop_session_reads_admitted_project_and_creation_time() -> Result<()> {
    let (_database, pool) = checkout_database().await?;
    pool.get()
        .await?
        .execute(
            "UPDATE sessions SET created_at = '1970-01-01T00:00:03.123456Z' WHERE id = $1",
            &[&SESSION],
        )
        .await?;
    let reads = host(pool, EpochScope::Local, Instant::now() + BUDGET);
    let bound = reads.found_work_stop_session(&SESSION.to_string()).await;
    let foreign = reads
        .found_work_stop_session(&Uuid::from_u128(999).to_string())
        .await;
    let admitted = match bound {
        Read::Available(row) => Some((row.project_id, row.created_at)),
        Read::Missing | Read::Unavailable => None,
    };
    assert_eq!(
        (admitted, matches!(foreign, Read::Unavailable)),
        (
            Some((
                Some(PROJECT.to_string()),
                time::OffsetDateTime::from_unix_timestamp_nanos(3_123_456_000)?
            )),
            true
        )
    );
    Ok(())
}

#[tokio::test]
async fn found_work_validation_settings_use_the_typed_daemon_snapshot() -> Result<()> {
    let settings: ValidationDetectionConfig = serde_json::from_value(serde_json::json!({
        "builtin_matchers_enabled": false,
        "recognized_wrappers": ["fixture-run"],
    }))?;
    let pool = pool("postgresql://test@127.0.0.1:1/test")?;
    let unbound = host(
        Arc::clone(&pool),
        EpochScope::Local,
        Instant::now() + BUDGET,
    );
    let reads = host(pool, EpochScope::Local, Instant::now() + BUDGET).with_stop_evidence(
        settings.clone(),
        TranscriptRoots {
            transcript_roots: &[],
            archive_dir: Path::new(""),
        },
    );
    assert_eq!(
        [
            reads.found_work_validation_settings().await,
            unbound.found_work_validation_settings().await
        ],
        [Read::Available(settings), Read::Unavailable]
    );
    Ok(())
}

#[tokio::test]
async fn found_work_project_metadata_distinguishes_absence_from_admission_refusal() -> Result<()> {
    let (_database, pool) = checkout_database().await?;
    let temp = tempfile::tempdir()?;
    let checkout = temp.path().join("assigned");
    let foreign = temp.path().join("unregistered");
    std::fs::create_dir_all(checkout.join(".gobby"))?;
    std::fs::create_dir_all(foreign.join(".gobby"))?;
    let checkout = checkout.canonicalize()?;
    let checkout_path = checkout.to_str().expect("UTF-8 fixture");
    let foreign_path = foreign.to_str().expect("UTF-8 fixture");
    pool.get()
        .await?
        .execute(
            "INSERT INTO project_checkouts (machine_id, project_id, root_path) VALUES ($1, $2, $3)",
            &[&MACHINE, &PROJECT, &checkout_path],
        )
        .await?;
    let reads = host(
        Arc::clone(&pool),
        EpochScope::Local,
        Instant::now() + BUDGET,
    );
    let expired = host(Arc::clone(&pool), EpochScope::Local, Instant::now());
    let remote = host(pool, EpochScope::Remote(REMOTE), Instant::now() + BUDGET);
    let absent = reads.found_work_project_metadata(checkout_path).await;
    let metadata = serde_json::json!({"id": PROJECT, "verification": {"test": "fixture verify"}});
    let encoded = serde_json::to_vec(&metadata)?;
    let marker = checkout.join(".gobby/project.json");
    std::fs::write(&marker, &encoded)?;
    std::fs::write(foreign.join(".gobby/project.json"), &encoded)?;
    let admitted = reads.found_work_project_metadata(checkout_path).await;
    let remote = remote.found_work_project_metadata(checkout_path).await;
    let expired = expired.found_work_project_metadata(checkout_path).await;
    let unregistered = reads.found_work_project_metadata(foreign_path).await;
    std::fs::write(&marker, json!({"id": OTHER_PROJECT}).to_string())?;
    let wrong_id = reads.found_work_project_metadata(checkout_path).await;
    std::fs::write(&marker, b"{")?;
    let invalid = reads.found_work_project_metadata(checkout_path).await;
    assert_eq!(
        [absent, admitted, remote, expired],
        [
            Read::Missing,
            Read::Available(metadata.as_object().expect("object fixture").clone()),
            Read::Unavailable,
            Read::Unavailable
        ]
    );
    assert_eq!(
        [unregistered, wrong_id, invalid],
        [Read::Missing, Read::Missing, Read::Missing],
        "a certain answer without usable settings means the defaults, as in Python"
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn found_work_project_metadata_waits_for_a_trusted_read() -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt, symlink};

    let (_database, pool) = checkout_database().await?;
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let path = root.to_str().expect("UTF-8 fixture");
    let gobby = root.join(".gobby");
    std::fs::create_dir(&gobby)?;
    let metadata = json!({"id": PROJECT});
    std::fs::write(gobby.join("project.json"), metadata.to_string())?;
    pool.get()
        .await?
        .execute(
            "INSERT INTO project_checkouts (machine_id, project_id, root_path) VALUES ($1, $2, $3)",
            &[&MACHINE, &PROJECT, &path],
        )
        .await?;
    let reads = host(pool, EpochScope::Local, Instant::now() + BUDGET);

    let lock = gobby.join(".project.json.lock");
    symlink(root.join("elsewhere"), &lock)?;
    let lock_invalid = reads.found_work_project_metadata(path).await;
    std::fs::remove_file(&lock)?;

    let recovery = gobby.join(".project-update-recovery");
    std::fs::write(&recovery, "")?;
    let recovery_invalid = reads.found_work_project_metadata(path).await;
    std::fs::remove_file(&recovery)?;

    std::fs::DirBuilder::new().mode(0o700).create(&recovery)?;
    std::fs::write(recovery.join("interrupted"), "")?;
    let pending_recovery = reads.found_work_project_metadata(path).await;
    std::fs::remove_dir_all(&recovery)?;

    assert_eq!(
        [lock_invalid, recovery_invalid, pending_recovery],
        [Read::Unavailable, Read::Unavailable, Read::Unavailable]
    );
    assert_eq!(
        reads.found_work_project_metadata(path).await,
        Read::Available(metadata.as_object().expect("object fixture").clone()),
        "the repaired folder is read again"
    );
    Ok(())
}

#[tokio::test]
async fn found_work_project_metadata_reads_registered_worktrees_and_clones() -> Result<()> {
    let (_database, pool) = checkout_database().await?;
    let temp = tempfile::tempdir()?;
    let base = temp.path().canonicalize()?;
    let metadata = json!({"id": PROJECT, "verification": {"test": "fixture verify"}});
    let encoded = serde_json::to_vec(&metadata)?;
    let folder = |name: &str| -> Result<String> {
        let root = base.join(name);
        std::fs::create_dir_all(root.join(".gobby"))?;
        std::fs::write(root.join(".gobby/project.json"), &encoded)?;
        Ok(root.to_str().expect("UTF-8 fixture").to_owned())
    };
    let worktree = folder("worktree")?;
    let clone = folder("clone")?;
    let other_machine = folder("other-machine")?;
    let other_project = folder("other-project")?;
    let client = pool.get().await?;
    for (path, machine, project, status) in [
        // Python reads the folder of a worktree in any state.
        (&worktree, MACHINE, PROJECT, "stale"),
        (&other_machine, REMOTE, PROJECT, "active"),
        (&other_project, MACHINE, OTHER_PROJECT, "active"),
    ] {
        client
            .execute(
                "INSERT INTO worktrees (id, project_id, machine_id, branch_name, worktree_path,
                                        base_branch, status, last_activity_at, workspace_role)
                 VALUES ($1, $2, $3, $4, $4, 'main', $5, now(), 'task')",
                &[&Uuid::new_v4(), &project, &machine, path, &status],
            )
            .await?;
    }
    client
        .execute(
            "INSERT INTO clones (id, project_id, machine_id, branch_name, clone_path,
                                 base_branch, remote_url, status, workspace_role)
             VALUES ($1, $2, $3, 'fixture', $4, 'main', 'fixture-remote', 'active', 'task')",
            &[&Uuid::new_v4(), &PROJECT, &MACHINE, &clone],
        )
        .await?;
    drop(client);
    let deadline = Instant::now() + BUDGET;
    let reads = host(Arc::clone(&pool), EpochScope::Local, deadline);
    let remote = host(pool, EpochScope::Remote(REMOTE), deadline);
    let expected = Read::Available(metadata.as_object().expect("object fixture").clone());
    assert_eq!(
        [
            reads.found_work_project_metadata(&worktree).await,
            reads.found_work_project_metadata(&clone).await,
        ],
        [expected.clone(), expected.clone()],
        "a registered worktree and clone of this machine and project",
    );
    for refused in [
        reads.found_work_project_metadata(&other_machine).await,
        reads.found_work_project_metadata(&other_project).await,
        remote.found_work_project_metadata(&worktree).await,
    ] {
        assert_ne!(refused, expected);
    }
    Ok(())
}

#[tokio::test]
async fn found_work_transcript_reader_is_bound_to_the_local_session_and_scope() -> Result<()> {
    let (_database, pool) = checkout_database().await?;
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let transcript = root.join("session.jsonl");
    let path = transcript.to_str().expect("UTF-8 fixture");
    let contents = "{\"type\":\"fixture\"}\n";
    std::fs::write(&transcript, contents)?;
    pool.get()
        .await?
        .execute(
            "UPDATE sessions SET transcript_path = $2 WHERE id = $1",
            &[&SESSION, &path],
        )
        .await?;
    let other_session = Uuid::from_u128(999);
    let other_transcript = root.join("other-session.jsonl");
    std::fs::write(&other_transcript, contents)?;
    let other_path = other_transcript.to_str().expect("UTF-8 fixture");
    pool.get()
        .await?
        .execute(
            "INSERT INTO sessions
                 (id, external_id, machine_id, source, project_id, seq_num, status, transcript_path)
             VALUES ($1, 'fact-other-owner', $2, 'codex', $3, 2, 'active', $4)",
            &[&other_session, &MACHINE, &PROJECT, &other_path],
        )
        .await?;
    let other_session = other_session.to_string();
    let roots = [root];
    let settings: ValidationDetectionConfig = serde_json::from_value(serde_json::json!({}))?;
    let bind = |origin, transcript_roots| {
        host(Arc::clone(&pool), origin, Instant::now() + BUDGET).with_stop_evidence(
            settings.clone(),
            TranscriptRoots {
                transcript_roots,
                archive_dir: temp.path(),
            },
        )
    };
    let local = bind(EpochScope::Local, &roots);
    let remote = bind(EpochScope::Remote(REMOTE), &roots);
    let untrusted = bind(EpochScope::Local, &[]);
    let session = SESSION.to_string();
    let transcript = local.found_work_transcript(&session).await;
    let other = local.found_work_transcript(&other_session).await;
    let remote = remote.found_work_transcript(&session).await;
    let untrusted = untrusted.found_work_transcript(&session).await;
    let actual = match transcript {
        Read::Available((scope, mut reader)) => {
            let mut payload = String::new();
            {
                let mut handle = reader
                    .open_reverse(&ReverseRequest {
                        scope: &scope,
                        needle: "fixture",
                        chunk_bytes: 1024,
                    })
                    .map_err(|_| anyhow::anyhow!("bound reader refused its scope"))?;
                std::io::Read::read_to_string(&mut handle, &mut payload)?;
            }
            let wrong = gobby_workflows::evidence::TranscriptScope {
                session: other_session,
                ..scope.clone()
            };
            let refuses_wrong = reader
                .open_reverse(&ReverseRequest {
                    scope: &wrong,
                    needle: "fixture",
                    chunk_bytes: 1024,
                })
                .is_err();
            Some((
                scope.session,
                scope.transcript,
                scope.provider,
                payload,
                refuses_wrong,
            ))
        }
        Read::Missing | Read::Unavailable => None,
    };
    assert_eq!(
        (
            actual,
            matches!(other, Read::Unavailable),
            matches!(remote, Read::Unavailable),
            matches!(untrusted, Read::Unavailable)
        ),
        (
            Some((
                session,
                path.to_owned(),
                "codex".to_owned(),
                contents.to_owned(),
                true
            )),
            true,
            true,
            true
        )
    );
    Ok(())
}

#[cfg(unix)]
mod ownership {
    use std::collections::{BTreeMap, BTreeSet};

    use gobby_workflows::engine::OwnershipReadError;
    use gobby_workflows::seams::{CheckoutFacts, PathFact, PathKind};

    use super::*;

    const REMOTE_CHECKOUT: &str = "/fixture/node-checkout";
    const HELLO_BLOB: &str = "ce013625030ba8dba906f756967f9e9ca394464a";

    struct OwnershipNode;

    impl NodeCheckoutBackend for OwnershipNode {
        fn read(
            &mut self,
            machine: Uuid,
            request: NodeRequest,
        ) -> Result<NodeReply, NodeReadError> {
            assert_eq!(machine, REMOTE);
            let NodeRequest::Files {
                paths, read_limit, ..
            } = request
            else {
                return Err(NodeReadError::TransportClosed);
            };
            let files = paths
                .into_iter()
                .map(|path| {
                    let name = path.rsplit('/').next().unwrap_or_default();
                    let (kind, content, truncated) = match name {
                        "fixture.txt" => (PathKind::File, Some(b"hello\n".to_vec()), false),
                        "partial.txt" => (PathKind::File, Some(b"hello".to_vec()), true),
                        "unreadable.txt" => (PathKind::File, None, false),
                        "nested" => (PathKind::Dir, None, false),
                        "dangling" => (PathKind::Other, None, false),
                        "outside" => (PathKind::Outside, None, false),
                        _ => (PathKind::Missing, None, false),
                    };
                    let resolved = if Path::new(&path).is_absolute() {
                        path.clone()
                    } else {
                        format!("{REMOTE_CHECKOUT}/{path}")
                    };
                    let inside = kind != PathKind::Outside;
                    PathFact {
                        path,
                        resolved,
                        kind,
                        checkout_root: inside.then(|| REMOTE_CHECKOUT.into()),
                        git_common_dir: inside.then(|| format!("{REMOTE_CHECKOUT}/.git")),
                        project_root: inside.then(|| REMOTE_CHECKOUT.into()),
                        project_id: inside.then(|| PROJECT.to_string()),
                        data: read_limit.and(content),
                        truncated: read_limit.is_some() && truncated,
                    }
                })
                .collect();
            Ok(NodeReply::Files(CheckoutFacts {
                root: REMOTE_CHECKOUT.into(),
                project_id: PROJECT.to_string(),
                home: "/fixture".into(),
                temp_dir: "/tmp".into(),
                files,
            }))
        }
    }

    fn ownership_node_host(pool: Arc<Pool>, deadline: Instant) -> HookFactReads<OwnershipNode> {
        HookFactReads::new(
            pool,
            EpochScope::Remote(REMOTE),
            PROJECT,
            SESSION,
            Some(MACHINE),
            deadline,
            || OwnershipNode,
        )
    }

    fn ownership_checkout(root: &Path) -> Result<()> {
        use std::os::unix::fs::symlink;

        std::fs::create_dir_all(root.join(".gobby"))?;
        std::fs::write(
            root.join(".gobby/project.json"),
            serde_json::json!({"id": PROJECT}).to_string(),
        )?;
        checkout_command(root, &["init", "-b", "main"])?;
        std::fs::write(root.join("fixture.txt"), b"hello\n")?;
        std::fs::create_dir(root.join("nested"))?;
        symlink("missing-target", root.join("dangling"))?;
        Ok(())
    }

    #[tokio::test]
    async fn ownership_path_kinds_are_ordered_and_admitted_on_each_origin() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let parent = temp.path().canonicalize()?;
        let root = parent.join("checkout");
        ownership_checkout(&root)?;
        let outside = parent.join("outside");
        std::fs::write(&outside, "fixture")?;
        let pool = pool("postgresql://test@127.0.0.1:1/test")?;
        let deadline = Instant::now() + BUDGET;
        let local = host(Arc::clone(&pool), EpochScope::Local, deadline);
        let remote = ownership_node_host(pool, deadline);
        let [file, dir, link, absent] = ["fixture.txt", "nested", "dangling", "missing"];
        let local = local
            .path_kinds(
                Some(&root.to_string_lossy()),
                &[file, dir, link, absent, &outside.to_string_lossy(), file],
            )
            .await;
        let remote = remote
            .path_kinds(
                Some(REMOTE_CHECKOUT),
                &[file, dir, link, absent, "/fixture/outside", file],
            )
            .await;
        let expected = [
            PathKind::File,
            PathKind::Dir,
            PathKind::Other,
            PathKind::Missing,
            PathKind::Outside,
            PathKind::File,
        ];
        assert!(
            matches!(&local, Ok(kinds) if kinds == &expected)
                && matches!(&remote, Ok(kinds) if kinds == &expected),
            "expected {expected:?}, local {local:?}, remote {remote:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn ownership_fingerprints_distinguish_absent_unreadable_and_truncated_paths() -> Result<()>
    {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        ownership_checkout(&root)?;
        let pool = pool("postgresql://test@127.0.0.1:1/test")?;
        let deadline = Instant::now() + BUDGET;
        let local = host(Arc::clone(&pool), EpochScope::Local, deadline);
        let remote = ownership_node_host(pool, deadline);
        let paths = |names: &[&str]| -> BTreeSet<String> {
            names.iter().map(|name| (*name).to_owned()).collect()
        };
        let local = local
            .file_fingerprints(
                &root.to_string_lossy(),
                &paths(&["fixture.txt", "dangling", "missing", "nested"]),
            )
            .await;
        let remote = remote
            .file_fingerprints(
                REMOTE_CHECKOUT,
                &paths(&["fixture.txt", "missing", "partial.txt", "unreadable.txt"]),
            )
            .await;
        let hash = |hash: &str| Read::Available(Some(hash.to_owned()));
        assert_eq!(
            [local, remote],
            [
                BTreeMap::from([
                    ("fixture.txt".into(), hash(HELLO_BLOB)),
                    (
                        "dangling".into(),
                        hash("2050c51309015cf65b86e480b4d354ff82237eb7")
                    ),
                    ("missing".into(), Read::Available(None)),
                    ("nested".into(), Read::Unavailable),
                ]),
                BTreeMap::from([
                    ("fixture.txt".into(), hash(HELLO_BLOB)),
                    ("missing".into(), Read::Available(None)),
                    ("partial.txt".into(), Read::Unavailable),
                    ("unreadable.txt".into(), Read::Unavailable),
                ]),
            ]
        );
        Ok(())
    }

    #[tokio::test]
    async fn ownership_operation_identity_tracks_marker_precedence_and_incarnation() -> Result<()> {
        use std::os::unix::fs::MetadataExt;

        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        ownership_checkout(&root)?;
        let git = root.join(".git");
        std::fs::write(git.join("REBASE_HEAD"), "not an operation marker\n")?;
        let pool = pool("postgresql://test@127.0.0.1:1/test")?;
        let deadline = Instant::now() + BUDGET;
        let local = host(Arc::clone(&pool), EpochScope::Local, deadline);
        let remote = ownership_node_host(pool, deadline);
        let root = root.to_string_lossy();
        let none = local.operation_identity(&root).await;
        let remote = remote.operation_identity(REMOTE_CHECKOUT).await;
        let merge = git.join("MERGE_HEAD");
        std::fs::write(git.join("REVERT_HEAD"), "lower priority\n")?;
        std::fs::write(&merge, "merge marker é\n")?;
        let expected_identity = |path: &Path| -> Result<String> {
            let metadata = std::fs::metadata(path)?;
            let path = path.to_str().expect("UTF-8 checkout fixture");
            Ok(format!(
                "[{}, {}, {}, {}, \"merge marker \\u00e9\\n\"]",
                gobby_core::json::quote(path, true),
                metadata.dev(),
                metadata.ino(),
                metadata.ctime() * 1_000_000_000 + metadata.ctime_nsec(),
            ))
        };
        let first_expected = expected_identity(&merge)?;
        let first = local.operation_identity(&root).await;
        let replacement = git.join("replacement");
        std::fs::write(&replacement, "merge marker é\n")?;
        std::fs::rename(&replacement, &merge)?;
        let second_expected = expected_identity(&merge)?;
        let second = local.operation_identity(&root).await;
        assert_eq!(
            (
                matches!(none, Ok(None)),
                matches!(remote, Err(OwnershipReadError::Unavailable(_))),
                first?,
                second?,
                first_expected == second_expected,
            ),
            (
                true,
                true,
                Some(first_expected),
                Some(second_expected),
                false
            )
        );
        Ok(())
    }

    #[tokio::test]
    async fn ownership_edit_target_uses_the_admitted_project_and_innermost_checkout() -> Result<()>
    {
        let temp = tempfile::tempdir()?;
        let parent = temp.path().canonicalize()?;
        let root = parent.join("checkout");
        ownership_checkout(&root)?;
        let nested = root.join("nested");
        checkout_command(&nested, &["init", "-b", "main"])?;
        let foreign = parent.join("foreign");
        std::fs::create_dir_all(foreign.join(".gobby"))?;
        std::fs::write(
            foreign.join(".gobby/project.json"),
            serde_json::json!({"id": OTHER_PROJECT}).to_string(),
        )?;
        let pool = pool("postgresql://test@127.0.0.1:1/test")?;
        let deadline = Instant::now() + BUDGET;
        let local = host(Arc::clone(&pool), EpochScope::Local, deadline);
        let offline = host(Arc::clone(&pool), EpochScope::Remote(REMOTE), deadline);
        let node = ownership_node_host(pool, deadline);
        let root = root.to_string_lossy();
        let foreign_path = foreign.join("fixture.txt");
        let foreign_path = foreign_path.to_string_lossy();
        let project = PROJECT.to_string();
        let target = local
            .resolve_edit_target("nested/new.txt", Some(&root), &project)
            .await;
        let outside = local
            .resolve_edit_target(
                &parent.join("outside").to_string_lossy(),
                Some(&root),
                &project,
            )
            .await;
        let foreign = local
            .resolve_edit_target(&foreign_path, Some(&root), &project)
            .await;
        let node = node
            .resolve_edit_target("fixture.txt", Some(REMOTE_CHECKOUT), &project)
            .await;
        let offline = offline
            .resolve_edit_target("fixture.txt", Some(&root), &project)
            .await;
        let expected_local = (nested.to_string_lossy().into_owned(), "new.txt".to_owned());
        let expected_node = (REMOTE_CHECKOUT.to_owned(), "fixture.txt".to_owned());
        assert!(
            matches!(&target, Ok(Some(pair)) if pair == &expected_local)
                && matches!(&outside, Ok(None))
                && matches!(&foreign, Err(OwnershipReadError::Unavailable(_)))
                && matches!(&node, Ok(Some(pair)) if pair == &expected_node)
                && matches!(&offline, Err(OwnershipReadError::Unavailable(_))),
            "expected {expected_local:?} and {expected_node:?}; local {target:?}, outside {outside:?}, foreign {foreign:?}, node {node:?}, offline {offline:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn ownership_git_backed_targets_keep_nested_and_unverifiable_paths() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let nested = root.join("container/deep/nested");
        std::fs::create_dir_all(&nested)?;
        checkout_command(&nested, &["init", "-b", "main"])?;
        std::fs::create_dir(root.join("plain"))?;
        std::fs::write(root.join("plain/file.txt"), b"fixture")?;
        let pool = pool("postgresql://test@127.0.0.1:1/test")?;
        let deadline = Instant::now() + BUDGET;
        let local = host(Arc::clone(&pool), EpochScope::Local, deadline);
        let remote = host(pool, EpochScope::Remote(REMOTE), deadline);
        let root = root.to_string_lossy();
        let paths = [
            "container",
            "container/deep/nested/new.txt",
            "plain",
            "plain/file.txt",
            "absent",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let local = local.git_backed_targets(&root, &paths).await;
        let remote = remote.git_backed_targets(&root, &paths).await;
        let expected = BTreeSet::from(["container".into(), "container/deep/nested/new.txt".into()]);
        assert!(
            matches!(&local, Ok(kept) if kept == &expected)
                && matches!(&remote, Ok(kept) if kept == &paths),
            "expected local {expected:?} and all remote paths; local {local:?}, remote {remote:?}"
        );
        Ok(())
    }

    const LEDGER_TASK: Uuid = Uuid::from_u128(401);
    const OTHER_LEDGER_TASK: Uuid = Uuid::from_u128(402);
    const LEDGER_OWNER: Uuid = Uuid::from_u128(302);

    async fn seed_ownership_ledger(pool: &Pool, root: &str) -> Result<()> {
        use serde_json::json;

        let ended = Uuid::from_u128(303);
        let remote = Uuid::from_u128(304);
        let client = pool.get().await?;
        client
            .batch_execute(&format!(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
                 VALUES ('{LEDGER_OWNER}', 'ledger-owner', '{MACHINE}', 'codex', '{PROJECT}', 2, 'active'),
                        ('{ended}', 'ledger-ended', '{MACHINE}', 'codex', '{PROJECT}', 3, 'completed'),
                        ('{remote}', 'ledger-remote', '{REMOTE}', 'codex', '{PROJECT}', 4, 'active');
                 INSERT INTO tasks (id, project_id, title, seq_num, claimed_by_session_id)
                 VALUES ('{LEDGER_TASK}', '{PROJECT}', 'Own', 1, '{SESSION}'),
                        ('{OTHER_LEDGER_TASK}', '{PROJECT}', 'Other', 2, '{LEDGER_OWNER}');"
            ))
            .await?;
        let own = json!({
            "session_dirty_files": ["fixture.txt"],
            "task_edited_checkout_hashes": {
                (LEDGER_TASK.to_string()): {(root): {
                    "fixture.txt": HELLO_BLOB, "carried.txt": HELLO_BLOB, "changed.txt": HELLO_BLOB
                }}
            },
            "task_edited_checkout_times": {
                (LEDGER_TASK.to_string()): {(root): {"fixture.txt": 10.0}}
            }
        });
        let foreign = json!({
            "claimed_tasks": {(OTHER_LEDGER_TASK.to_string()): "fact-home#2"},
            "session_dirty_files": ["fixture.txt", "elsewhere.txt", "unselected.txt"],
            "session_dirty_file_checkouts": {"/fixture/other": ["elsewhere.txt"]},
            "task_edited_file_checkouts": {
                (OTHER_LEDGER_TASK.to_string()): {(root): ["fixture.txt"]}
            },
            "task_edited_checkout_hashes": {
                (OTHER_LEDGER_TASK.to_string()): {(root): {"fixture.txt": HELLO_BLOB}}
            },
            "task_edited_checkout_times": {
                (OTHER_LEDGER_TASK.to_string()): {(root): {"fixture.txt": 20.0}}
            }
        });
        let ignored = json!({"session_dirty_files": ["fixture.txt"]});
        client
            .execute(
                "INSERT INTO session_variables (session_id, variables)
             VALUES ($1, $2), ($3, $4), ($5, $6), ($7, $6)",
                &[
                    &SESSION,
                    &own,
                    &LEDGER_OWNER,
                    &foreign,
                    &ended,
                    &ignored,
                    &remote,
                ],
            )
            .await?;
        Ok(())
    }

    #[tokio::test]
    async fn ownership_live_path_reads_filter_holders_and_checkout_paths() -> Result<()> {
        use gobby_workflows::engine::ForeignPathOwner;

        let (_database, pool) = checkout_database().await?;
        let temp = tempfile::tempdir()?;
        let checkout = temp.path().canonicalize()?;
        ownership_checkout(&checkout)?;
        let root = checkout.to_str().expect("UTF-8 fixture checkout");
        seed_ownership_ledger(&pool, root).await?;
        let reads = host(pool, EpochScope::Local, Instant::now() + BUDGET);
        let paths = BTreeSet::from(["fixture.txt".into(), "elsewhere.txt".into()]);
        let actual = reads
            .live_path_owners(root, &SESSION.to_string(), Some(&paths))
            .await;
        let expected = BTreeMap::from([(
            "fixture.txt".into(),
            vec![ForeignPathOwner {
                path: "fixture.txt".into(),
                session_ref: "fact-home#2".into(),
                task_ref: "fact-home#2".into(),
                owner_session_id: LEDGER_OWNER.to_string(),
                owner_task_id: Some(OTHER_LEDGER_TASK.to_string()),
                ledger_task_id: Some(OTHER_LEDGER_TASK.to_string()),
                edited_at: Some(20.0),
            }],
        )]);
        assert!(
            matches!(&actual, Ok(owners) if owners == &expected),
            "{actual:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn ownership_projections_share_one_delivery_snapshot() -> Result<()> {
        let (_database, pool) = checkout_database().await?;
        let temp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR"))?;
        let root = temp.path().canonicalize()?;
        ownership_checkout(&root)?;
        let root = root.to_str().expect("UTF-8 fixture checkout");
        seed_ownership_ledger(&pool, root).await?;
        let reads = host(
            Arc::clone(&pool),
            EpochScope::Local,
            Instant::now() + BUDGET,
        );
        let session = SESSION.to_string();
        let first_paths = BTreeSet::from(["fixture.txt".into()]);
        let second_paths = BTreeSet::from(["unselected.txt".into()]);
        let first = reads
            .live_path_owners(root, &session, Some(&first_paths))
            .await?;
        assert_eq!(
            first["fixture.txt"][0].owner_session_id,
            LEDGER_OWNER.to_string()
        );

        pool.get()
            .await?
            .execute(
                "UPDATE sessions SET status = 'completed' WHERE id = $1",
                &[&LEDGER_OWNER],
            )
            .await?;

        let second = reads
            .live_path_owners(root, &session, Some(&second_paths))
            .await?;
        assert_eq!(second.keys().collect::<Vec<_>>(), vec!["unselected.txt"]);
        assert_eq!(
            second["unselected.txt"][0].owner_session_id,
            LEDGER_OWNER.to_string()
        );

        let next = host(pool, EpochScope::Local, Instant::now() + BUDGET);
        assert!(
            next.live_path_owners(root, &session, Some(&second_paths))
                .await?
                .is_empty()
        );
        Ok(())
    }

    #[tokio::test]
    async fn ownership_claimed_carriers_require_current_content_and_newest_owner() -> Result<()> {
        use gobby_workflows::engine::ClaimedTaskCarriers;

        let (_database, pool) = checkout_database().await?;
        let temp = tempfile::tempdir()?;
        let checkout = temp.path().canonicalize()?;
        ownership_checkout(&checkout)?;
        std::fs::write(checkout.join("carried.txt"), b"hello\n")?;
        std::fs::write(checkout.join("changed.txt"), b"changed\n")?;
        let root = checkout.to_str().expect("UTF-8 fixture checkout");
        seed_ownership_ledger(&pool, root).await?;
        let reads = host(pool, EpochScope::Local, Instant::now() + BUDGET);
        let paths = BTreeSet::from([
            "fixture.txt".into(),
            "carried.txt".into(),
            "changed.txt".into(),
        ]);
        let actual = reads
            .claimed_task_carriers(&SESSION.to_string(), root, &paths)
            .await;
        let expected = ClaimedTaskCarriers {
            task_ids: BTreeSet::from([LEDGER_TASK.to_string()]),
            paths: BTreeSet::from(["carried.txt".into()]),
        };
        assert!(
            matches!(&actual, Ok(carriers) if carriers == &expected),
            "{actual:?}"
        );
        Ok(())
    }
}

#[tokio::test]
async fn ownership_in_flight_filters_persisted_calls() -> Result<()> {
    let (_database, pool) = checkout_database().await?;
    let ended = Uuid::from_u128(302);
    let client = pool.get().await?;
    client
        .batch_execute(&format!(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
             VALUES ('{ended}', 'fact-ended', '{MACHINE}', 'codex', '{PROJECT}', 2, 'completed');"
        ))
        .await?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();
    let foreground = serde_json::json!({
        "worktree_shell_calls": {
            "request": {"root": "/fixture/own", "started_at": now},
            "edit:request:/fixture/own": {"root": "/fixture/own", "started_at": now},
            "other-request": {"root": "/fixture/foreground", "started_at": now},
            "stale": {"root": "/fixture/stale", "started_at": 1},
            // Completed, and only its file credit is still owed (#27453).
            "uncredited": {"root": "/fixture/uncredited", "started_at": now, "completed_at": now},
            "ignored": false
        }
    });
    let background = serde_json::json!({
        "worktree_shell_calls": {
            "pending": {"root": "/fixture/pending", "started_at": 1, "pending_receipt": true},
            "notice": {"root": "/fixture/notice", "started_at": 1, "output_path": "/fixture/output"}
        }
    });
    client
        .execute(
            "INSERT INTO session_variables (session_id, variables) VALUES ($1, $2), ($3, $4)",
            &[&SESSION, &foreground, &ended, &background],
        )
        .await?;
    drop(client);

    let reads = host(pool, EpochScope::Local, Instant::now() + BUDGET);
    let actual = [
        reads
            .has_calls_in_flight("/fixture/own", Some("request"))
            .await,
        reads.has_calls_in_flight("/fixture/own", None).await,
        reads
            .has_calls_in_flight("/fixture/foreground", Some("request"))
            .await,
        reads.has_calls_in_flight("/fixture/stale", None).await,
        reads.has_calls_in_flight("/fixture/pending", None).await,
        reads.has_calls_in_flight("/fixture/notice", None).await,
        reads.has_calls_in_flight("/fixture/missing", None).await,
        reads.has_calls_in_flight("/fixture/uncredited", None).await,
    ];
    assert_eq!(
        actual,
        [false, true, true, false, true, true, false, false].map(Read::Available)
    );
    Ok(())
}
