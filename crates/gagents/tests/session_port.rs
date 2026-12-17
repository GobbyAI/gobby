use gobby_agents::session_port::{
    RunRow, RunSelector, SessionLink, active_run_count, containing_worktree_id, run_rows,
};
use gobby_core::{
    postgres::connect_readwrite_without_grant,
    postgres_pool::{Pool, PoolSettings, Transaction, TransactionError},
    schema::{SchemaRunner, schema_identity},
};
use gobby_test_support::{
    database::{RunDatabase, start_migrated_run_database},
    hub_guard::{check_test_hub, database_url_for_tests},
};
use std::{
    path::Path,
    time::{Duration, SystemTime},
};
use tempfile::TempDir;
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const MACHINE: Uuid = Uuid::from_u128(1);
const REMOTE: Uuid = Uuid::from_u128(2);
const PROJECT: Uuid = Uuid::from_u128(3);
const OTHER_PROJECT: Uuid = Uuid::from_u128(4);
const OWNER: Uuid = Uuid::from_u128(5);
const A: Uuid = Uuid::from_u128(10);
const B: Uuid = Uuid::from_u128(11);
const OTHER: Uuid = Uuid::from_u128(12);
const TASK: Uuid = Uuid::from_u128(20);
const WORKTREE: Uuid = Uuid::from_u128(21);
const CLONE: Uuid = Uuid::from_u128(22);

const fn run(n: u128) -> Uuid {
    Uuid::from_u128(100 + n)
}

struct Fixture {
    pool: Pool,
    home: TempDir,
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
            let home = tempfile::tempdir()?;
            let mut db = connect_readwrite_without_grant(database.url())?;
            db.execute("INSERT INTO users(id,email,name,password_hash) VALUES ($1,'session-port@example.invalid','session port','fixture')", &[&OWNER])?;
            for machine in [MACHINE, REMOTE] {
                db.execute("INSERT INTO machines(id,owner_user_id) VALUES ($1,$2)", &[&machine,&OWNER])?;
            }
            for (project, name) in [(PROJECT,"session-port"),(OTHER_PROJECT,"other-project")] {
                db.execute("INSERT INTO projects(id,name) VALUES ($1,$2)", &[&project,&name])?;
            }
            for session in [A, B, OTHER] {
                db.execute("INSERT INTO sessions(id,external_id,machine_id,source,project_id) VALUES ($1,$2,$3,'test',$4)", &[&session,&session.to_string(),&MACHINE,&PROJECT])?;
            }
            db.execute("INSERT INTO tasks(id,project_id,title,validation_criteria) VALUES ($1,$2,'fixture task','session port')", &[&TASK,&PROJECT])?;
            drop(db);
            let pool = Pool::build(database.url(), PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-agents-session-port-test".into(),
                acquire_timeout: Duration::from_secs(5),
            })?;
            Ok(Self { pool, home, _database: database })
        }).await?
    }
}

async fn seed_runs(tx: &Transaction<'_>) -> Result<(), TransactionError> {
    // Distinct timestamps let the sessions consumer apply Python's newest active child rule.
    for (n, parent, child, claimed, status) in [
        (1, A, Some(B), Some(OTHER), "pending"),
        (2, B, Some(A), Some(A), "running"),
        (3, OTHER, Some(A), Some(B), "queued"),
        (4, A, Some(A), Some(OTHER), "completed"),
        (5, OTHER, Some(B), Some(A), "failed"),
        (6, OTHER, None, None, "running"),
        (7, OTHER, Some(OTHER), None, "completed"),
        (8, OTHER, Some(B), None, "running"),
    ] {
        let (task, worktree, clone) = if n == 1 {
            (Some(TASK), Some(WORKTREE), Some(CLONE))
        } else {
            (None, None, None)
        };
        let created = SystemTime::UNIX_EPOCH + Duration::from_secs(n as u64);
        tx.execute("INSERT INTO agent_runs(id,machine_id,parent_session_id,child_session_id,claimed_session_id,status,provider,prompt,task_id,worktree_id,clone_id,created_at) VALUES ($1,$2,$3,$4,$5,$6,'fixture','fixture',$7,$8,$9,$10)", &[&run(n),&MACHINE,&parent,&child,&claimed,&status,&task,&worktree,&clone,&created]).await?;
    }
    Ok(())
}

fn ids(rows: &[RunRow]) -> Vec<Uuid> {
    let mut ids: Vec<_> = rows.iter().map(|row| row.id).collect();
    ids.sort_unstable();
    ids
}

fn expected_ids(numbers: &[u128]) -> Vec<Uuid> {
    numbers.iter().copied().map(run).collect()
}

#[tokio::test]
async fn run_rows_match_python_reads() -> TestResult {
    let fixture = Fixture::open().await?;
    fixture
        .pool
        .transaction::<_, TransactionError, _>(None, async |tx| {
            seed_runs(tx).await?;
            // The port reads even uncommitted rows in its caller's transaction.
            let selected = run_rows(tx, RunSelector::RunIds(&[run(1), run(5), run(99)])).await?;
            assert_eq!(ids(&selected), expected_ids(&[1, 5]), "run-id selector");
            assert_eq!(
                selected.iter().find(|r| r.id == run(1)),
                Some(&RunRow {
                    id: run(1),
                    machine_id: MACHINE,
                    parent_session_id: A,
                    child_session_id: Some(B),
                    claimed_session_id: Some(OTHER),
                    status: "pending".into(),
                    task_id: Some(TASK),
                    worktree_id: Some(WORKTREE),
                    clone_id: Some(CLONE),
                    created_at: SystemTime::UNIX_EPOCH + Duration::from_secs(1),
                })
            );
            for (link, expected) in [
                (SessionLink::Parent, &[1, 4][..]),
                (SessionLink::Child, &[2, 3, 4][..]),
                (SessionLink::Claimed, &[2, 5][..]),
                (SessionLink::Any, &[1, 2, 3, 4, 5][..]),
            ] {
                let selected = run_rows(tx, RunSelector::SessionIds { ids: &[A], link }).await?;
                assert_eq!(ids(&selected), expected_ids(expected), "{link:?}");
            }
            let selected = run_rows(
                tx,
                RunSelector::SessionIds {
                    ids: &[A, B],
                    link: SessionLink::Any,
                },
            )
            .await?;
            assert_eq!(ids(&selected), expected_ids(&[1, 2, 3, 4, 5, 8]));
            let active = run_rows(tx, RunSelector::Active).await?;
            // core.py:176-179 and clear_run_lineage.py:8-28 use pending/running.
            assert_eq!(ids(&active), expected_ids(&[1, 2, 6, 8]));
            let children = run_rows(
                tx,
                RunSelector::SessionIds {
                    ids: &[A],
                    link: SessionLink::Child,
                },
            )
            .await?;
            // _queries.py:529-537 selects newest child among queued/running/pending;
            // the caller applies that predicate, not the port.
            let active_child = children
                .iter()
                .filter(|row| matches!(row.status.as_str(), "queued" | "pending" | "running"))
                .max_by_key(|row| row.created_at);
            assert_eq!(active_child.map(|row| row.id), Some(run(3)));
            for selector in [
                RunSelector::RunIds(&[]),
                RunSelector::SessionIds {
                    ids: &[],
                    link: SessionLink::Any,
                },
            ] {
                assert!(run_rows(tx, selector).await?.is_empty());
            }
            Ok(())
        })
        .await?;
    Ok(())
}

// Python's lease handoff counts len(list_active_for_machine(machine)) (src/gobby/agents/runner.py:184-186):
// queued, running and pending runs of one machine, at the listing's default limit of 100
// (src/gobby/storage/agents/_queries.py:433-475).
#[tokio::test]
async fn active_run_count_matches_python() -> TestResult {
    let fixture = Fixture::open().await?;
    let client = fixture.pool.get().await?;
    let mut n = 100;
    let mut insert = async |machine: Uuid, status: &str| -> TestResult {
        n += 1;
        client.execute("INSERT INTO agent_runs(id,machine_id,parent_session_id,status,provider,prompt) VALUES ($1,$2,$3,$4,'fixture','fixture')", &[&run(n), &machine, &A, &status]).await?;
        Ok(())
    };
    for status in [
        "queued",
        "pending",
        "running",
        "running",
        "completed",
        "failed",
        "error",
        "success",
        "timeout",
        "cancelled",
    ] {
        insert(MACHINE, status).await?;
    }
    for status in ["queued", "running"] {
        insert(REMOTE, status).await?;
    }
    assert_eq!(
        active_run_count(&client, MACHINE).await?,
        4,
        "this machine's active runs"
    );
    assert_eq!(
        active_run_count(&client, REMOTE).await?,
        2,
        "another machine's runs stay apart"
    );
    assert_eq!(
        active_run_count(&client, OWNER).await?,
        0,
        "a machine with no runs"
    );
    for _ in 0..99 {
        insert(REMOTE, "pending").await?;
    }
    assert_eq!(
        active_run_count(&client, REMOTE).await?,
        100,
        "the listing's limit caps the count"
    );
    assert_eq!(
        active_run_count(&client, MACHINE).await?,
        4,
        "the cap is per machine"
    );
    Ok(())
}

fn path_text(path: &Path) -> &str {
    path.to_str().expect("fixture path is UTF-8")
}

#[tokio::test]
async fn containing_worktree_id_matches_python() -> TestResult {
    let fixture = Fixture::open().await?;
    let root = fixture.home.path().canonicalize()?;
    let tree = root.join("wt");
    let nested = tree.join("nested");
    let sibling = root.join("wt2");
    let remote_only = root.join("remote-only");
    let other_project = root.join("other-project");
    for path in [&nested, &sibling, &remote_only, &other_project] {
        std::fs::create_dir_all(path)?;
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&sibling, tree.join("escape"))?;
        std::os::unix::fs::symlink(&nested, root.join("into"))?;
    }
    let older = Uuid::from_u128(200);
    let newer = Uuid::from_u128(201);
    let nested_id = Uuid::from_u128(202);
    let remote = Uuid::from_u128(203);
    let foreign_project = Uuid::from_u128(204);
    let remote_overlap = Uuid::from_u128(205);
    // Distinct stored spellings resolve to the same checkout root, despite the unique
    // (machine_id, worktree_path) index. Python lists created_at DESC, then setdefault.
    let alternate = format!("{}/.", path_text(&tree));
    fixture.pool.transaction::<_, TransactionError, _>(None, async |tx| {
        for (id, machine, project, branch, path, status, age) in [
            (older, MACHINE, PROJECT, "old", path_text(&tree), "active", 1u64),
            (newer, MACHINE, PROJECT, "new", alternate.as_str(), "deleting", 2),
            (nested_id, MACHINE, PROJECT, "nested", path_text(&nested), "active", 3),
            (remote, REMOTE, PROJECT, "remote", path_text(&remote_only), "active", 4),
            (foreign_project, MACHINE, OTHER_PROJECT, "other", path_text(&other_project), "active", 5),
            (remote_overlap, REMOTE, PROJECT, "remote-overlap", path_text(&tree), "active", 6),
        ] {
            let created = SystemTime::UNIX_EPOCH + Duration::from_secs(age);
            tx.execute("INSERT INTO worktrees(id,machine_id,project_id,branch_name,worktree_path,status,created_at) VALUES ($1,$2,$3,$4,$5,$6,$7)", &[&id,&machine,&project,&branch,&path,&status,&created]).await?;
        }
        // worktrees.py:387-437 filters project and machine (no status filter in
        // _bind_worktrees), then containment.py:30-62 resolves and picks deepest.
        for (path, expected) in [
            (tree.clone(), Some(newer)),
            (tree.join("file.txt"), Some(newer)),
            (nested.clone(), Some(nested_id)),
            (nested.join("src"), Some(nested_id)),
            (sibling.clone(), None),
            (root.clone(), None),
            (remote_only.clone(), None),
            (other_project.clone(), None),
            #[cfg(unix)]
            (tree.join("escape"), None),
            #[cfg(unix)]
            (root.join("into"), Some(nested_id)),
        ] {
            assert_eq!(containing_worktree_id(tx, MACHINE, PROJECT, path_text(&path)).await?, expected, "{}", path.display());
        }
        Ok(())
    }).await?;
    Ok(())
}
