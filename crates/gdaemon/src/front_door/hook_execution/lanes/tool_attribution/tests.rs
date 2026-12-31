//! The tool attribution lane's task edit ledger, inside the shell receipt transaction.
//! Python: dirty_edit_grants.py:50 (claimed paths), commit_guard.py:560 (held paths),
//! worktree_shell_attribution.py:473 with session_edit_ledger.py:56 (record).

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use anyhow::Context;
use gobby_core::{
    postgres::connect_readwrite_without_grant,
    postgres_pool::{Pool, PoolSettings},
    schema::{SchemaRunner, schema_identity},
};
use gobby_sessions::{git_blob_sha1, hook_rows::HookMutationScope};
use gobby_test_support::{
    database::{RunDatabase, start_migrated_run_database},
    hub_guard::{check_test_hub, database_url_for_tests},
};
use serde_json::{Value, json};
use uuid::Uuid;

use super::LaneShellLedger;
use crate::hook_handlers::shell_receipts::{
    OwnedPath, ShellCheckout, ShellEdits, ShellWriteLedger,
};

mod owners;

const MACHINE: Uuid = Uuid::from_u128(269_061);
const PROJECT: Uuid = Uuid::from_u128(269_062);
const OWNER: Uuid = Uuid::from_u128(269_063);
const PEER: Uuid = Uuid::from_u128(269_064);
const ENDED: Uuid = Uuid::from_u128(269_065);
const TASK: Uuid = Uuid::from_u128(269_066);
const OTHER_TASK: Uuid = Uuid::from_u128(269_067);
const PEER_TASK: Uuid = Uuid::from_u128(269_068);
const FAR_MACHINE: Uuid = Uuid::from_u128(269_069);
const FAR: Uuid = Uuid::from_u128(269_070);

struct Fixture {
    pool: Arc<Pool>,
    root: PathBuf,
    _dir: tempfile::TempDir,
    _database: RunDatabase,
}

impl Fixture {
    async fn new() -> anyhow::Result<Self> {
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
        let pool = Pool::build(
            database.url(),
            PoolSettings {
                max_size: 3,
                application_name: "gobby-gdaemon-tool-attribution-test".into(),
                acquire_timeout: Duration::from_secs(2),
            },
        )?;
        pool.get().await?.batch_execute(&format!(
            "INSERT INTO users (id, email, name, password_hash) VALUES
                 ('00000000-0000-0000-0000-000000000001', 'attribution@example.test', 'Fixture', 'fixture');
             INSERT INTO machines (id, hostname, owner_user_id) VALUES
                 ('{MACHINE}', 'attribution-local', '00000000-0000-0000-0000-000000000001'),
                 ('{FAR_MACHINE}', 'attribution-far', '00000000-0000-0000-0000-000000000001');
             INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'attribution');
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status) VALUES
                 ('{OWNER}', 'attribution-owner', '{MACHINE}', 'claude', '{PROJECT}', 1, 'active'),
                 ('{PEER}', 'attribution-peer', '{MACHINE}', 'claude', '{PROJECT}', 2, 'active'),
                 ('{ENDED}', 'attribution-ended', '{MACHINE}', 'claude', '{PROJECT}', 3, 'expired'),
                 ('{FAR}', 'attribution-far', '{FAR_MACHINE}', 'claude', '{PROJECT}', 4, 'active');
             INSERT INTO tasks (id, project_id, seq_num, title, claimed_by_session_id) VALUES
                 ('{TASK}', '{PROJECT}', 1, 'Owner claim', '{OWNER}'),
                 ('{OTHER_TASK}', '{PROJECT}', 2, 'Second owner claim', '{OWNER}'),
                 ('{PEER_TASK}', '{PROJECT}', 3, 'Peer claim', '{PEER}');"
        )).await?;
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        Ok(Self {
            pool: Arc::new(pool),
            root,
            _dir: dir,
            _database: database,
        })
    }

    fn root(&self) -> anyhow::Result<&str> {
        self.root.to_str().context("fixture root is not UTF-8")
    }

    fn write(&self, path: &str, content: &str) -> anyhow::Result<()> {
        fs::write(self.root.join(path), content)?;
        Ok(())
    }

    fn checkout(&self, session: Uuid) -> ShellCheckout<'_> {
        ShellCheckout {
            session,
            scope: HookMutationScope {
                machine_id: MACHINE,
                project_id: PROJECT,
            },
            root: &self.root,
        }
    }

    async fn seed(&self, session: Uuid, variables: &Value) -> anyhow::Result<()> {
        self.pool
            .get()
            .await?
            .execute(
                "INSERT INTO session_variables (session_id, variables) VALUES ($1, $2)
                 ON CONFLICT (session_id) DO UPDATE SET variables = EXCLUDED.variables",
                &[&session, variables],
            )
            .await?;
        Ok(())
    }

    async fn variables(&self, session: Uuid) -> anyhow::Result<Value> {
        let row = self
            .pool
            .get()
            .await?
            .query_opt(
                "SELECT variables FROM session_variables WHERE session_id = $1",
                &[&session],
            )
            .await?;
        Ok(row.map_or_else(|| json!({}), |row| row.get(0)))
    }

    async fn had_edits(&self, session: Uuid) -> anyhow::Result<Option<bool>> {
        Ok(self
            .pool
            .get()
            .await?
            .query_one("SELECT had_edits FROM sessions WHERE id = $1", &[&session])
            .await?
            .get(0))
    }

    async fn record(
        &self,
        paths: &[&str],
        task_started_at: Option<f64>,
        edited_at: f64,
    ) -> anyhow::Result<()> {
        let paths: BTreeSet<String> = paths.iter().map(|path| (*path).to_owned()).collect();
        let checkout = self.checkout(OWNER);
        self.pool
            .transaction(None, async |txn| {
                LaneShellLedger
                    .record(
                        txn,
                        ShellEdits {
                            checkout,
                            paths: &paths,
                            task_started_at,
                            edited_at,
                            claim: true,
                            cutoff: None,
                        },
                    )
                    .await
            })
            .await
    }

    async fn held(&self, requested: &[&str]) -> anyhow::Result<BTreeSet<String>> {
        let requested = names(requested);
        let checkout = self.checkout(OWNER);
        self.pool
            .transaction(None, async |txn| {
                LaneShellLedger.held_paths(txn, checkout, &requested).await
            })
            .await
    }

    async fn claimed(&self) -> anyhow::Result<BTreeMap<String, OwnedPath>> {
        let checkout = self.checkout(OWNER);
        self.pool
            .transaction(None, async |txn| {
                LaneShellLedger.claimed_paths(txn, checkout, None).await
            })
            .await
    }
}

fn names(values: &[&str]) -> BTreeSet<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

fn blob(content: &str) -> String {
    git_blob_sha1(content.as_bytes())
}

#[tokio::test]
async fn claimed_paths_keep_the_current_content_each_claimed_task_owns() -> anyhow::Result<()> {
    let fixture = Fixture::new().await?;
    let root = fixture.root()?;
    fixture.write("owned.rs", "ours")?;
    fixture.write("stale.rs", "rewritten outside Gobby")?;
    fixture.write("contested.rs", "peer wrote last")?;
    fixture
        .seed(
            OWNER,
            &json!({
                "claimed_tasks": {(TASK.to_string()): "#1"},
                "task_edited_checkout_hashes": {(TASK.to_string()): {(root): {
                    "owned.rs": blob("ours"),
                    "stale.rs": blob("recorded by the task"),
                    "contested.rs": blob("peer wrote last"),
                }}},
                "task_edited_checkout_times": {(TASK.to_string()): {(root): {
                    "owned.rs": 100.0, "stale.rs": 100.0, "contested.rs": 100.0,
                }}},
            }),
        )
        .await?;
    // A newer record of the same content belongs to another session's task, so it owns that path.
    fixture
        .seed(
            PEER,
            &json!({
                "claimed_tasks": {(PEER_TASK.to_string()): "#3"},
                "task_edited_checkout_hashes": {(PEER_TASK.to_string()): {(root): {
                    "contested.rs": blob("peer wrote last"),
                }}},
                "task_edited_checkout_times": {(PEER_TASK.to_string()): {(root): {
                    "contested.rs": 200.0,
                }}},
            }),
        )
        .await?;

    let claimed = fixture.claimed().await?;

    assert_eq!(
        claimed.into_iter().collect::<Vec<_>>(),
        vec![(
            "owned.rs".to_owned(),
            OwnedPath {
                task_id: TASK.to_string(),
                digest: Some(blob("ours")),
            },
        )],
    );
    Ok(())
}

#[tokio::test]
async fn claimed_paths_are_empty_for_a_session_that_holds_no_claim_here() -> anyhow::Result<()> {
    let fixture = Fixture::new().await?;
    let root = fixture.root()?;
    fixture.write("peer.rs", "peer content")?;
    fixture
        .seed(
            PEER,
            &json!({
                "claimed_tasks": {(PEER_TASK.to_string()): "#3"},
                "task_edited_checkout_hashes": {(PEER_TASK.to_string()): {(root): {
                    "peer.rs": blob("peer content"),
                }}},
            }),
        )
        .await?;

    let claimed = fixture.claimed().await?;

    assert!(
        claimed.is_empty(),
        "the owner claims nothing recorded here: {claimed:?}"
    );
    Ok(())
}

/// Python reads claims from tasks.claimed_by_session_id (dirty_edit_grants.py:70-86), never
/// from the claimed_tasks variable.
#[tokio::test]
async fn claimed_paths_take_the_claim_from_the_task_row() -> anyhow::Result<()> {
    let fixture = Fixture::new().await?;
    let root = fixture.root()?;
    fixture.write("row.rs", "claimed by row")?;
    fixture.write("peer.rs", "peer content")?;
    // OWNER's variable names PEER_TASK and omits TASK; the task rows say the opposite.
    fixture
        .seed(
            OWNER,
            &json!({
                "claimed_tasks": {(PEER_TASK.to_string()): "#3"},
                "task_edited_checkout_hashes": {(TASK.to_string()): {(root): {
                    "row.rs": blob("claimed by row"),
                }}},
            }),
        )
        .await?;
    fixture
        .seed(
            PEER,
            &json!({
                "claimed_tasks": {(PEER_TASK.to_string()): "#3"},
                "task_edited_checkout_hashes": {(PEER_TASK.to_string()): {(root): {
                    "peer.rs": blob("peer content"),
                }}},
            }),
        )
        .await?;

    let claimed = fixture.claimed().await?;

    assert_eq!(
        claimed.into_iter().collect::<Vec<_>>(),
        vec![(
            "row.rs".to_owned(),
            OwnedPath {
                task_id: TASK.to_string(),
                digest: Some(blob("claimed by row")),
            },
        )],
    );
    Ok(())
}

#[tokio::test]
async fn held_paths_are_the_paths_another_live_session_holds_dirty() -> anyhow::Result<()> {
    let fixture = Fixture::new().await?;
    let root = fixture.root()?;
    fixture
        .seed(
            PEER,
            &json!({
                "session_dirty_files": ["held.rs"],
                "session_dirty_file_checkouts": {(root): ["held.rs"]},
            }),
        )
        .await?;
    fixture
        .seed(
            ENDED,
            &json!({
                "session_dirty_files": ["gone.rs"],
                "session_dirty_file_checkouts": {(root): ["gone.rs"]},
            }),
        )
        .await?;
    fixture
        .seed(
            OWNER,
            &json!({
                "session_dirty_files": ["mine.rs"],
                "session_dirty_file_checkouts": {(root): ["mine.rs"]},
            }),
        )
        .await?;

    let held = fixture
        .held(&["held.rs", "gone.rs", "mine.rs", "free.rs"])
        .await?;

    assert_eq!(held, names(&["held.rs"]));
    Ok(())
}

#[tokio::test]
async fn held_paths_ignore_a_live_session_on_another_machine() -> anyhow::Result<()> {
    let fixture = Fixture::new().await?;
    let root = fixture.root()?;
    fixture
        .seed(
            FAR,
            &json!({
                "session_dirty_files": ["far.rs"],
                "session_dirty_file_checkouts": {(root): ["far.rs"]},
            }),
        )
        .await?;

    assert_eq!(fixture.held(&["far.rs"]).await?, BTreeSet::new());
    Ok(())
}

/// Python's overlapping_task_edit_paths covers both ways and answers the holder's own path,
/// which the receipt owner then subtracts from the requested set.
#[tokio::test]
async fn held_paths_answer_the_holders_path_when_either_covers_the_other() -> anyhow::Result<()> {
    let fixture = Fixture::new().await?;
    let root = fixture.root()?;
    fixture
        .seed(
            PEER,
            &json!({
                "session_dirty_files": ["src", "lib/x.rs", "docs/y.rs"],
                "session_dirty_file_checkouts": {(root): ["src", "lib/x.rs", "docs/y.rs"]},
            }),
        )
        .await?;

    let held = fixture.held(&["src/a.rs", "lib", "other.rs"]).await?;

    assert_eq!(held, names(&["src", "lib/x.rs"]));
    Ok(())
}

#[tokio::test]
async fn held_paths_hide_a_path_recorded_only_under_another_checkout() -> anyhow::Result<()> {
    let fixture = Fixture::new().await?;
    fixture
        .seed(
            PEER,
            &json!({
                "session_dirty_files": ["elsewhere.rs", "unplaced.rs"],
                "session_dirty_file_checkouts": {"/attribution/other-checkout": ["elsewhere.rs"]},
            }),
        )
        .await?;

    let held = fixture.held(&["elsewhere.rs", "unplaced.rs"]).await?;

    // A path with no recorded checkout is still offered, as Python's
    // session_dirty_file_set_for_checkout does.
    assert_eq!(held, names(&["unplaced.rs"]));
    Ok(())
}

#[tokio::test]
async fn record_attributes_a_started_shell_edit_to_the_claimed_task() -> anyhow::Result<()> {
    let fixture = Fixture::new().await?;
    let root = fixture.root()?;
    let task = TASK.to_string();
    fixture.write("ours.rs", "shell output")?;
    fixture
        .seed(
            OWNER,
            &json!({
                "claimed_tasks": {(&task): "#1"},
                "task_selection_history": [{"epoch": "1970-01-01T00:01:40.000000", "task_id": task}],
            }),
        )
        .await?;

    fixture.record(&["ours.rs"], Some(120.0), 150.0).await?;

    let stored = fixture.variables(OWNER).await?;
    assert_eq!(stored["task_edited_files"][&task], json!(["ours.rs"]));
    assert_eq!(
        stored["task_edited_checkout_hashes"][&task][root]["ours.rs"],
        json!(blob("shell output")),
    );
    assert_eq!(
        stored["task_edited_checkout_times"][&task][root]["ours.rs"],
        json!(150.0),
    );
    assert_eq!(stored["session_edited_files"], json!(["ours.rs"]));
    // The dirty ledger is what every other session's held_paths reads.
    assert_eq!(stored["session_dirty_files"], json!(["ours.rs"]));
    assert_eq!(
        stored["session_dirty_file_checkouts"][root],
        json!(["ours.rs"])
    );
    assert_eq!(fixture.had_edits(OWNER).await?, Some(true));
    Ok(())
}

#[tokio::test]
async fn record_without_a_task_start_keeps_the_edit_unclaimed() -> anyhow::Result<()> {
    let fixture = Fixture::new().await?;
    let root = fixture.root()?;
    let task = TASK.to_string();
    fixture.write("loose.rs", "unbound output")?;
    fixture
        .seed(
            OWNER,
            &json!({
                "claimed_tasks": {(&task): "#1"},
                "task_selection_history": [{"epoch": "1970-01-01T00:01:40.000000", "task_id": task}],
            }),
        )
        .await?;

    fixture.record(&["loose.rs"], None, 150.0).await?;

    let stored = fixture.variables(OWNER).await?;
    assert!(stored["task_edited_files"][&task].is_null(), "{stored}");
    assert!(
        stored["session_unclaimed_edits"][root]["loose.rs"].is_object(),
        "{stored}"
    );
    assert_eq!(stored["session_edited_files"], json!(["loose.rs"]));
    assert_eq!(stored["session_dirty_files"], json!(["loose.rs"]));
    assert_eq!(
        stored["session_dirty_file_checkouts"][root],
        json!(["loose.rs"])
    );
    Ok(())
}

#[tokio::test]
async fn record_refused_by_another_claimed_task_records_nothing_and_does_not_fail()
-> anyhow::Result<()> {
    let fixture = Fixture::new().await?;
    let root = fixture.root()?;
    let task = TASK.to_string();
    let other = OTHER_TASK.to_string();
    fixture.write("one.rs", "contested")?;
    let seeded = json!({
        "claimed_tasks": {(&task): "#1", (&other): "#2"},
        "task_selection_history": [{"epoch": "1970-01-01T00:01:40.000000", "task_id": task}],
        "task_live_edit_starts": {(&other): {(root): {"one.rs": 110}}},
    });
    fixture.seed(OWNER, &seeded).await?;

    fixture.record(&["one.rs"], Some(120.0), 150.0).await?;

    assert_eq!(fixture.variables(OWNER).await?, seeded);
    assert_ne!(fixture.had_edits(OWNER).await?, Some(true));
    Ok(())
}
