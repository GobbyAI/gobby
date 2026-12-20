//! The Git-backed checkout probe against real checkouts and registration rows.
//!
//! Python's rules: `_uncommitted_refusal` (src/gobby/mcp_proxy/tools/tasks/_claim_release.py:57-102),
//! `checkout_owned_by_other_claim` (src/gobby/workflows/checkout_task_attribution.py:88-102),
//! `is_ignorable_attributed_root` (src/gobby/tasks/attributed_roots.py:15-91) and
//! `path_fingerprints` (src/gobby/workflows/checkout_fingerprint.py:13-43).
//!
//! The probe refuses by default, so every test that expects a refusal also expects an answer
//! from the same fixture.

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use gobby_core::daemon_git::DaemonGit;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::write_fence::WriteFence;
use gobby_daemon::task_checkout_probe::GitCheckoutProbe;
use gobby_tasks::write::claim_transfer::{
    ActingAuthority, CheckoutProbe, CheckoutState, ClaimHandOff, ClaimScope, Fingerprint,
    FingerprintRead, HolderEvidence, hand_off_claim,
};
use gobby_test_support::database::RunDatabase;
use serde_json::{Value, json};
use tempfile::TempDir;
use uuid::Uuid;

const PROJECT: &str = "10000000-0000-4000-8000-000000026740";
const MACHINE: &str = "20000000-0000-4000-8000-000000026740";
const ELSEWHERE: &str = "20000000-0000-4000-8000-000000026741";
const HOLDER: &str = "30000000-0000-4000-8000-000000026740";
const RECIPIENT: &str = "30000000-0000-4000-8000-000000026741";
const ACTOR: &str = "30000000-0000-4000-8000-000000026742";
const TASK: &str = "40000000-0000-4000-8000-000000026740";
const OTHER: &str = "40000000-0000-4000-8000-000000026741";
const CHILD: &str = "40000000-0000-4000-8000-000000026742";
const FENCE: &str = "task-checkout-probe-test";

/// Git as the fixture and the probe both run it: no user or system configuration.
fn git_environment() -> Vec<(String, String)> {
    let mut environment: Vec<(String, String)> = [
        ("GIT_CONFIG_GLOBAL", "/dev/null"),
        ("GIT_CONFIG_NOSYSTEM", "1"),
        ("GIT_TERMINAL_PROMPT", "0"),
        ("LC_ALL", "C"),
        ("GIT_AUTHOR_NAME", "Synthetic Checkout"),
        ("GIT_AUTHOR_EMAIL", "checkout@example.test"),
        ("GIT_COMMITTER_NAME", "Synthetic Checkout"),
        ("GIT_COMMITTER_EMAIL", "checkout@example.test"),
    ]
    .map(|(name, value)| (name.to_owned(), value.to_owned()))
    .into();
    environment.extend(std::env::var("PATH").map(|path| ("PATH".to_owned(), path)));
    environment
}

fn git(directory: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .current_dir(directory)
        .args(args)
        .env_clear()
        .envs(git_environment())
        .output()?;
    ensure!(
        output.status.success(),
        "fixture git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?)
}

fn text(path: &Path) -> Result<&str> {
    path.to_str().context("fixture path")
}

/// One project with a primary checkout, a linked worktree and a separate clone, each holding
/// the committed files `a.rs`, `b.rs` and `c.rs`. Only the primary checkout is registered.
struct Fixture {
    _database: RunDatabase,
    _temp: TempDir,
    base: PathBuf,
    primary: PathBuf,
    worktree: PathBuf,
    clone: PathBuf,
    pool: Arc<Pool>,
    probe: GitCheckoutProbe,
}

impl Fixture {
    fn prepare() -> Result<Self> {
        let database =
            crate::fixture_database::ready_database().context("isolated checkout probe hub")?;
        let temp = tempfile::tempdir()?;
        let base = temp.path().canonicalize()?;
        let primary = base.join("primary");
        let worktree = base.join("worktree");
        let clone = base.join("clone");
        std::fs::create_dir(&primary)?;
        git(&primary, &["init", "--initial-branch=main"])?;
        for name in ["a.rs", "b.rs", "c.rs"] {
            std::fs::write(primary.join(name), b"committed\n")?;
        }
        git(&primary, &["add", "."])?;
        git(&primary, &["commit", "-m", "Synthetic base"])?;
        git(
            &primary,
            &["worktree", "add", "-b", "task", text(&worktree)?],
        )?;
        git(&base, &["clone", text(&primary)?, text(&clone)?])?;

        let mut db = connect_readwrite_without_grant(database.url())?;
        db.execute(
            "INSERT INTO deployment_runtime(deployment_token, fencing_epoch, grant_signing_secret)
             VALUES ($1, 1, 'fixture')",
            &[&FENCE],
        )?;
        db.batch_execute(&format!(
            "WITH owner AS (
                INSERT INTO users (id, email, name, password_hash)
                VALUES (gen_random_uuid(), 'probe@example.invalid', 'probe', 'unused')
                RETURNING id
             )
             INSERT INTO machines (id, owner_user_id)
             SELECT machine::uuid, id FROM owner, (VALUES ('{MACHINE}'), ('{ELSEWHERE}')) m(machine);
             INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'checkout-probe');
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
             VALUES ('{HOLDER}', 'holder', '{MACHINE}', 'test', '{PROJECT}', 1, 'active'),
                    ('{RECIPIENT}', 'recipient', '{MACHINE}', 'test', '{PROJECT}', 2, 'active'),
                    ('{ACTOR}', 'actor', '{MACHINE}', 'test', '{PROJECT}', 3, 'active');
             INSERT INTO tasks (id, project_id, title, validation_criteria, claimed_by_session_id)
             VALUES ('{TASK}', '{PROJECT}', 'Held task', 'fixture', '{HOLDER}'),
                    ('{OTHER}', '{PROJECT}', 'Other task', 'fixture', '{HOLDER}');
             INSERT INTO session_tasks (session_id, task_id, action)
             VALUES ('{HOLDER}', '{TASK}', 'claimed'), ('{HOLDER}', '{OTHER}', 'claimed');
             INSERT INTO project_checkouts (machine_id, project_id, root_path)
             VALUES ('{MACHINE}', '{PROJECT}', '{}')",
            text(&primary)?
        ))?;
        drop(db);
        let pool = Arc::new(
            Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-checkout-probe-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?
            .with_fence(WriteFence::new(FENCE, 1)),
        );
        let probe = GitCheckoutProbe::new(
            Arc::clone(&pool),
            DaemonGit::with_environment(git_environment()),
            Uuid::parse_str(MACHINE)?,
        );
        Ok(Self {
            _database: database,
            _temp: temp,
            base,
            primary,
            worktree,
            clone,
            pool,
            probe,
        })
    }

    async fn open() -> Result<Self> {
        tokio::task::spawn_blocking(Self::prepare).await?
    }

    async fn sql(&self, statements: &str) -> Result<()> {
        Ok(self.pool.get().await?.batch_execute(statements).await?)
    }

    async fn remember(&self, session: &str, variables: &Value) -> Result<()> {
        self.sql(&format!(
            "INSERT INTO session_variables (session_id, variables)
             VALUES ('{session}', '{variables}'::jsonb)
             ON CONFLICT (session_id) DO UPDATE SET variables = EXCLUDED.variables"
        ))
        .await
    }

    /// Replace every worktree and clone registration with one row for `path`.
    async fn register(
        &self,
        table: &str,
        path: &Path,
        task: Option<&str>,
        status: &str,
        machine: &str,
    ) -> Result<()> {
        let column = match table {
            "worktrees" => "worktree_path",
            _ => "clone_path",
        };
        let task = task.map_or_else(|| "NULL".to_owned(), |task| format!("'{task}'"));
        self.sql(&format!(
            "DELETE FROM worktrees; DELETE FROM clones;
             INSERT INTO {table} (id, project_id, machine_id, {column}, task_id, status)
             VALUES (gen_random_uuid(), '{PROJECT}', '{machine}', '{}', {task}, '{status}')",
            text(path)?
        ))
        .await
    }

    async fn holder(&self) -> CheckoutState {
        self.inspect(HOLDER).await
    }

    /// The probe's answer on `holder`'s evidence for TASK, read as the transfer reads it.
    async fn inspect(&self, holder: &str) -> CheckoutState {
        let evidence = HolderEvidence::read(&self.pool, MACHINE, holder, TASK)
            .await
            .expect("the holder's evidence");
        self.probe.holder_checkout(&evidence).await
    }
}

/// The holder's variables with `live` roots for TASK, holding TASK and OTHER.
fn ledger(live: Value) -> Value {
    json!({
        "claimed_tasks": {TASK: "#1", OTHER: "#2"},
        "task_edited_file_checkouts": {TASK: live},
    })
}

fn dirty(files: &[(&Path, &str)]) -> Result<CheckoutState> {
    Ok(CheckoutState::Dirty(
        files
            .iter()
            .map(|(root, path)| Ok(format!("{}/{path}", text(root)?)))
            .collect::<Result<_>>()?,
    ))
}

/// Live and historical roots are both inspected, each for its own files only, and the answer
/// follows root order, then path order.
#[tokio::test]
async fn attributed_files_are_reported_under_their_own_root() -> Result<()> {
    let fixture = Fixture::open().await?;
    let (primary, worktree) = (&fixture.primary, &fixture.worktree);
    fixture
        .remember(
            HOLDER,
            &json!({
                "task_edited_files": {TASK: ["a.rs", "b.rs", "new file é.rs"]},
                "task_edited_file_checkouts": {
                    TASK: {text(worktree)?: ["new file é.rs", "a.rs", "b.rs"]},
                },
                "task_edited_file_checkouts_history": {TASK: {text(primary)?: ["b.rs"]}},
            }),
        )
        .await?;
    assert_eq!(fixture.holder().await, CheckoutState::Clean);

    std::fs::write(primary.join("a.rs"), b"not attributed here\n")?;
    std::fs::write(primary.join("b.rs"), b"changed\n")?;
    std::fs::remove_file(worktree.join("a.rs"))?;
    std::fs::write(worktree.join("c.rs"), b"not attributed\n")?;
    std::fs::write(worktree.join("new file é.rs"), b"untracked\n")?;
    assert_eq!(
        fixture.holder().await,
        dirty(&[
            (primary, "b.rs"),
            (worktree, "a.rs"),
            (worktree, "new file é.rs"),
        ])?
    );
    Ok(())
}

/// A staged rename reports the attributed path, whichever side of the rename it is.
#[tokio::test]
async fn both_sides_of_a_rename_are_dirty() -> Result<()> {
    let fixture = Fixture::open().await?;
    let root = &fixture.primary;
    git(root, &["mv", "a.rs", "moved.rs"])?;
    fixture
        .remember(HOLDER, &ledger(json!({text(root)?: ["a.rs", "moved.rs"]})))
        .await?;
    assert_eq!(
        fixture.holder().await,
        dirty(&[(root, "a.rs"), (root, "moved.rs")])?
    );
    Ok(())
}

/// Files recorded without a root belong to the holder's workspace, else to the project's
/// checkout on this machine; with neither, nothing can be inspected.
#[tokio::test]
async fn files_without_a_root_use_the_holders_checkout() -> Result<()> {
    let fixture = Fixture::open().await?;
    let (primary, worktree) = (&fixture.primary, &fixture.worktree);
    std::fs::write(primary.join("a.rs"), b"changed\n")?;
    std::fs::write(worktree.join("b.rs"), b"changed\n")?;
    fixture
        .remember(
            HOLDER,
            &json!({"task_edited_files": {TASK: ["a.rs", "b.rs"]}}),
        )
        .await?;
    assert_eq!(fixture.holder().await, dirty(&[(primary, "a.rs")])?);

    fixture
        .sql(&format!(
            "UPDATE sessions SET workspace_path = '{}' WHERE id = '{HOLDER}'",
            text(worktree)?
        ))
        .await?;
    assert_eq!(fixture.holder().await, dirty(&[(worktree, "b.rs")])?);

    fixture
        .sql(&format!(
            "UPDATE sessions SET workspace_path = NULL WHERE id = '{HOLDER}';
             DELETE FROM project_checkouts"
        ))
        .await?;
    assert_eq!(fixture.holder().await, CheckoutState::Unresolved);
    Ok(())
}

/// Only a checkout registered once, to another leaf task the holder has claimed, is left out.
#[tokio::test]
async fn another_claimed_leafs_checkout_is_left_out() -> Result<()> {
    let fixture = Fixture::open().await?;
    let root = &fixture.worktree;
    std::fs::write(root.join("a.rs"), b"changed\n")?;
    let found = dirty(&[(root, "a.rs")])?;
    let claimed = ledger(json!({text(root)?: ["a.rs"]}));
    fixture.remember(HOLDER, &claimed).await?;

    for table in ["worktrees", "clones"] {
        fixture
            .register(table, root, Some(OTHER), "active", MACHINE)
            .await?;
        assert_eq!(fixture.holder().await, CheckoutState::Clean, "{table}");
    }
    for (case, table, task, status, machine) in [
        (
            "the task itself",
            "worktrees",
            Some(TASK),
            "active",
            MACHINE,
        ),
        ("no task", "worktrees", None, "active", MACHINE),
        (
            "being deleted",
            "worktrees",
            Some(OTHER),
            "deleting",
            MACHINE,
        ),
        ("cleaned up", "clones", Some(OTHER), "cleanup", MACHINE),
        (
            "another machine",
            "worktrees",
            Some(OTHER),
            "active",
            ELSEWHERE,
        ),
    ] {
        fixture.register(table, root, task, status, machine).await?;
        assert_eq!(fixture.holder().await, found, "{case}");
    }

    let leaf = format!(
        "INSERT INTO clones (id, project_id, machine_id, clone_path, task_id)
         VALUES (gen_random_uuid(), '{PROJECT}', '{MACHINE}', '{}', '{OTHER}')",
        text(root)?
    );
    let child = format!(
        "INSERT INTO tasks (id, project_id, title, validation_criteria, parent_task_id)
         VALUES ('{CHILD}', '{PROJECT}', 'Child', 'fixture', '{OTHER}')"
    );
    let epic = format!("UPDATE tasks SET task_type = 'epic' WHERE id = '{OTHER}'");
    let undo = format!(
        "DELETE FROM tasks WHERE id = '{CHILD}';
         UPDATE tasks SET task_type = 'task' WHERE id = '{OTHER}'"
    );
    for (case, change) in [
        ("registered twice", leaf.as_str()),
        ("a parent task", &child),
        ("an epic", &epic),
    ] {
        fixture
            .register("worktrees", root, Some(OTHER), "active", MACHINE)
            .await?;
        fixture.sql(change).await?;
        assert_eq!(fixture.holder().await, found, "{case}");
        fixture.sql(&undo).await?;
    }

    fixture
        .register("worktrees", root, Some(OTHER), "active", MACHINE)
        .await?;
    let mut unclaimed = claimed;
    unclaimed["claimed_tasks"] = json!({TASK: "#1"});
    fixture.remember(HOLDER, &unclaimed).await?;
    assert_eq!(fixture.holder().await, found, "not claimed by the holder");
    Ok(())
}

/// Python keys `registered_checkout_owners` by realpath: a worktrees row at a symlink to the
/// root alone leaves the root out, and a clones row at its real path then gives it no single
/// owner, so it is inspected again (oracle receipt `oracle-26998-receipt.json`, #26998).
#[tokio::test]
async fn one_root_under_two_spellings_has_no_single_owner() -> Result<()> {
    let fixture = Fixture::open().await?;
    let root = &fixture.worktree;
    std::fs::write(root.join("a.rs"), b"changed\n")?;
    let found = dirty(&[(root, "a.rs")])?;
    fixture
        .remember(HOLDER, &ledger(json!({text(root)?: ["a.rs"]})))
        .await?;
    let link = fixture.base.join("worktree-link");
    symlink(root, &link)?;

    fixture
        .register("worktrees", &link, Some(OTHER), "active", MACHINE)
        .await?;
    assert_eq!(
        fixture.holder().await,
        CheckoutState::Clean,
        "the symlink spelling alone"
    );

    fixture
        .sql(&format!(
            "INSERT INTO clones (id, project_id, machine_id, clone_path, task_id)
             VALUES (gen_random_uuid(), '{PROJECT}', '{MACHINE}', '{}', '{OTHER}')",
            text(root)?
        ))
        .await?;
    assert_eq!(fixture.holder().await, found, "both spellings");
    Ok(())
}

/// A root Git cannot read is ignored only when it is no Git checkout and nothing registers it.
#[tokio::test]
async fn an_unreadable_root_is_ignored_only_when_nothing_registers_it() -> Result<()> {
    let fixture = Fixture::open().await?;
    let gone = fixture.base.join("gone");
    let plain = fixture.base.join("plain");
    let broken = fixture.base.join("broken");
    std::fs::create_dir(&plain)?;
    std::fs::create_dir(&broken)?;
    std::fs::write(broken.join(".git"), b"gitdir: /synthetic/missing\n")?;

    for root in [&gone, &plain] {
        fixture
            .remember(HOLDER, &ledger(json!({text(root)?: ["a.rs"]})))
            .await?;
        assert_eq!(fixture.holder().await, CheckoutState::Clean, "{root:?}");
        for machine in [MACHINE, ELSEWHERE] {
            fixture
                .register("worktrees", root, None, "active", machine)
                .await?;
            assert_eq!(
                fixture.holder().await,
                CheckoutState::Unresolved,
                "{root:?} registered on {machine}"
            );
        }
        fixture.sql("DELETE FROM worktrees").await?;
    }

    fixture
        .remember(HOLDER, &ledger(json!({text(&broken)?: ["a.rs"]})))
        .await?;
    assert_eq!(
        fixture.holder().await,
        CheckoutState::Unresolved,
        "a broken Git checkout"
    );

    fixture
        .remember(HOLDER, &ledger(json!({text(&gone)?: ["a.rs"]})))
        .await?;
    fixture
        .sql(&format!(
            "UPDATE project_checkouts SET root_path = '{}'",
            text(&gone)?
        ))
        .await?;
    assert_eq!(
        fixture.holder().await,
        CheckoutState::Unresolved,
        "the project's own missing root"
    );
    Ok(())
}

/// A worktree row being deleted stops protecting its root only once the tree is gone from disk
/// and from Git's own list.
#[tokio::test]
async fn a_deleting_worktree_is_ignored_once_its_tree_is_gone() -> Result<()> {
    let fixture = Fixture::open().await?;
    let root = &fixture.worktree;
    fixture
        .remember(HOLDER, &ledger(json!({text(root)?: ["a.rs"]})))
        .await?;
    fixture
        .register("worktrees", root, None, "deleting", MACHINE)
        .await?;

    std::fs::remove_dir_all(root)?;
    assert_eq!(
        fixture.holder().await,
        CheckoutState::Unresolved,
        "still in Git's list"
    );
    git(&fixture.primary, &["worktree", "prune"])?;
    assert_eq!(fixture.holder().await, CheckoutState::Clean, "gone");

    std::fs::create_dir(root)?;
    assert_eq!(
        fixture.holder().await,
        CheckoutState::Unresolved,
        "still on disk"
    );
    std::fs::remove_dir(root)?;
    std::fs::rename(&fixture.primary, fixture.base.join("away"))?;
    assert_eq!(
        fixture.holder().await,
        CheckoutState::Unresolved,
        "Git's list cannot be read"
    );
    fixture.sql("DELETE FROM project_checkouts").await?;
    assert_eq!(
        fixture.holder().await,
        CheckoutState::Unresolved,
        "no project checkout to ask"
    );
    Ok(())
}

/// A ledger that cannot be read in full proves nothing clean. Python skips such entries.
#[tokio::test]
async fn a_malformed_ledger_is_unresolved() -> Result<()> {
    let fixture = Fixture::open().await?;
    let root = text(&fixture.primary)?;
    for readable in [
        json!({}),
        json!({"task_edited_files": null, "task_edited_file_checkouts": {OTHER: 7}}),
        ledger(json!({root: []})),
    ] {
        fixture.remember(HOLDER, &readable).await?;
        assert_eq!(fixture.holder().await, CheckoutState::Clean, "{readable}");
    }
    for malformed in [
        json!({"task_edited_files": ["a.rs"]}),
        json!({"task_edited_files": {TASK: "a.rs"}}),
        json!({"task_edited_files": {TASK: [1]}}),
        ledger(json!(["a.rs"])),
        ledger(json!({root: "a.rs"})),
        ledger(json!({root: [null]})),
        ledger(json!({root: ["../a.rs"]})),
        ledger(json!({root: ["/a.rs"]})),
        ledger(json!({"relative/root": ["a.rs"]})),
    ] {
        fixture.remember(HOLDER, &malformed).await?;
        assert_eq!(
            fixture.holder().await,
            CheckoutState::Unresolved,
            "{malformed}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn only_a_holder_on_this_machine_is_inspected() -> Result<()> {
    let fixture = Fixture::open().await?;
    assert_eq!(fixture.holder().await, CheckoutState::Clean);
    for holder in ["not-a-session", "30000000-0000-4000-8000-000000026799"] {
        assert_eq!(fixture.inspect(holder).await, CheckoutState::Unresolved);
    }
    fixture
        .sql(&format!(
            "UPDATE sessions SET machine_id = '{ELSEWHERE}' WHERE id = '{HOLDER}'"
        ))
        .await?;
    assert_eq!(fixture.holder().await, CheckoutState::Unresolved);
    Ok(())
}

/// The recipient's checkout is the stored row's own spelling: the project root, or the worktree
/// or clone registered for its workspace.
#[tokio::test]
async fn the_recipients_checkout_is_the_one_its_rows_select() -> Result<()> {
    let fixture = Fixture::open().await?;
    let recipient = async || fixture.probe.recipient_checkout(RECIPIENT).await;
    assert_eq!(recipient().await.as_deref(), fixture.primary.to_str());
    for (table, root) in [("worktrees", &fixture.worktree), ("clones", &fixture.clone)] {
        fixture
            .register(table, root, None, "active", MACHINE)
            .await?;
        fixture
            .sql(&format!(
                "UPDATE sessions SET workspace_path = '{}' WHERE id = '{RECIPIENT}'",
                text(root)?
            ))
            .await?;
        assert_eq!(recipient().await.as_deref(), root.to_str(), "{table}");
        fixture
            .sql("DELETE FROM worktrees; DELETE FROM clones")
            .await?;
        assert_eq!(recipient().await, None, "{table}: not registered");
    }
    fixture
        .sql(&format!(
            "UPDATE sessions SET workspace_path = NULL, machine_id = '{ELSEWHERE}'
             WHERE id = '{RECIPIENT}'"
        ))
        .await?;
    assert_eq!(recipient().await, None, "another machine");
    assert_eq!(
        fixture.probe.recipient_checkout("not-a-session").await,
        None
    );
    Ok(())
}

/// The digest is Git's blob id of the file's bytes, or of a link's target.
#[tokio::test]
async fn fingerprints_match_pythons_and_stay_inside_the_root() -> Result<()> {
    let fixture = Fixture::open().await?;
    let root = &fixture.primary;
    let outside = fixture.base.join("outside");
    std::fs::create_dir(&outside)?;
    std::fs::write(outside.join("secret"), b"secret\n")?;
    std::fs::write(fixture.base.join("target"), b"../outside/secret")?;
    std::fs::create_dir(root.join("folder"))?;
    symlink("../outside/secret", root.join("link"))?;
    symlink("../outside", root.join("linked"))?;
    let read = async |root: &Path, paths: &[&str]| -> Result<FingerprintRead> {
        let paths: BTreeSet<String> = paths.iter().map(|path| (*path).to_owned()).collect();
        Ok(fixture
            .probe
            .recipient_fingerprints(text(root)?, &paths)
            .await)
    };
    let blob = |path: &Path| -> Result<Fingerprint> {
        let id = git(root, &["hash-object", "--no-filters", text(path)?])?;
        Ok(Fingerprint::Present(id.trim().to_owned()))
    };

    assert_eq!(
        read(root, &["a.rs", "link", "missing.rs", "missing/b.rs"]).await?,
        FingerprintRead::Observed(BTreeMap::from([
            ("a.rs".to_owned(), blob(&root.join("a.rs"))?),
            ("link".to_owned(), blob(&fixture.base.join("target"))?),
            ("missing.rs".to_owned(), Fingerprint::Absent),
            ("missing/b.rs".to_owned(), Fingerprint::Absent),
        ]))
    );
    for path in [
        "linked/secret",
        "linked/missing",
        "../outside/secret",
        "folder",
    ] {
        assert_eq!(
            read(root, &["a.rs", path]).await?,
            FingerprintRead::Unavailable,
            "{path}"
        );
    }
    let alias = fixture.base.join("alias");
    symlink(root, &alias)?;
    for root in [&alias, &fixture.base.join("gone")] {
        assert_eq!(
            read(root, &["a.rs"]).await?,
            FingerprintRead::Unavailable,
            "{root:?}"
        );
    }
    Ok(())
}

/// A whole hand-off through the real probe, for each kind of checkout a recipient works in: the
/// probe and the claim's own binding check name the root alike, and unchanged content moves.
#[tokio::test]
async fn a_hand_off_adopts_unchanged_edits_from_each_kind_of_checkout() -> Result<()> {
    for kind in ["project", "worktrees", "clones"] {
        let fixture = Fixture::open().await?;
        let root = match kind {
            "project" => &fixture.primary,
            "worktrees" => &fixture.worktree,
            _ => &fixture.clone,
        };
        if kind != "project" {
            fixture
                .register(kind, root, None, "active", MACHINE)
                .await?;
            fixture
                .sql(&format!(
                    "UPDATE sessions SET workspace_path = '{}' WHERE id = '{RECIPIENT}'",
                    text(root)?
                ))
                .await?;
        }
        std::fs::write(root.join("a.rs"), b"edited before the claim\n")?;
        std::fs::write(root.join("b.rs"), b"changed since\n")?;
        let digest = git(root, &["hash-object", "--no-filters", "a.rs"])?;
        let name = text(root)?;
        fixture
            .remember(
                RECIPIENT,
                &json!({
                    "session_unclaimed_edits": {name: {
                        "a.rs": {"digest": digest.trim(), "edited_at": 1.0},
                        "b.rs": {"digest": digest.trim(), "edited_at": 1.0},
                    }},
                    "session_dirty_file_checkouts": {name: ["a.rs", "b.rs"]},
                }),
            )
            .await?;
        let scope = ClaimScope::default();
        let acting = ActingAuthority {
            session_id: ACTOR,
            local_machine_id: MACHINE,
            manage_task_claims: true,
            release_own_claim: false,
            scope: &scope,
        };
        let request = ClaimHandOff {
            task_id: TASK,
            holder: HOLDER,
            recipient: RECIPIENT,
            reason: "synthetic reason",
        };
        let handed = hand_off_claim(&fixture.pool, &acting, &request, Some(&fixture.probe)).await;
        ensure!(handed.is_ok(), "{kind}: hand-off refused: {handed:?}");
        let variables: Value = fixture
            .pool
            .get()
            .await?
            .query_one(
                "SELECT variables FROM session_variables WHERE session_id = $1::text::uuid",
                &[&RECIPIENT],
            )
            .await?
            .get(0);
        assert_eq!(
            variables["task_edited_file_checkouts"][TASK],
            json!({name: ["a.rs"]}),
            "{kind}"
        );
        assert_eq!(variables["session_unclaimed_edits"], Value::Null, "{kind}");
    }
    Ok(())
}
