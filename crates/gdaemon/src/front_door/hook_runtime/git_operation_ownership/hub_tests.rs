//! Which folders begin and finish read with Git, and how. Every checkout is a scratch repository.

use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::PathBuf;
use std::process::Command;

use anyhow::Context as _;
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{PoolSettings, PooledClient};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{GuardMode, check_test_hub, database_url_for_tests};
use gobby_workflows::seams::{NodeCheckoutBackend, NodeReadError, NodeReply, NodeRequest};

use super::*;
use crate::hook_fact_reads::HookFactReads;

const HUB: Uuid = Uuid::from_u128(0x26963000_0000_4000_8000_000000000001);
const OTHER_MACHINE: Uuid = Uuid::from_u128(0x26963000_0000_4000_8000_000000000002);
const USER: Uuid = Uuid::from_u128(0x26963000_0000_4000_8000_000000000003);
const PROJECT: Uuid = Uuid::from_u128(0x26963000_0000_4000_8000_000000000004);
const OTHER_PROJECT: Uuid = Uuid::from_u128(0x26963000_0000_4000_8000_000000000005);
const SESSION: Uuid = Uuid::from_u128(0x26963000_0000_4000_8000_000000000006);
const NEIGHBOR: Uuid = Uuid::from_u128(0x26963000_0000_4000_8000_000000000007);
const CALL: &str = "toolu_call";
const NEXT: &str = "toolu_next";

struct NoNode;

impl NodeCheckoutBackend for NoNode {
    fn read(&mut self, _: Uuid, _: NodeRequest) -> Result<NodeReply, NodeReadError> {
        Err(NodeReadError::TransportClosed)
    }
}

/// A scratch repository with one committed file, beside a folder for its filter and marker.
struct Repository {
    _temp: tempfile::TempDir,
    home: PathBuf,
    path: PathBuf,
    root: String,
}

impl Repository {
    fn new() -> anyhow::Result<Self> {
        let temp = tempfile::tempdir()?;
        let home = temp.path().canonicalize()?;
        let path = home.join("checkout");
        fs::create_dir_all(path.join(".gobby"))?;
        fs::write(
            path.join(".gobby/project.json"),
            json!({"id": PROJECT}).to_string(),
        )?;
        fs::write(path.join("tracked.txt"), "one\n")?;
        fixture_git(&path, &["init", "--quiet", "--initial-branch=main"])?;
        fixture_git(&path, &["add", "."])?;
        fixture_git(
            &path,
            &[
                "-c",
                "user.name=Checkout fixture",
                "-c",
                "user.email=checkout@example.invalid",
                "commit",
                "--quiet",
                "-m",
                "first",
            ],
        )?;
        let root = path
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("the checkout path is not UTF-8"))?
            .to_owned();
        Ok(Self {
            _temp: temp,
            home,
            path,
            root,
        })
    }

    /// A repository whose own config names a clean filter that leaves a marker when it runs.
    #[cfg(unix)]
    fn filtered() -> anyhow::Result<Self> {
        use std::os::unix::fs::PermissionsExt as _;

        let repository = Self::new()?;
        let filter = repository.home.join("filter.sh");
        fs::write(
            &filter,
            format!(
                "#!/bin/sh\ntouch '{}'\ncat\n",
                repository.marker().display()
            ),
        )?;
        fs::set_permissions(&filter, fs::Permissions::from_mode(0o755))?;
        repository.configure(&format!(
            "[filter \"probe\"]\n\tclean = {}\n",
            filter.display()
        ))?;
        repository.write(".gitattributes", "* filter=probe\n")?;
        // Same size as the committed text, so Git must read the content, through the filter.
        repository.write("tracked.txt", "two\n")?;
        Ok(repository)
    }

    /// A repository in which any Git command fails.
    fn broken() -> anyhow::Result<Self> {
        let repository = Self::new()?;
        repository.configure("[[[ not config\n")?;
        Ok(repository)
    }

    fn configure(&self, text: &str) -> anyhow::Result<()> {
        OpenOptions::new()
            .append(true)
            .open(self.path.join(".git/config"))?
            .write_all(text.as_bytes())?;
        Ok(())
    }

    fn write(&self, name: &str, text: &str) -> anyhow::Result<()> {
        fs::write(self.path.join(name), text)?;
        Ok(())
    }

    #[cfg(unix)]
    fn marker(&self) -> PathBuf {
        self.home.join("filter-ran")
    }

    #[cfg(unix)]
    fn filter_ran(&self) -> bool {
        self.marker().exists()
    }

    fn start_merge(&self) -> anyhow::Result<()> {
        self.write(".git/MERGE_HEAD", "an operation in progress\n")
    }

    /// Borrowed object storage: the snapshot refuses it, plain Git reads it.
    fn make_unreadable(&self) -> anyhow::Result<()> {
        let borrowed = self.home.join("borrowed");
        fs::create_dir_all(&borrowed)?;
        fs::create_dir_all(self.path.join(".git/objects/info"))?;
        self.write(
            ".git/objects/info/alternates",
            &format!("{}\n", borrowed.display()),
        )
    }

    fn make_readable(&self) -> anyhow::Result<()> {
        fs::remove_file(self.path.join(".git/objects/info/alternates"))?;
        Ok(())
    }
}

fn fixture_git(root: &Path, args: &[&str]) -> anyhow::Result<()> {
    let mut git = Command::new("git");
    for (name, _) in std::env::vars_os() {
        if name.as_encoded_bytes().starts_with(b"GIT_") {
            git.env_remove(name);
        }
    }
    let output = git
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()?;
    anyhow::ensure!(
        output.status.success(),
        "fixture git {args:?} exited with {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr),
    );
    Ok(())
}

fn database() -> anyhow::Result<RunDatabase> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|key| std::env::var(key).ok(), None)?;
    anyhow::ensure!(
        guard.mode == GuardMode::TestHub,
        "use the isolated test hub"
    );
    let identity = schema_identity();
    Ok(start_migrated_run_database(
        &guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |url| {
            let mut client = connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut client, "public")?.apply()?;
            Ok(())
        },
    )?)
}

async fn seed(pool: &Pool) -> anyhow::Result<()> {
    pool.get()
        .await?
        .batch_execute(&format!(
            "INSERT INTO users (id, email, name, password_hash)
                 VALUES ('{USER}', 'settlement@example.invalid', 'Fixture', 'unused');
             INSERT INTO machines (id, owner_user_id)
                 VALUES ('{HUB}', '{USER}'), ('{OTHER_MACHINE}', '{USER}');
             INSERT INTO projects (id, name)
                 VALUES ('{PROJECT}', 'settlement'), ('{OTHER_PROJECT}', 'settlement-other');
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, status) VALUES
                 ('{SESSION}', 'session', '{HUB}', 'claude', '{PROJECT}', 'active'),
                 ('{NEIGHBOR}', 'neighbor', '{HUB}', 'claude', '{PROJECT}', 'active');
             INSERT INTO session_variables (session_id, variables)
                 VALUES ('{SESSION}', '{{\"git_operation_ownership\": {{}}}}');"
        ))
        .await?;
    Ok(())
}

fn run(body: impl AsyncFnOnce(Arc<Pool>) -> anyhow::Result<()>) -> anyhow::Result<()> {
    let database = database()?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Arc::new(Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 4,
                    application_name: "gobby-gdaemon-git-settlement-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?);
            seed(&pool).await?;
            body(pool).await
        })
}

async fn register_checkout(pool: &Pool, root: &str) -> anyhow::Result<()> {
    pool.get()
        .await?
        .execute(
            "INSERT INTO project_checkouts (machine_id, project_id, root_path)
             VALUES ($1, $2, $3)",
            &[&HUB, &PROJECT, &root],
        )
        .await?;
    Ok(())
}

async fn register_worktree(pool: &Pool, root: &str) -> anyhow::Result<()> {
    pool.get()
        .await?
        .execute(
            "INSERT INTO worktrees (id, project_id, machine_id, worktree_path, status)
             VALUES ($1, $2, $3, $4, 'active')",
            &[&Uuid::new_v4(), &PROJECT, &HUB, &root],
        )
        .await?;
    Ok(())
}

async fn register_clone(
    pool: &Pool,
    root: &str,
    machine: Uuid,
    project: Uuid,
    status: &str,
) -> anyhow::Result<()> {
    pool.get()
        .await?
        .execute(
            "INSERT INTO clones (id, project_id, machine_id, clone_path, status)
             VALUES ($1, $2, $3, $4, $5)",
            &[&Uuid::new_v4(), &project, &machine, &root, &status],
        )
        .await?;
    Ok(())
}

async fn entries(pool: &Pool) -> anyhow::Result<Value> {
    Ok(pool
        .get()
        .await?
        .query_one(
            "SELECT variables -> 'git_operation_ownership' FROM session_variables
             WHERE session_id = $1",
            &[&SESSION],
        )
        .await?
        .try_get(0)?)
}

async fn store(pool: &Pool, entries: &Value) -> anyhow::Result<()> {
    pool.get()
        .await?
        .execute(
            "UPDATE session_variables SET variables = $2 WHERE session_id = $1",
            &[&SESSION, &json!({"git_operation_ownership": entries})],
        )
        .await?;
    Ok(())
}

async fn with_owner<T>(
    pool: &Arc<Pool>,
    session_id: Uuid,
    work: impl AsyncFnOnce(&GitOperationOwnership<'_>, GitOperationScope) -> T,
) -> T {
    let deadline = Instant::now() + Duration::from_secs(30);
    with_owner_until(pool, session_id, deadline, work).await
}

async fn with_owner_until<T>(
    pool: &Arc<Pool>,
    session_id: Uuid,
    deadline: Instant,
    work: impl AsyncFnOnce(&GitOperationOwnership<'_>, GitOperationScope) -> T,
) -> T {
    let reads = HookFactReads::new(
        Arc::clone(pool),
        EpochScope::Local,
        PROJECT,
        session_id,
        Some(HUB),
        deadline,
        || NoNode,
    );
    let scope = GitOperationScope {
        session_id,
        machine_id: HUB,
    };
    let host = HubGitOperationHost::new(Arc::clone(pool), &reads, scope, deadline);
    work(&GitOperationOwnership::new(&host), scope).await
}

async fn begin(pool: &Arc<Pool>, call: &str, roots: &[&str]) -> Result<(), GitOperationError> {
    with_owner(pool, SESSION, async |owner, scope| {
        owner.begin_git_operation_call(scope, call, roots).await
    })
    .await
}

async fn finish(pool: &Arc<Pool>, call: &str) -> Result<(), GitOperationError> {
    with_owner(pool, SESSION, async |owner, scope| {
        owner.finish_git_operation_call(scope, call).await
    })
    .await
}

fn pending(previous: Value) -> Value {
    json!({
        "call_id": CALL, "pending": true, "started_at": 1.5, "before": null,
        "before_hashes": {}, "continuing": previous.is_object(), "previous": previous,
    })
}

/// Locks the session's row, which every change of its Git operation entries locks first, also one
/// that then stores nothing.
async fn hold_entries(pool: &Pool) -> anyhow::Result<PooledClient> {
    let holder = pool.get().await?;
    holder
        .batch_execute(&format!(
            "BEGIN; SELECT 1 FROM sessions WHERE id = '{SESSION}' FOR UPDATE"
        ))
        .await?;
    Ok(holder)
}

/// Control: a begin held until its deadline claims nothing once the lock is gone, so the next
/// operation in that checkout begins.
#[test]
fn a_begin_held_until_its_deadline_leaves_no_pending_entry() -> anyhow::Result<()> {
    let repository = Repository::new()?;
    run(async |pool| {
        register_checkout(&pool, &repository.root).await?;
        store(&pool, &json!({})).await?;
        let holder = hold_entries(&pool).await?;
        let deadline = Instant::now() + Duration::from_secs(2);
        let begun = with_owner_until(&pool, SESSION, deadline, async |owner, scope| {
            owner
                .begin_git_operation_call(scope, CALL, &[&repository.root])
                .await
        })
        .await;
        assert!(begun.is_err(), "guard: the begin was not held");
        holder.batch_execute("ROLLBACK").await?;
        drop(holder);

        // Time for a write that outlived the begin.
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(entries(&pool).await?, json!({}));
        assert_eq!(begin(&pool, NEXT, &[&repository.root]).await, Ok(()));
        Ok(())
    })
}

/// Control: the rollback of a begin that was cut after its commit waits for the lock, then removes
/// its own entry and never the one a later begin stored in between.
#[test]
fn a_rollback_removes_its_own_entry_and_never_a_later_one() -> anyhow::Result<()> {
    const ROOT: &str = "/fixture/checkout";
    run(async |pool| {
        let own = pending(Value::Null);
        let mut later = own.clone();
        later["call_id"] = json!(NEXT);
        for (stored, left) in [(&own, json!({})), (&later, json!({ROOT: later.clone()}))] {
            store(&pool, &json!({ROOT: stored})).await?;
            let holder = hold_entries(&pool).await?;
            let rollback = with_owner(&pool, SESSION, async |owner, scope| {
                BeginRollback {
                    host: owner.host,
                    scope,
                    published: Map::from_iter([(ROOT.to_owned(), own.clone())]),
                    fence: FenceCapture::current(),
                }
                .start()
            })
            .await
            .context("the rollback")?;
            tokio::time::sleep(Duration::from_millis(200)).await;
            assert!(!rollback.is_finished(), "guard: the rollback was not held");
            holder.batch_execute("ROLLBACK").await?;
            assert_eq!(rollback.await?, Ok(()));
            assert_eq!(entries(&pool).await?, left);
        }
        Ok(())
    })
}

#[test]
fn beginning_in_unregistered_folders_runs_no_git_and_claims_nothing() -> anyhow::Result<()> {
    #[cfg(unix)]
    let filtered = Repository::filtered()?;
    let broken = Repository::broken()?;
    run(async |pool| {
        #[cfg(unix)]
        {
            let begun = begin(&pool, CALL, &[&filtered.root]).await;
            assert!(
                !filtered.filter_ran(),
                "Git ran the filter of an unregistered folder"
            );
            assert_eq!(begun, Ok(()));
        }
        // Every root is unregistered, and the command still runs.
        let roots: &[&str] = &[
            #[cfg(unix)]
            &filtered.root,
            &broken.root,
        ];
        let begun = begin(&pool, NEXT, roots).await;
        assert_eq!(begun, Ok(()), "Git ran in an unregistered folder");
        assert_eq!(entries(&pool).await?, json!({}));
        Ok(())
    })
}

#[test]
fn finishing_in_unregistered_folders_drops_their_claims_without_git() -> anyhow::Result<()> {
    #[cfg(unix)]
    let filtered = {
        let repository = Repository::filtered()?;
        repository.start_merge()?;
        repository
    };
    let broken = Repository::broken()?;
    run(async |pool| {
        let previous = json!({
            "call_id": "toolu_earlier", "started_at": 1.0, "identity": "earlier", "hashes": {},
        });
        #[cfg(unix)]
        {
            store(&pool, &json!({&filtered.root: pending(previous.clone())})).await?;
            let finished = finish(&pool, CALL).await;
            assert!(
                !filtered.filter_ran(),
                "Git ran the filter of an unregistered folder"
            );
            assert_eq!(finished, Ok(()));
            // The previous operation is not restored: nothing can prove it in this folder any more.
            assert_eq!(entries(&pool).await?, json!({}));
        }

        store(&pool, &json!({&broken.root: pending(previous)})).await?;
        let finished = finish(&pool, CALL).await;
        assert_eq!(finished, Ok(()), "Git ran in an unregistered folder");
        assert_eq!(entries(&pool).await?, json!({}));
        Ok(())
    })
}

#[test]
#[cfg(unix)]
fn beginning_never_runs_the_checkouts_own_filter() -> anyhow::Result<()> {
    let repository = Repository::filtered()?;
    run(async |pool| {
        register_checkout(&pool, &repository.root).await?;
        assert_eq!(begin(&pool, CALL, &[&repository.root]).await, Ok(()));
        assert!(!repository.filter_ran(), "the checkout's filter ran");
        let entry = &entries(&pool).await?[&repository.root];
        assert_eq!(entry["before"], Value::Null);
        assert!(
            entry["before_hashes"]["tracked.txt"].is_string(),
            "the changed file is missing from the claim: {entry}"
        );
        Ok(())
    })
}

#[test]
#[cfg(unix)]
fn finishing_never_runs_the_checkouts_own_filter() -> anyhow::Result<()> {
    let repository = Repository::filtered()?;
    repository.start_merge()?;
    run(async |pool| {
        register_checkout(&pool, &repository.root).await?;
        store(&pool, &json!({&repository.root: pending(Value::Null)})).await?;
        assert_eq!(finish(&pool, CALL).await, Ok(()));
        assert!(!repository.filter_ran(), "the checkout's filter ran");
        let entry = &entries(&pool).await?[&repository.root];
        assert!(entry["identity"].is_string(), "no operation was credited");
        assert!(
            entry["hashes"]["tracked.txt"].is_string(),
            "the changed file was not credited: {entry}"
        );
        Ok(())
    })
}

#[test]
fn an_unreadable_status_is_claimed_as_unproven() -> anyhow::Result<()> {
    let repository = Repository::new()?;
    repository.write("foreign.txt", "another session's work\n")?;
    repository.make_unreadable()?;
    run(async |pool| {
        register_checkout(&pool, &repository.root).await?;
        assert_eq!(begin(&pool, CALL, &[&repository.root]).await, Ok(()));
        let mut entry = entries(&pool).await?[&repository.root].take();
        assert!(entry["started_at"].is_number());
        entry["started_at"].take();
        // `before` is text although no operation is in progress, because null means proven.
        assert_eq!(
            entry,
            json!({
                "call_id": CALL, "pending": true, "started_at": null, "before": "unavailable",
                "before_hashes": {}, "continuing": false, "previous": null,
            })
        );

        let neighbor = with_owner(&pool, NEIGHBOR, async |owner, scope| {
            owner
                .begin_git_operation_call(scope, NEXT, &[&repository.root])
                .await
        })
        .await;
        assert!(
            matches!(neighbor, Err(GitOperationError::Refused(_))),
            "the unproven claim does not hold the checkout: {neighbor:?}"
        );

        assert_eq!(finish(&pool, CALL).await, Ok(()));
        assert_eq!(entries(&pool).await?, json!({}));
        Ok(())
    })
}

#[test]
fn an_operation_begun_unreadable_credits_nothing_once_readable() -> anyhow::Result<()> {
    let repository = Repository::new()?;
    repository.write("foreign.txt", "another session's work\n")?;
    repository.make_unreadable()?;
    run(async |pool| {
        register_checkout(&pool, &repository.root).await?;
        // No operation is in progress at begin, and one is at finish.
        assert_eq!(begin(&pool, CALL, &[&repository.root]).await, Ok(()));
        repository.make_readable()?;
        repository.start_merge()?;
        assert_eq!(finish(&pool, CALL).await, Ok(()));
        assert_eq!(
            entries(&pool).await?,
            json!({}),
            "an unproven claim completed an operation"
        );
        Ok(())
    })
}

#[test]
fn an_unproven_claim_never_continues_the_operation_it_follows() -> anyhow::Result<()> {
    let repository = Repository::new()?;
    run(async |pool| {
        register_checkout(&pool, &repository.root).await?;
        assert_eq!(begin(&pool, CALL, &[&repository.root]).await, Ok(()));
        repository.start_merge()?;
        assert_eq!(finish(&pool, CALL).await, Ok(()));
        let completed = entries(&pool).await?;
        let identity = completed[&repository.root]["identity"].clone();
        assert!(identity.is_string(), "no operation to follow: {completed}");

        repository.write("foreign.txt", "another session's work\n")?;
        repository.make_unreadable()?;
        assert_eq!(begin(&pool, NEXT, &[&repository.root]).await, Ok(()));
        let entry = &entries(&pool).await?[&repository.root];
        assert_eq!(
            (
                &entry["before"],
                &entry["before_hashes"],
                &entry["continuing"]
            ),
            (&identity, &json!({}), &json!(false))
        );
        assert_eq!(entry["previous"], completed[&repository.root]);

        // A cancelled call leaves the completed operation as it was.
        with_owner(&pool, SESSION, async |owner, scope| {
            owner.cancel_git_operation_call(scope, NEXT).await
        })
        .await?;
        assert_eq!(entries(&pool).await?, completed);

        assert_eq!(begin(&pool, NEXT, &[&repository.root]).await, Ok(()));
        repository.make_readable()?;
        assert_eq!(finish(&pool, NEXT).await, Ok(()));
        assert_eq!(
            entries(&pool).await?,
            json!({}),
            "an unproven claim continued an operation"
        );
        Ok(())
    })
}

#[test]
fn a_call_over_several_folders_claims_only_the_registered_one() -> anyhow::Result<()> {
    let registered = Repository::new()?;
    #[cfg(unix)]
    let unregistered = Repository::filtered()?;
    #[cfg(not(unix))]
    let unregistered = Repository::broken()?;
    run(async |pool| {
        register_checkout(&pool, &registered.root).await?;
        let begun = begin(&pool, CALL, &[&unregistered.root, &registered.root]).await;
        assert_eq!(begun, Ok(()));
        #[cfg(unix)]
        assert!(
            !unregistered.filter_ran(),
            "Git ran the filter of an unregistered folder"
        );
        let entries = entries(&pool).await?;
        assert_eq!(entries[&registered.root]["call_id"], json!(CALL));
        assert_eq!(entries.get(&unregistered.root), None);
        Ok(())
    })
}

#[test]
fn an_active_worktree_and_an_active_clone_count_as_registered() -> anyhow::Result<()> {
    let worktree = Repository::new()?;
    let clone = Repository::new()?;
    run(async |pool| {
        register_worktree(&pool, &worktree.root).await?;
        register_clone(&pool, &clone.root, HUB, PROJECT, "active").await?;
        let begun = begin(&pool, CALL, &[&worktree.root, &clone.root]).await;
        assert_eq!(begun, Ok(()));
        let entries = entries(&pool).await?;
        for root in [&worktree.root, &clone.root] {
            assert_eq!(entries[root]["call_id"], json!(CALL), "{root}");
        }
        Ok(())
    })
}

#[test]
fn a_clone_out_of_scope_or_inactive_is_unregistered() -> anyhow::Result<()> {
    let syncing = Repository::new()?;
    let other_project = Repository::new()?;
    let other_machine = Repository::new()?;
    run(async |pool| {
        register_clone(&pool, &syncing.root, HUB, PROJECT, "syncing").await?;
        register_clone(&pool, &other_project.root, HUB, OTHER_PROJECT, "active").await?;
        register_clone(&pool, &other_machine.root, OTHER_MACHINE, PROJECT, "active").await?;
        for (case, repository) in [
            ("syncing", &syncing),
            ("other project", &other_project),
            ("other machine", &other_machine),
        ] {
            assert_eq!(begin(&pool, case, &[&repository.root]).await, Ok(()));
            assert_eq!(entries(&pool).await?, json!({}), "{case}");
        }
        Ok(())
    })
}

#[test]
fn a_failed_registration_read_refuses_both_steps_without_git() -> anyhow::Result<()> {
    #[cfg(unix)]
    let repository = Repository::filtered()?;
    #[cfg(not(unix))]
    let repository = Repository::new()?;
    repository.start_merge()?;
    run(async |pool| {
        register_checkout(&pool, &repository.root).await?;
        {
            let mut client = pool.get().await?;
            let fixture = client.transaction().await?;
            // The login role owns the tables. Begin and finish keep the restricted role.
            fixture.batch_execute("SET LOCAL ROLE NONE").await?;
            fixture
                .batch_execute("ALTER TABLE project_checkouts RENAME TO project_checkouts_away")
                .await?;
            fixture.commit().await?;
        }
        let begun = begin(&pool, CALL, &[&repository.root]).await;
        #[cfg(unix)]
        assert!(!repository.filter_ran(), "begin ran Git without an answer");
        assert_eq!(begun, Err(GitOperationError::Unavailable));
        assert_eq!(entries(&pool).await?, json!({}));

        let claimed = json!({&repository.root: pending(Value::Null)});
        store(&pool, &claimed).await?;
        let finished = finish(&pool, CALL).await;
        #[cfg(unix)]
        assert!(!repository.filter_ran(), "finish ran Git without an answer");
        assert_eq!(finished, Err(GitOperationError::Unavailable));
        assert_eq!(entries(&pool).await?, claimed);
        Ok(())
    })
}

#[test]
fn an_ordinary_settlement_credits_only_the_files_the_call_changed() -> anyhow::Result<()> {
    let repository = Repository::new()?;
    repository.write("foreign.txt", "another session's work\n")?;
    run(async |pool| {
        register_checkout(&pool, &repository.root).await?;
        assert_eq!(begin(&pool, CALL, &[&repository.root]).await, Ok(()));
        repository.write("tracked.txt", "changed by the call\n")?;
        repository.start_merge()?;
        assert_eq!(finish(&pool, CALL).await, Ok(()));
        let entry = &entries(&pool).await?[&repository.root];
        assert!(entry["identity"].is_string(), "no operation was credited");
        let credited: Vec<_> = entry["hashes"]
            .as_object()
            .ok_or_else(|| anyhow::anyhow!("no credited files: {entry}"))?
            .keys()
            .collect();
        assert_eq!(credited, ["tracked.txt"]);
        Ok(())
    })
}
