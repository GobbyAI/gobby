//! The daemon's isolated-workspace read for the Sessions changes view, through the
//! composed read services (`servers/session_changes.py:196-242`).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use gobby_chat::resume_read::ChatResumeReader;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_daemon::front_door::sessions::read_services;
use gobby_sessions::git_views::{CheckoutMode, CheckoutSession, Workspace};
use gobby_sessions::ports::ProjectScope;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use uuid::Uuid;

use super::fixture_database::migrated_database;

const HOME: Uuid = Uuid::from_u128(0x71000000_0000_4000_8000_000000000001);
const AWAY: Uuid = Uuid::from_u128(0x71000000_0000_4000_8000_000000000002);
const SESSION: Uuid = Uuid::from_u128(0x72000000_0000_4000_8000_000000000001);
const IDLE: Uuid = Uuid::from_u128(0x72000000_0000_4000_8000_000000000002);
const WORKTREE_TASK: Uuid = Uuid::from_u128(0x73000000_0000_4000_8000_000000000001);
const CLONE_TASK: Uuid = Uuid::from_u128(0x73000000_0000_4000_8000_000000000002);
const ORPHAN_TASK: Uuid = Uuid::from_u128(0x73000000_0000_4000_8000_000000000003);
const WORKTREE: Uuid = Uuid::from_u128(0x74000000_0000_4000_8000_000000000001);
const CLONE: Uuid = Uuid::from_u128(0x74000000_0000_4000_8000_000000000002);
const ORPHAN_WORKTREE: Uuid = Uuid::from_u128(0x74000000_0000_4000_8000_000000000003);
const USER: Uuid = Uuid::from_u128(0x75000000_0000_4000_8000_000000000001);
const MACHINE: Uuid = Uuid::from_u128(0x76000000_0000_4000_8000_000000000001);
const BASE_SHA: &str = "4444444444444444444444444444444444444444";
const OLD_TIP: &str = "5555555555555555555555555555555555555555";
const TIP: &str = "6666666666666666666666666666666666666666";

/// Each claimed checkout in hierarchy order, from any project and whatever the caller's
/// scope (the changes resolver checks scope before it stats anything). The base branch
/// is the worktree row's, else the clone row's; the base tip is that branch's newest
/// landing in the task's project. A missing row or branch leaves those fields empty and
/// keeps the workspace, as Python's `_isolation_base_branch` and `_landed_base_tip` do.
#[test]
fn sessions_isolated_workspace_reads_claimed_checkouts() -> anyhow::Result<()> {
    let url = database_url_for_tests().expect("DATABASE_URL names the isolated hub");
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let database = migrated_database(&guard)?;
    let mut client = connect_readwrite_without_grant(database.url())?;
    client.batch_execute(&format!(
        r#"
INSERT INTO users (id, email, name, password_hash) VALUES ('{USER}', 'sessions-isolated@example.test', 'Synthetic', 'synthetic');
INSERT INTO machines (id, hostname, owner_user_id) VALUES ('{MACHINE}', 'sessions-isolated', '{USER}');
INSERT INTO projects (id, name) VALUES ('{HOME}', 'isolated-home'), ('{AWAY}', 'isolated-away');
INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num) VALUES
    ('{SESSION}', 'isolated-session', '{MACHINE}', 'codex', '{HOME}', 1),
    ('{IDLE}', 'isolated-idle', '{MACHINE}', 'codex', '{HOME}', 2);
INSERT INTO tasks (id, project_id, title, seq_num, priority, claimed_by_session_id) VALUES
    ('{WORKTREE_TASK}', '{HOME}', 'Synthetic worktree task', 1, 1, '{SESSION}'),
    ('{CLONE_TASK}', '{AWAY}', 'Synthetic clone task', 1, 2, '{SESSION}'),
    ('{ORPHAN_TASK}', '{HOME}', 'Synthetic orphan task', 2, 3, '{SESSION}');
INSERT INTO task_artifacts (task_id, worktree_path, worktree_id, clone_path, clone_id, base_commit_sha) VALUES
    ('{WORKTREE_TASK}', 'synthetic/worktree', '{WORKTREE}', NULL, NULL, '{BASE_SHA}'),
    ('{CLONE_TASK}', NULL, NULL, 'synthetic/clone', '{CLONE}', NULL),
    ('{ORPHAN_TASK}', 'synthetic/orphan', '{ORPHAN_WORKTREE}', NULL, NULL, NULL);
INSERT INTO worktrees (id, project_id, machine_id, worktree_path, base_branch) VALUES
    ('{WORKTREE}', '{HOME}', '{MACHINE}', 'synthetic/worktree', 'develop');
INSERT INTO clones (id, project_id, machine_id, clone_path, base_branch) VALUES
    ('{CLONE}', '{AWAY}', '{MACHINE}', 'synthetic/clone', NULL);
INSERT INTO task_comments (id, task_id, author, author_type, body, created_at) VALUES
    (gen_random_uuid(), '{WORKTREE_TASK}', 'synthetic', 'close_receipt',
     '{{"kind": "landing", "facts": {{"branch": "develop", "landed_tip": "{OLD_TIP}"}}}}', '2026-02-01 00:00:00+00'),
    (gen_random_uuid(), '{ORPHAN_TASK}', 'synthetic', 'close_receipt',
     '{{"kind": "landing", "facts": {{"branch": "develop", "landed_tip": "{TIP}"}}}}', '2026-02-02 00:00:00+00'),
    (gen_random_uuid(), '{CLONE_TASK}', 'synthetic', 'close_receipt',
     '{{"kind": "landing", "facts": {{"branch": "develop", "landed_tip": "{OLD_TIP}"}}}}', '2026-02-03 00:00:00+00');
"#
    ))?;
    let pool = Arc::new(Pool::build(
        database.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-sessions-isolated".into(),
            acquire_timeout: Duration::from_secs(1),
        },
    )?);
    let services = read_services(&pool, MACHINE, Arc::new(ChatResumeReader::new(None)));
    let session = |id| CheckoutSession {
        id,
        project_id: HOME,
        machine_id: MACHINE,
    };
    let expected = vec![
        Workspace {
            directory: PathBuf::from("synthetic/worktree"),
            project_id: HOME,
            base_ref: BASE_SHA.into(),
            mode: CheckoutMode::Worktree,
            base_branch: Some("develop".into()),
            base_tip: Some(TIP.into()),
        },
        Workspace {
            directory: PathBuf::from("synthetic/clone"),
            project_id: AWAY,
            base_ref: "HEAD".into(),
            mode: CheckoutMode::Clone,
            base_branch: None,
            base_tip: None,
        },
        Workspace {
            directory: PathBuf::from("synthetic/orphan"),
            project_id: HOME,
            base_ref: "HEAD".into(),
            mode: CheckoutMode::Worktree,
            base_branch: None,
            base_tip: None,
        },
    ];

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let checkouts = &services.checkouts;
    let unconfined = runtime
        .block_on(checkouts.isolated_workspace(session(SESSION), ProjectScope::Unconfined))
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    assert_eq!(
        unconfined, expected,
        "newest develop landing in HOME; AWAY's receipt is another project's"
    );
    let confined = runtime
        .block_on(checkouts.isolated_workspace(session(SESSION), ProjectScope::Confined(HOME)))
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    assert_eq!(
        confined, expected,
        "the resolver, not the read, applies scope"
    );
    let idle = runtime
        .block_on(checkouts.isolated_workspace(session(IDLE), ProjectScope::Unconfined))
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    assert!(idle.is_empty(), "no claims, no candidates");

    drop(services);
    drop(pool);
    drop(client);
    database.teardown()?;
    Ok(())
}
