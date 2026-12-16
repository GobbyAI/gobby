//! The Sessions owner reads of agent runs and worktrees, against Python's list routes:
//! `src/gobby/servers/routes/sessions/core.py` `_bind_worktrees` (42-75) and the active
//! run read (172-181).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use gobby_agents::sessions_read::PoolAgentsRead;
use gobby_core::{
    postgres::connect_readwrite_without_grant,
    postgres_pool::{Pool, PoolSettings},
    schema::{SchemaRunner, schema_identity},
};
use gobby_sessions::ports::{AgentsRead, ProjectScope, Worktree};
use gobby_test_support::{
    database::{RunDatabase, start_migrated_run_database},
    hub_guard::{check_test_hub, database_url_for_tests},
};
use tempfile::TempDir;
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const MACHINE: Uuid = Uuid::from_u128(1);
const REMOTE: Uuid = Uuid::from_u128(2);
const PROJECT: Uuid = Uuid::from_u128(3);
const OTHER_PROJECT: Uuid = Uuid::from_u128(4);
const OWNER: Uuid = Uuid::from_u128(5);
/// This machine, this project, working inside `TREE`.
const IN_TREE: Uuid = Uuid::from_u128(10);
/// This machine, the other project, working inside `OTHER_TREE`.
const IN_OTHER_TREE: Uuid = Uuid::from_u128(11);
/// This machine, this project, no workspace recorded.
const NO_WORKSPACE: Uuid = Uuid::from_u128(12);
/// This machine, this project, working outside every worktree.
const OUTSIDE: Uuid = Uuid::from_u128(13);
/// Another machine, this project, at the same path as `IN_TREE`.
const REMOTE_SESSION: Uuid = Uuid::from_u128(14);
const TREE: Uuid = Uuid::from_u128(20);
const OTHER_TREE: Uuid = Uuid::from_u128(21);
const REMOTE_TREE: Uuid = Uuid::from_u128(22);

struct Fixture {
    reads: PoolAgentsRead,
    tree: PathBuf,
    other_tree: PathBuf,
    _home: TempDir,
    _database: RunDatabase,
}

fn text(path: &Path) -> &str {
    path.to_str().expect("fixture paths are UTF-8")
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
            let home = tempfile::tempdir()?;
            let root = home.path().canonicalize()?;
            let tree = root.join("tree");
            let other_tree = root.join("other-tree");
            let outside = root.join("outside");
            for path in [&tree, &other_tree, &outside] {
                std::fs::create_dir_all(path)?;
            }
            let mut db = connect_readwrite_without_grant(database.url())?;
            db.execute(
                "INSERT INTO users (id, email, name, password_hash)
                 VALUES ($1, 'sessions-read@example.invalid', 'sessions read', 'fixture')",
                &[&OWNER],
            )?;
            for machine in [MACHINE, REMOTE] {
                db.execute(
                    "INSERT INTO machines (id, owner_user_id) VALUES ($1, $2)",
                    &[&machine, &OWNER],
                )?;
            }
            for (project, name) in [(PROJECT, "sessions-read"), (OTHER_PROJECT, "other")] {
                db.execute(
                    "INSERT INTO projects (id, name) VALUES ($1, $2)",
                    &[&project, &name],
                )?;
            }
            let in_tree = tree.join("src");
            let sessions: [(Uuid, Uuid, Uuid, Option<&str>); 5] = [
                (IN_TREE, MACHINE, PROJECT, Some(text(&in_tree))),
                (
                    IN_OTHER_TREE,
                    MACHINE,
                    OTHER_PROJECT,
                    Some(text(&other_tree)),
                ),
                (NO_WORKSPACE, MACHINE, PROJECT, None),
                (OUTSIDE, MACHINE, PROJECT, Some(text(&outside))),
                (REMOTE_SESSION, REMOTE, PROJECT, Some(text(&in_tree))),
            ];
            for (id, machine, project, workspace) in sessions {
                db.execute(
                    "INSERT INTO sessions (id, external_id, machine_id, source, project_id,
                                           workspace_path)
                     VALUES ($1, $2, $3, 'test', $4, $5)",
                    &[&id, &id.to_string(), &machine, &project, &workspace],
                )?;
            }
            for (id, machine, project, path) in [
                (TREE, MACHINE, PROJECT, text(&tree)),
                (OTHER_TREE, MACHINE, OTHER_PROJECT, text(&other_tree)),
                (REMOTE_TREE, REMOTE, PROJECT, text(&tree)),
            ] {
                db.execute(
                    "INSERT INTO worktrees (id, machine_id, project_id, worktree_path)
                     VALUES ($1, $2, $3, $4)",
                    &[&id, &machine, &project, &path],
                )?;
            }
            for (n, parent, status) in [
                (100u128, IN_TREE, "pending"),
                (101, IN_TREE, "running"),
                (102, IN_OTHER_TREE, "running"),
                (103, NO_WORKSPACE, "queued"),
                (104, OUTSIDE, "success"),
                (105, REMOTE_SESSION, "running"),
            ] {
                db.execute(
                    "INSERT INTO agent_runs (id, machine_id, parent_session_id, provider, prompt,
                                             status)
                     VALUES ($1, $2, $3, 'fixture', '', $4)",
                    &[&Uuid::from_u128(n), &MACHINE, &parent, &status],
                )?;
            }
            drop(db);
            let pool = Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-agents-sessions-read-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?;
            Ok(Self {
                reads: PoolAgentsRead::new(Arc::new(pool), MACHINE),
                tree,
                other_tree,
                _home: home,
                _database: database,
            })
        })
        .await?
    }
}

fn bound(
    worktrees: &std::collections::BTreeMap<Uuid, Worktree>,
) -> Vec<(Uuid, Uuid, Uuid, Uuid, PathBuf)> {
    worktrees
        .iter()
        .map(|(session, tree)| {
            (
                *session,
                tree.id,
                tree.project_id,
                tree.machine_id,
                tree.path.clone(),
            )
        })
        .collect()
}

const EVERY_SESSION: [Uuid; 5] = [
    IN_TREE,
    IN_OTHER_TREE,
    NO_WORKSPACE,
    OUTSIDE,
    REMOTE_SESSION,
];

#[tokio::test]
async fn session_worktrees_binds_each_local_session_to_the_worktree_holding_its_workspace()
-> TestResult {
    let fixture = Fixture::open().await?;
    let worktrees = fixture
        .reads
        .session_worktrees(&EVERY_SESSION, ProjectScope::Unconfined)
        .await?;
    assert_eq!(
        bound(&worktrees),
        vec![
            (IN_TREE, TREE, PROJECT, MACHINE, fixture.tree.clone()),
            (
                IN_OTHER_TREE,
                OTHER_TREE,
                OTHER_PROJECT,
                MACHINE,
                fixture.other_tree.clone()
            ),
        ]
    );
    Ok(())
}

#[tokio::test]
async fn session_worktrees_never_resolves_another_project_for_a_confined_caller() -> TestResult {
    let fixture = Fixture::open().await?;
    let worktrees = fixture
        .reads
        .session_worktrees(&EVERY_SESSION, ProjectScope::Confined(PROJECT))
        .await?;
    assert_eq!(
        bound(&worktrees),
        vec![(IN_TREE, TREE, PROJECT, MACHINE, fixture.tree.clone())]
    );
    Ok(())
}

#[tokio::test]
async fn session_worktrees_resolves_nothing_for_another_machines_session() -> TestResult {
    let fixture = Fixture::open().await?;
    let worktrees = fixture
        .reads
        .session_worktrees(&[REMOTE_SESSION], ProjectScope::Unconfined)
        .await?;
    assert!(worktrees.is_empty(), "{worktrees:?}");
    Ok(())
}

#[tokio::test]
async fn active_run_sessions_names_each_given_session_with_a_pending_or_running_run() -> TestResult
{
    let fixture = Fixture::open().await?;
    let mut active = fixture
        .reads
        .active_run_sessions(&[IN_TREE, IN_OTHER_TREE, NO_WORKSPACE, OUTSIDE])
        .await?;
    active.sort();
    assert_eq!(active, vec![IN_TREE, IN_OTHER_TREE]);
    Ok(())
}
