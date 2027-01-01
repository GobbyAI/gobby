//! `merge_worktree` and `push_branch` on the native checkout family.
//!
//! Part A is Python's `_merge_worktree_impl` up to the checkout mutation lock
//! (`worktrees/_sync.py:151-375`): resolution, the refusals, and the reconciled answer for a
//! merged row with its schema-identity cutover advisory. Part B covers the checkout
//! transaction and settlement. `push_branch` is
//! `_sync.py:889-949`, with the caller's remote and branch names refused before Git runs
//! (named difference: Python passes them raw, which allows option and transport injection).
//! The recorded rows replay through the shared sync fixture, which repeats the recorder's
//! Git topology.

use std::path::Path;

use anyhow::{Context, Result};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::ag4_checkouts_sync::{
    BASE, Base, Fixture, PROJECT, WORKTREE, api_key, git, recorded_git,
};

const MERGE: &str = include_str!(
    "../../../tests/fixtures/port/ag4-checkouts/cases/mcp-gobby-worktrees-merge-worktree.json"
);
const PUSH: &str = include_str!(
    "../../../tests/fixtures/port/ag4-checkouts/cases/mcp-gobby-worktrees-push-branch.json"
);
const SCHEMA_IDENTITY_PATH: &str = "src/gobby/storage/schema_expected_identity.json";
const CUTOVER_COMMAND: &str = "uv run gobby cutover --path .";
/// The one refusal a hostile push remote or branch gets; it never echoes the value.
const PUSH_REFUSAL: &str = "Invalid push remote or branch name";
const TASK: Uuid = uuid::uuid!("3f6c2a71-5d84-4e0b-9c1a-7b2e8d4f6a10");

impl Fixture {
    fn checkout(&self) -> std::path::PathBuf {
        self.root.join("checkout")
    }

    fn text(path: &Path) -> Result<String> {
        Ok(path.to_str().context("fixture path")?.to_owned())
    }

    async fn merge(&self, arguments: Value) -> Value {
        self.mcp(&api_key(), "gobby-worktrees", "merge_worktree", &arguments)
            .await
    }

    async fn push(&self, arguments: Value) -> Value {
        self.mcp(&api_key(), "gobby-worktrees", "push_branch", &arguments)
            .await
    }

    /// The worktree row's status columns.
    async fn status(&self) -> Result<Value> {
        let row = self
            .pool
            .get()
            .await?
            .query_one(
                "SELECT jsonb_build_object('status', status, 'merged', merged_at IS NOT NULL, \
                 'cleanup', cleanup_after IS NOT NULL) FROM worktrees WHERE id = $1",
                &[&WORKTREE],
            )
            .await?;
        Ok(row.try_get(0)?)
    }

    /// Mark the row merged without the times `mark_merged` writes, so a reconcile shows them.
    async fn merged_without_times(&self) -> Result<()> {
        self.pool
            .get()
            .await?
            .execute(
                "UPDATE worktrees SET status = 'merged', merged_at = NULL, cleanup_after = NULL \
                 WHERE id = $1",
                &[&WORKTREE],
            )
            .await?;
        Ok(())
    }

    /// A task for the worktree row, with an artifact row naming `base` as its fork.
    async fn task_with_base(&self, base: &str) -> Result<()> {
        let conn = self.pool.get().await?;
        conn.execute(
            "INSERT INTO tasks(id, project_id, title, validation_criteria) \
             VALUES ($1, $2, 'Checkout merge fixture', 'Merge the worktree')",
            &[&TASK, &PROJECT],
        )
        .await?;
        conn.execute(
            "UPDATE worktrees SET task_id = $1 WHERE id = $2",
            &[&TASK, &WORKTREE],
        )
        .await?;
        let path = Self::text(&self.worktree)?;
        conn.execute(
            "INSERT INTO task_artifacts(task_id, worktree_id, worktree_path, base_commit_sha) \
             VALUES ($1, $2, $3, $4)",
            &[&TASK, &WORKTREE, &path, &base],
        )
        .await?;
        Ok(())
    }

    /// A landing receipt for `commit` naming `integration_base`, recorded at `at`.
    async fn receipt(&self, commit: &str, integration_base: &str, at: &str) -> Result<()> {
        let body = json!({
            "kind": "landing",
            "commit_sha": commit,
            "facts": {"integration_base": integration_base},
        })
        .to_string();
        self.pool
            .get()
            .await?
            .execute(
                "INSERT INTO task_comments(id, task_id, author, author_type, body, created_at) \
                 VALUES ($1, $2, 'landing-session', 'close_receipt', $3, $4::text::timestamptz)",
                &[&Uuid::new_v4(), &TASK, &body, &at],
            )
            .await?;
        Ok(())
    }

    /// Commit a schema identity change on the worktree branch and return its SHA.
    fn change_schema_identity(&self) -> Result<String> {
        let file = self.worktree.join(SCHEMA_IDENTITY_PATH);
        std::fs::create_dir_all(file.parent().context("schema identity parent")?)?;
        std::fs::write(&file, b"{\"identity\": \"changed\"}\n")?;
        git(&self.worktree, &["add", SCHEMA_IDENTITY_PATH])?;
        git(&self.worktree, &["commit", "-m", "Change schema identity"])?;
        Ok(git(&self.worktree, &["rev-parse", "HEAD"])?
            .trim()
            .to_owned())
    }

    /// Land the worktree branch on `main` by fast-forward and return the new tip.
    fn fast_forward(&self) -> Result<String> {
        git(
            &self.checkout(),
            &["merge", "--ff-only", "existing-worktree"],
        )?;
        Ok(git(&self.checkout(), &["rev-parse", "main"])?
            .trim()
            .to_owned())
    }

    /// Land the worktree branch on an advanced `main` with a merge and return the merge.
    fn landing_merge(&self) -> Result<String> {
        std::fs::write(self.checkout().join("other.txt"), b"main moved on\n")?;
        git(&self.checkout(), &["add", "other.txt"])?;
        git(&self.checkout(), &["commit", "-m", "Advance main"])?;
        git(
            &self.checkout(),
            &[
                "merge",
                "--no-ff",
                "-m",
                "Land worktree",
                "existing-worktree",
            ],
        )?;
        Ok(git(&self.checkout(), &["rev-parse", "main"])?
            .trim()
            .to_owned())
    }

    /// Python's reconciled answer for the default source and target.
    fn reconciled(&self, sha: &str, cutover_required: bool) -> Result<Value> {
        let checkout = Self::text(&self.checkout())?;
        let mut answer = json!({
            "message": "existing-worktree is already merged into local main; reconciled completed merge",
            "worktree_path": Self::text(&self.worktree)?,
            "project_path": checkout,
            "target_worktree_path": checkout,
            "source_branch": "existing-worktree",
            "target_branch": "main",
            "merged": true,
            "reconciled": true,
            "pushed": false,
            "merge_sha": sha,
            "target_head_sha": sha,
            "commit_sha": sha,
            "cutover_required": cutover_required,
        });
        if cutover_required {
            answer["changed_schema_identity_path"] = json!(SCHEMA_IDENTITY_PATH);
            answer["cutover_command"] = json!(CUTOVER_COMMAND);
        }
        Ok(json!({ "result": answer }))
    }
}

fn failure(error: impl Into<String>) -> Value {
    json!({"result": {"success": false, "error": error.into()}})
}

/// Replay one recorded variant: the answer, Git after and the rows after. With
/// `recorded_start` the fixture must also start where the recording did and end where it
/// ended; without it (a variant recorded on another topology whose answer names no commit),
/// Git must end as the fixture built it.
async fn replay(shard: &str, variant: &str, recorded_start: bool) -> Result<()> {
    let shard: Value = serde_json::from_str(shard)?;
    let case = shard["cases"]
        .as_array()
        .context("recorded cases")?
        .iter()
        .find(|case| case["variant"] == variant)
        .context("recorded variant")?;
    let fixture = Fixture::open(Base::WorktreeAhead).await?;
    let before = tokio::task::block_in_place(|| fixture.git_state())?;
    let after = if recorded_start {
        assert_eq!(
            before,
            recorded_git(&case["git"]["before"]),
            "{variant}: fixture Git does not match the recorded starting state"
        );
        recorded_git(&case["git"]["after"])
    } else {
        before
    };
    let (rows_before, _) = fixture.rows().await?;
    let arguments = fixture.materialize(&case["arguments"])?;
    let identity = shard["identity"].as_str().context("identity")?;
    let tool = identity.rsplit(':').next().context("tool")?;
    let answer = fixture
        .mcp(&api_key(), "gobby-worktrees", tool, &arguments)
        .await;
    assert_eq!(answer, fixture.materialize(&case["envelope"])?, "{variant}");
    assert_eq!(
        tokio::task::block_in_place(|| fixture.git_state())?,
        after,
        "{variant}: Git after"
    );
    let (rows_after, _) = fixture.rows().await?;
    assert_eq!(rows_after, rows_before, "{variant}: rows");
    Ok(())
}

/// The recorded push of the worktree branch to `origin` under its own name.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recorded_push_branch() -> Result<()> {
    replay(PUSH, "default", true).await
}

/// A target branch the checkout does not have is refused with the resolved paths and names.
/// The variant was recorded on another Git topology; its answer names no commit, so it
/// replays on the shared fixture with Git left as built. The recorded `null` variant is the
/// schema check's answer, pinned by `ag4_checkouts_descriptors`; the merge variants are
/// part B.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recorded_merge_missing_target() -> Result<()> {
    replay(MERGE, "missing-target", false).await
}

/// Each refusal before any merge, in Python's order, leaves Git and the row alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn merge_refusals_match_python() -> Result<()> {
    let fixture = Fixture::open(Base::WorktreeAhead).await?;
    let git_before = tokio::task::block_in_place(|| fixture.git_state())?;
    let (rows_before, _) = fixture.rows().await?;
    let id = WORKTREE.to_string();
    let unknown = Uuid::new_v4().to_string();

    assert_eq!(
        fixture.merge(json!({"worktree_id": unknown})).await,
        failure(format!("Worktree '{unknown}' not found"))
    );
    assert_eq!(
        fixture
            .merge(json!({"worktree_id": id, "push": true}))
            .await,
        failure(
            "merge_worktree is local-only and never pushes to remote. Use the explicit PR \
             delivery flow for remote publication."
        )
    );
    assert_eq!(
        fixture
            .merge(json!({"worktree_id": id, "prefer_remote": true}))
            .await,
        failure(
            "merge_worktree merges into the local target branch; remote target refs are only \
             valid in the PR delivery flow."
        )
    );
    assert_eq!(
        fixture
            .merge(json!({"worktree_id": id, "target_branch": "origin/main"}))
            .await,
        failure("merge_worktree requires a local target branch, got remote ref 'origin/main'")
    );
    let worktree = Fixture::text(&fixture.worktree)?;
    let checkout = Fixture::text(&fixture.checkout())?;
    assert_eq!(
        fixture
            .merge(json!({"worktree_id": id, "source_branch": "absent"}))
            .await,
        json!({"result": {
            "success": false,
            "error": "Local source branch 'absent' not found",
            "worktree_path": worktree,
            "project_path": checkout,
            "source_branch": "absent",
            "target_branch": "main",
        }})
    );
    // A detached row is refused before the push and remote options are read.
    fixture
        .pool
        .get()
        .await?
        .execute(
            "UPDATE worktrees SET branch_name = NULL WHERE id = $1",
            &[&WORKTREE],
        )
        .await?;
    assert_eq!(
        fixture
            .merge(json!({"worktree_id": id, "push": true, "prefer_remote": true}))
            .await,
        failure(format!("Detached worktree '{id}' cannot be merged"))
    );

    assert_eq!(
        tokio::task::block_in_place(|| fixture.git_state())?,
        git_before
    );
    let (mut rows_after, _) = fixture.rows().await?;
    rows_after["worktrees"][0]["branch_name"] = json!("existing-worktree");
    assert_eq!(rows_after, rows_before);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recorded_clean_merge_lands_and_settles() -> Result<()> {
    let recording: Value = serde_json::from_str(MERGE)?;
    let case = recording["cases"]
        .as_array()
        .context("merge cases")?
        .iter()
        .find(|case| case["variant"] == "no-tracked-gobby")
        .context("clean merge case")?;
    let fixture = Fixture::open(Base::WorktreeAhead).await?;
    let mut recorded_before = recorded_git(&case["git"]["before"]);
    let mut recorded_after = recorded_git(&case["git"]["after"]);
    // The shared checkout fixture measures tracked.txt only.
    for state in [&mut recorded_before, &mut recorded_after] {
        for repository in state
            .as_object_mut()
            .context("recorded repositories")?
            .values_mut()
        {
            if let Some(files) = repository.get_mut("files").and_then(Value::as_object_mut) {
                files.remove(".gobby/synthetic-sync.txt");
            }
        }
    }
    assert_eq!(fixture.git_state()?, recorded_before);
    let (rows_before, _) = fixture.rows().await?;
    let answer = fixture
        .merge(fixture.materialize(&case["arguments"])?)
        .await;
    let head = git(&fixture.checkout(), &["rev-parse", "HEAD"])?;
    let head = head.trim();
    let recorded_head = case["envelope"]["result"]["merge_sha"]
        .as_str()
        .context("recorded merge SHA")?;
    let substitute_head = |value: &Value| -> Result<Value> {
        Ok(serde_json::from_str(
            &value.to_string().replace(recorded_head, head),
        )?)
    };
    assert_eq!(
        answer,
        substitute_head(&fixture.materialize(&case["envelope"])?)?
    );
    assert_eq!(fixture.git_state()?, substitute_head(&recorded_after)?);
    let parents = git(
        &fixture.checkout(),
        &["rev-list", "--parents", "-1", "HEAD"],
    )?;
    let source = git(&fixture.worktree, &["rev-parse", "HEAD"])?;
    assert_eq!(
        parents.split_whitespace().collect::<Vec<_>>(),
        [head, BASE, source.trim()]
    );
    let delta = &case["db"]["delta"]["worktrees"]["changed"][0];
    let mut rows_expected = rows_before;
    let row = &mut rows_expected["worktrees"][0];
    let rows_after = fixture.rows().await?.0;
    for key in ["status", "merged_at", "cleanup_after"] {
        assert_eq!(row[key], delta["before"][key]);
        row[key] = if delta["after"][key] == "<datetime>" {
            let actual = rows_after["worktrees"][0][key].as_str().context(key)?;
            assert!(!actual.is_empty());
            json!(actual)
        } else {
            delta["after"][key].clone()
        };
    }
    assert_eq!(rows_after, rows_expected);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn staged_target_lands_by_fast_forward_and_keeps_index() -> Result<()> {
    let fixture = Fixture::open(Base::WorktreeAhead).await?;
    let target = fixture.checkout();
    std::fs::write(target.join("local.txt"), "staged user data\n")?;
    git(&target, &["add", "local.txt"])?;
    std::fs::write(target.join("local.txt"), "unstaged user data\n")?;
    let entry = git(&target, &["ls-files", "--stage", "--", "local.txt"])?;
    let remote_before = fixture.git_state()?["bare_refs"].clone();
    let answer = fixture.merge(json!({"worktree_id": WORKTREE})).await;
    assert_eq!(answer["result"]["landing"], "fast-forward", "{answer}");
    assert_eq!(answer["result"]["merged"], true, "{answer}");
    assert_eq!(answer["result"]["pushed"], false, "{answer}");
    let head = git(&target, &["rev-parse", "HEAD"])?;
    assert_eq!(answer["result"]["merge_sha"], head.trim());
    assert_eq!(head, git(&fixture.worktree, &["rev-parse", "HEAD"])?);
    assert_eq!(
        git(&target, &["ls-files", "--stage", "--", "local.txt"])?,
        entry
    );
    assert_eq!(
        std::fs::read_to_string(target.join("local.txt"))?,
        "unstaged user data\n"
    );
    assert_eq!(fixture.git_state()?["bare_refs"], remote_before);
    assert_eq!(
        fixture.status().await?,
        json!({"status":"merged","merged":true,"cleanup":true})
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn overlapping_target_dirt_is_refused_without_changes() -> Result<()> {
    let fixture = Fixture::open(Base::WorktreeAhead).await?;
    std::fs::write(fixture.checkout().join("tracked.txt"), "user data\n")?;
    let git_before = fixture.git_state()?;
    let rows_before = fixture.rows().await?;
    let answer = fixture.merge(json!({"worktree_id": WORKTREE})).await;
    assert_eq!(answer["result"]["success"], false, "{answer}");
    assert_eq!(
        answer["result"]["error"],
        "Target checkout has uncommitted changes that overlap merge"
    );
    assert_eq!(
        answer["result"]["overlapping_dirty_paths"],
        json!(["tracked.txt"])
    );
    assert_eq!(fixture.git_state()?, git_before);
    assert_eq!(fixture.rows().await?, rows_before);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn conflicting_merge_aborts_and_keeps_checkout_and_rows() -> Result<()> {
    let fixture = Fixture::open(Base::Diverged).await?;
    let git_before = fixture.git_state()?;
    let rows_before = fixture.rows().await?;
    let answer = fixture.merge(json!({"worktree_id": WORKTREE})).await;
    assert_eq!(answer["result"]["success"], false, "{answer}");
    assert_eq!(answer["result"]["has_conflicts"], true, "{answer}");
    assert_eq!(answer["result"]["merged"], false, "{answer}");
    assert_eq!(answer["result"]["conflicted_files"], json!(["tracked.txt"]));
    assert!(!fixture.checkout().join(".git/MERGE_HEAD").exists());
    assert_eq!(fixture.git_state()?, git_before);
    assert_eq!(fixture.rows().await?, rows_before);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gobby_only_dirt_and_a_preexisting_stash_survive_landing() -> Result<()> {
    use std::sync::Arc;

    let fixture = Arc::new(Fixture::open(Base::WorktreeAhead).await?);
    let target = fixture.checkout();
    std::fs::write(target.join("tracked.txt"), "earlier user data\n")?;
    git(&target, &["stash", "push", "-m", "earlier stash"])?;
    let earlier = git(&target, &["rev-parse", "refs/stash"])?;
    let metadata = dirty_gobby_sync_file(&target)?;
    let owner = crate::ag4_checkouts_fence::arm(&fixture._database, &fixture.pool).await?;
    owner
        .batch_execute("BEGIN; LOCK TABLE worktrees IN SHARE MODE")
        .await?;
    let target_ref = target.join(".git/refs/heads/main");
    let before = std::fs::read_to_string(&target_ref)?;
    let merge = start_merge(&fixture);
    let observed = async {
        wait_for_ref_move(&target_ref, &before, &merge).await?;
        let operation = git(&target, &["rev-parse", "refs/stash"])?;
        std::fs::write(fixture.worktree.join("tracked.txt"), "other writer\n")?;
        git(&fixture.worktree, &["stash", "push", "-m", "other writer"])?;
        let concurrent = git(&fixture.worktree, &["rev-parse", "refs/stash"])?;
        Ok::<_, anyhow::Error>((operation, concurrent))
    }
    .await;
    owner.batch_execute("ROLLBACK").await?;
    let answer = merge.await?;
    let (operation, concurrent) = observed.with_context(|| format!("merge response: {answer}"))?;
    assert_ne!(operation, earlier, "the merge produced its own stash");
    assert_eq!(answer["result"]["landing"], "merge", "{answer}");
    assert_eq!(answer["result"]["merged"], true, "{answer}");
    assert_eq!(answer["result"]["stash_sha"], operation.trim(), "{answer}");
    assert!(
        answer["result"]["stash_notice"]
            .as_str()
            .is_some_and(|notice| notice.contains("kept"))
    );
    assert_eq!(std::fs::read_to_string(metadata)?, "dirty sync state\n");
    let stash = git(&target, &["stash", "list", "--format=%H"])?;
    assert_eq!(
        stash.lines().collect::<Vec<_>>(),
        [concurrent.trim(), operation.trim(), earlier.trim()]
    );
    assert_eq!(
        fixture.status().await?,
        json!({"status":"merged","merged":true,"cleanup":true})
    );
    Ok(())
}

fn dirty_gobby_sync_file(target: &Path) -> Result<std::path::PathBuf> {
    std::fs::create_dir_all(target.join(".gobby"))?;
    let metadata = target.join(".gobby/synthetic-sync.txt");
    std::fs::write(&metadata, "base sync state\n")?;
    git(target, &["add", ".gobby/synthetic-sync.txt"])?;
    git(target, &["commit", "-m", "Track sync state"])?;
    std::fs::write(&metadata, "dirty sync state\n")?;
    Ok(metadata)
}

fn assert_retained_stash(target: &Path, reply: &Value) -> Result<()> {
    let oid = reply["result"]["stash_sha"]
        .as_str()
        .context("operation stash SHA")?;
    let stashes = git(target, &["stash", "list", "--format=%H%x00%gs"])?;
    assert!(stashes.lines().any(|entry| {
        entry
            .split_once('\0')
            .is_some_and(|(listed, subject)| listed == oid && subject.contains("gobby-merge"))
    }));
    let object = format!("{oid}:.gobby/synthetic-sync.txt");
    assert_eq!(git(target, &["show", &object])?, "dirty sync state\n");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn merge_conflict_retains_the_restored_gobby_stash() -> Result<()> {
    let fixture = Fixture::open(Base::Diverged).await?;
    let target = fixture.checkout();
    let metadata = dirty_gobby_sync_file(&target)?;
    let before = fixture.rows().await?;
    let reply = fixture.merge(json!({"worktree_id": WORKTREE})).await;
    assert_eq!(reply["result"]["has_conflicts"], true, "{reply}");
    assert_eq!(std::fs::read_to_string(metadata)?, "dirty sync state\n");
    assert_retained_stash(&target, &reply)?;
    assert_eq!(fixture.rows().await?, before);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn merge_refuses_repository_filter_configuration() -> Result<()> {
    let fixture = Fixture::open(Base::WorktreeAhead).await?;
    let target = fixture.checkout();
    git(
        &target,
        &[
            "config",
            "filter.fixture.clean",
            "fixture-filter-placeholder",
        ],
    )?;
    let before = fixture.git_state()?;
    let rows = fixture.rows().await?;
    let reply = fixture.merge(json!({"worktree_id": WORKTREE})).await;
    assert_eq!(reply["result"]["success"], false, "{reply}");
    let error = reply["result"]["error"]
        .as_str()
        .context("config refusal")?;
    assert!(error.contains("filter"), "{reply}");
    assert!(!error.contains("fixture-filter-placeholder"), "{reply}");
    assert_eq!(fixture.git_state()?, before);
    assert_eq!(fixture.rows().await?, rows);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn merge_worktree_matches_python_for_builtin_union() -> Result<()> {
    for incoming in [false, true] {
        let fixture = Fixture::open(Base::Diverged).await?;
        let target = fixture.checkout();
        let attributes_checkout = if incoming { &fixture.worktree } else { &target };
        std::fs::write(
            attributes_checkout.join(".gitattributes"),
            "*.txt merge=union\n",
        )?;
        git(attributes_checkout, &["add", ".gitattributes"])?;
        git(
            attributes_checkout,
            &["commit", "-m", "Set merge attribute"],
        )?;
        let head = git(&target, &["rev-parse", "HEAD"])?;

        // The local merge in worktrees/_sync.py runs this Git command.
        let python = git(
            &target,
            &["merge", "existing-worktree", "--no-ff", "--no-edit"],
        );
        if python.is_ok() {
            let expected = git(&target, &["rev-parse", "HEAD:tracked.txt"])?;
            let bytes = std::fs::read(target.join("tracked.txt"))?;
            git(&target, &["reset", "--hard", head.trim()])?;
            let reply = fixture.merge(json!({"worktree_id": WORKTREE})).await;
            let result = &reply["result"];
            let error = &result["structuredContent"];
            let message = result["message"]
                .as_str()
                .or_else(|| error["message"].as_str());
            assert_eq!(
                result["success"], true,
                "native union failure: incoming={incoming} code={} class={} error={} message={message:?}",
                result["code"], error["class"], result["error"],
            );
            assert_eq!(git(&target, &["rev-parse", "HEAD:tracked.txt"])?, expected);
            assert_eq!(std::fs::read(target.join("tracked.txt"))?, bytes);
        } else {
            let conflicts = git(&target, &["diff", "--name-only", "--diff-filter=U"])?;
            assert_eq!(conflicts.trim_end(), "tracked.txt", "{python:?}");
            git(&target, &["merge", "--abort"])?;
            let before = fixture.git_state()?;
            let rows = fixture.rows().await?;
            let reply = fixture.merge(json!({"worktree_id": WORKTREE})).await;
            assert_eq!(reply["result"]["has_conflicts"], true, "{reply}");
            assert_eq!(reply["result"]["conflicted_files"], json!(["tracked.txt"]));
            assert_eq!(fixture.git_state()?, before);
            assert_eq!(fixture.rows().await?, rows);
        }
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn merge_refuses_symlink_addition_change_and_removal() -> Result<()> {
    use std::os::unix::fs::symlink;

    for operation in ["add", "change", "remove"] {
        let fixture = Fixture::open(Base::Unchanged).await?;
        let target = fixture.checkout();
        let source_link = fixture.worktree.join("tracked-link");
        let target_link = target.join("tracked-link");
        if operation != "add" {
            symlink("tracked.txt", &target_link)?;
            git(&target, &["add", "--", "tracked-link"])?;
            git(&target, &["commit", "-m", "Track link"])?;
            git(&fixture.worktree, &["merge", "--ff-only", "main"])?;
            std::fs::remove_file(&source_link)?;
        }
        if operation != "remove" {
            symlink("new-destination.txt", &source_link)?;
        }
        git(&fixture.worktree, &["add", "-A", "--", "tracked-link"])?;
        git(&fixture.worktree, &["commit", "-m", "Change link state"])?;
        let before = fixture.git_state()?;
        let index = git(&target, &["ls-files", "--stage"])?;
        let rows = fixture.rows().await?;

        let reply = fixture.merge(json!({"worktree_id": WORKTREE})).await;

        assert_eq!(reply["result"]["success"], false, "{operation}: {reply}");
        let error = reply["result"]["error"]
            .as_str()
            .context("symlink refusal")?;
        assert!(error.contains("symbolic link"), "{operation}: {reply}");
        assert_eq!(fixture.git_state()?, before, "{operation}");
        assert_eq!(git(&target, &["ls-files", "--stage"])?, index);
        if operation == "add" {
            assert!(target_link.symlink_metadata().is_err());
        } else {
            assert_eq!(std::fs::read_link(target_link)?, Path::new("tracked.txt"));
        }
        assert_eq!(fixture.rows().await?, rows);
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_lease_refuses_merge_reconciliation() -> Result<()> {
    use crate::ag4_checkouts_fence::{arm, rotate};
    let fixture = Fixture::open(Base::WorktreeAhead).await?;
    tokio::task::block_in_place(|| fixture.fast_forward())?;
    fixture.merged_without_times().await?;
    let before = fixture.status().await?;
    let owner = arm(&fixture._database, &fixture.pool).await?;
    rotate(&owner).await?;
    let reply = fixture.merge(json!({"worktree_id": WORKTREE})).await;
    assert_eq!(fixture.status().await?, before, "{reply}");
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn superseded_lease_refuses_merge_and_push_before_git_moves() -> Result<()> {
    use crate::ag4_checkouts_fence::{arm, rotate};
    let fixture = Fixture::open(Base::WorktreeAhead).await?;
    let owner = arm(&fixture._database, &fixture.pool).await?;
    rotate(&owner).await?;
    assert_fenced_writes(&fixture).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn revoked_lease_refuses_merge_and_push_before_git_moves() -> Result<()> {
    let fixture = Fixture::open(Base::WorktreeAhead).await?;
    let _owner = crate::ag4_checkouts_fence::arm(&fixture._database, &fixture.pool).await?;
    fixture.pool.revoke_fence();
    assert_fenced_writes(&fixture).await
}

async fn assert_fenced_writes(fixture: &Fixture) -> Result<()> {
    let git_before = fixture.git_state()?;
    let rows_before = fixture.rows().await?;
    let merged = fixture.merge(json!({"worktree_id": WORKTREE})).await;
    assert_eq!(merged["result"]["isError"], true, "{merged}");
    assert_eq!(fixture.git_state()?, git_before);
    assert_eq!(fixture.rows().await?, rows_before);

    let pushed = fixture
        .push(json!({"worktree_id": WORKTREE, "target_branch": "published"}))
        .await;
    assert_eq!(pushed["result"]["isError"], true, "{pushed}");
    assert_eq!(fixture.git_state()?, git_before);
    assert_eq!(fixture.rows().await?, rows_before);
    Ok(())
}

fn assert_unsettled(reply: &Value) {
    assert_ne!(reply["result"]["merged"], true, "{reply}");
    assert_ne!(reply["result"]["success"], true, "{reply}");
    assert!(reply["result"].to_string().contains("unsettled"), "{reply}");
}

fn start_merge(fixture: &std::sync::Arc<Fixture>) -> tokio::task::JoinHandle<Value> {
    let fixture = std::sync::Arc::clone(fixture);
    tokio::spawn(async move { fixture.merge(json!({"worktree_id": WORKTREE})).await })
}

async fn wait_for_ref_move(
    target_ref: &Path,
    before: &str,
    merge: &tokio::task::JoinHandle<Value>,
) -> Result<String> {
    use std::time::Duration;

    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let observed = std::fs::read_to_string(target_ref)?;
            if observed != before {
                return Ok(observed);
            }
            anyhow::ensure!(
                !merge.is_finished(),
                "merge completed without moving the ref"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .context("waiting for target ref move")?
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn merge_can_settle_under_a_new_lease_without_a_second_commit() -> Result<()> {
    use crate::ag4_checkouts_fence::{arm, rebind};
    use std::sync::Arc;

    let fixture = Arc::new(Fixture::open(Base::WorktreeAhead).await?);
    let owner = arm(&fixture._database, &fixture.pool).await?;
    let target = fixture.checkout();
    dirty_gobby_sync_file(&target)?;
    let target_ref = target.join(".git/refs/heads/main");
    let before = std::fs::read_to_string(&target_ref)?;
    let rows = fixture.rows().await?;
    // Reads can proceed while row settlement waits for the write lock.
    owner
        .batch_execute("BEGIN; LOCK TABLE worktrees IN SHARE MODE")
        .await?;
    let merge = start_merge(&fixture);
    let landed = wait_for_ref_move(&target_ref, &before, &merge).await;
    fixture.pool.revoke_fence();
    owner.batch_execute("ROLLBACK").await?;
    let reply = merge.await?;
    let landed = landed.with_context(|| format!("merge response: {reply}"))?;
    assert_unsettled(&reply);
    assert_retained_stash(&target, &reply)?;
    assert_eq!(fixture.rows().await?, rows);
    assert_eq!(git(&target, &["rev-parse", "HEAD"])?, landed);

    rebind(&owner, &fixture.pool).await?;
    let retry = fixture.merge(json!({"worktree_id": WORKTREE})).await;
    assert_eq!(retry["result"]["merged"], true, "{retry}");
    assert_eq!(retry["result"]["merge_sha"], landed.trim(), "{retry}");
    assert_eq!(git(&target, &["rev-parse", "HEAD"])?, landed);
    assert_eq!(fixture.status().await?["status"], "merged");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn merge_revoked_while_waiting_for_prewrite_authority_preserves_checkout() -> Result<()> {
    use std::{sync::Arc, time::Duration};
    use tokio_postgres::NoTls;

    let fixture = Arc::new(Fixture::open(Base::WorktreeAhead).await?);
    let owner = crate::ag4_checkouts_fence::arm(&fixture._database, &fixture.pool).await?;
    let target = fixture.checkout();
    let before = fixture.git_state()?;
    let index = git(&target, &["ls-files", "--stage"])?;
    let rows = fixture.rows().await?;
    let (observer, connection) = tokio_postgres::connect(fixture._database.url(), NoTls).await?;
    tokio::spawn(connection);
    owner
        .batch_execute("BEGIN; LOCK TABLE deployment_runtime IN ACCESS EXCLUSIVE MODE")
        .await?;
    let mut merge = tokio::spawn({
        let fixture = Arc::clone(&fixture);
        async move { fixture.merge(json!({"worktree_id": WORKTREE})).await }
    });
    let reached = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            tokio::select! {
                reply = &mut merge => anyhow::bail!("merge answered before checking write authority: {}", reply?),
                _ = tokio::time::sleep(Duration::from_millis(10)) => {
                    let waiting: bool = observer.query_one(
                        "SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE datname=current_database() \
                         AND application_name='gobby-gdaemon-ag4-sync-fixture' \
                         AND wait_event_type='Lock' AND query LIKE '%deployment_runtime%')",
                        &[],
                    ).await?.get(0);
                    if waiting {
                        return Ok(());
                    }
                }
            }
        }
    })
    .await;
    fixture.pool.revoke_fence();
    owner.batch_execute("ROLLBACK").await?;
    reached.context("waiting for checkout write authority check")??;
    let reply = merge.await?;
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    assert_eq!(fixture.git_state()?, before);
    assert_eq!(git(&target, &["ls-files", "--stage"])?, index);
    assert_eq!(fixture.rows().await?, rows);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn push_keeps_the_configured_destination_captured_before_the_authority_wait() -> Result<()> {
    use std::{sync::Arc, time::Duration};
    use tokio_postgres::NoTls;

    let fixture = Arc::new(Fixture::open(Base::WorktreeAhead).await?);
    let owner = crate::ag4_checkouts_fence::arm(&fixture._database, &fixture.pool).await?;
    let target = fixture.checkout();
    let expected = fixture.root.join("remote.git");
    let alternate = fixture.root.join("alternate.git");
    git(
        &fixture.root,
        &["init", "--bare", Fixture::text(&alternate)?.as_str()],
    )?;
    let url = format!("file://{}", alternate.display());
    let (observer, connection) = tokio_postgres::connect(fixture._database.url(), NoTls).await?;
    tokio::spawn(connection);
    owner
        .batch_execute("BEGIN; LOCK TABLE deployment_runtime IN ACCESS EXCLUSIVE MODE")
        .await?;
    let pending = tokio::spawn({
        let fixture = Arc::clone(&fixture);
        async move {
            fixture
                .push(json!({"worktree_id": WORKTREE, "target_branch": "published"}))
                .await
        }
    });
    let changed = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            anyhow::ensure!(
                !pending.is_finished(),
                "push completed before the authority check"
            );
            if observer.query_one(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE datname=current_database() \
                 AND application_name='gobby-gdaemon-ag4-sync-fixture' \
                 AND wait_event_type='Lock' AND query LIKE '%deployment_runtime%')",
                &[],
            ).await?.get::<_, bool>(0) {
                git(&target, &["remote", "set-url", "origin", &url])?;
                return Ok::<_, anyhow::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    owner.batch_execute("ROLLBACK").await?;
    let reply = pending.await?;
    changed.with_context(|| format!("waiting to retarget push: {reply}"))??;
    assert_unsettled(&reply);
    assert_eq!(
        git(&expected, &["rev-parse", "refs/heads/published"])?,
        git(&fixture.worktree, &["rev-parse", "HEAD"])?
    );
    assert_eq!(git(&alternate, &["for-each-ref", "refs/heads"])?, "");
    assert_eq!(
        git(&target, &["for-each-ref", "refs/remotes/origin/published"])?,
        ""
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn push_does_not_follow_a_symbolic_tracking_ref() -> Result<()> {
    let fixture = Fixture::open(Base::WorktreeAhead).await?;
    let target = fixture.checkout();
    let tracking = "refs/remotes/origin/published";
    let protected = "refs/heads/main";
    git(&target, &["symbolic-ref", tracking, protected])?;
    let before = fixture.git_state()?;

    let reply = fixture
        .push(json!({"worktree_id": WORKTREE, "target_branch": "published"}))
        .await;

    assert_eq!(reply["result"]["success"], false, "{reply}");
    assert_eq!(git(&target, &["symbolic-ref", tracking])?.trim(), protected);
    assert_eq!(fixture.git_state()?, before);
    Ok(())
}

/// A merged row whose branch `main` already holds is reconciled: the target tip is the
/// answer and the row gets `mark_merged`'s times. A fast-forward with no task has no fork to
/// read, so no cutover is reported.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn merged_row_on_target_is_reconciled() -> Result<()> {
    let fixture = Fixture::open(Base::WorktreeAhead).await?;
    tokio::task::block_in_place(|| fixture.change_schema_identity())?;
    let tip = tokio::task::block_in_place(|| fixture.fast_forward())?;
    fixture.merged_without_times().await?;
    let git_before = tokio::task::block_in_place(|| fixture.git_state())?;
    assert_eq!(
        fixture
            .merge(json!({"worktree_id": WORKTREE.to_string()}))
            .await,
        fixture.reconciled(&tip, false)?
    );
    assert_eq!(
        fixture.status().await?,
        json!({"status": "merged", "merged": true, "cleanup": true})
    );
    assert_eq!(
        tokio::task::block_in_place(|| fixture.git_state())?,
        git_before
    );
    Ok(())
}

/// A row still marked active is not reconciled even when `main` holds its branch.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn active_row_on_target_is_not_reconciled() -> Result<()> {
    let fixture = Fixture::open(Base::WorktreeAhead).await?;
    let sha = tokio::task::block_in_place(|| fixture.fast_forward())?;
    let answer = fixture
        .merge(json!({"worktree_id": WORKTREE.to_string()}))
        .await;
    assert_eq!(answer["result"]["merged"], true, "{answer}");
    assert_eq!(answer["result"]["merge_sha"], sha, "{answer}");
    assert!(answer["result"].get("reconciled").is_none(), "{answer}");
    assert_eq!(
        fixture.status().await?,
        json!({"status": "merged", "merged": true, "cleanup": true})
    );
    Ok(())
}

/// A landing merge keeps the pre-landing target as its first parent, so the fork is read
/// from it, and a schema identity change since that fork asks for a cutover.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconciled_landing_merge_reports_cutover() -> Result<()> {
    let fixture = Fixture::open(Base::WorktreeAhead).await?;
    tokio::task::block_in_place(|| fixture.change_schema_identity())?;
    let merge = tokio::task::block_in_place(|| fixture.landing_merge())?;
    fixture.merged_without_times().await?;
    assert_eq!(
        fixture
            .merge(json!({"worktree_id": WORKTREE.to_string()}))
            .await,
        fixture.reconciled(&merge, true)?
    );
    Ok(())
}

/// A fast-forward landing leaves no merge; the task's recorded fork decides the cutover.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconciled_fast_forward_reads_the_task_fork() -> Result<()> {
    let fixture = Fixture::open(Base::WorktreeAhead).await?;
    tokio::task::block_in_place(|| fixture.change_schema_identity())?;
    let tip = tokio::task::block_in_place(|| fixture.fast_forward())?;
    fixture.merged_without_times().await?;
    fixture.task_with_base(BASE).await?;
    assert_eq!(
        fixture
            .merge(json!({"worktree_id": WORKTREE.to_string()}))
            .await,
        fixture.reconciled(&tip, true)?
    );
    Ok(())
}

/// The newest landing receipt for the landed tip names the fork ahead of the task's recorded
/// one: here it names the tip itself, so nothing changed and no cutover is reported.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconciled_fast_forward_prefers_the_newest_receipt() -> Result<()> {
    let fixture = Fixture::open(Base::WorktreeAhead).await?;
    tokio::task::block_in_place(|| fixture.change_schema_identity())?;
    let tip = tokio::task::block_in_place(|| fixture.fast_forward())?;
    fixture.merged_without_times().await?;
    fixture.task_with_base(BASE).await?;
    fixture
        .receipt(&tip, BASE, "2026-01-01T00:00:00+00:00")
        .await?;
    fixture
        .receipt(&tip, &tip, "2026-01-02T00:00:00+00:00")
        .await?;
    assert_eq!(
        fixture
            .merge(json!({"worktree_id": WORKTREE.to_string()}))
            .await,
        fixture.reconciled(&tip, false)?
    );
    Ok(())
}

/// A fork Git cannot read leaves the advisory off; the reconcile still answers.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unreadable_fork_reports_no_cutover() -> Result<()> {
    let fixture = Fixture::open(Base::WorktreeAhead).await?;
    tokio::task::block_in_place(|| fixture.change_schema_identity())?;
    let tip = tokio::task::block_in_place(|| fixture.fast_forward())?;
    fixture.merged_without_times().await?;
    fixture
        .task_with_base("0123456789abcdef0123456789abcdef01234567")
        .await?;
    assert_eq!(
        fixture
            .merge(json!({"worktree_id": WORKTREE.to_string()}))
            .await,
        fixture.reconciled(&tip, false)?
    );
    Ok(())
}

/// A recorded fork that starts with '-' stays a revision (#26888): Git never reads it as a
/// diff option, so no `--output` file appears, and as an unreadable fork it leaves the
/// advisory off. A valid fork keeps its outcome (`reconciled_fast_forward_reads_the_task_fork`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn option_shaped_fork_is_never_a_git_option() -> Result<()> {
    let fixture = Fixture::open(Base::WorktreeAhead).await?;
    tokio::task::block_in_place(|| fixture.change_schema_identity())?;
    let tip = tokio::task::block_in_place(|| fixture.fast_forward())?;
    fixture.merged_without_times().await?;
    let planted = fixture.root.join("fork-option-output");
    fixture
        .task_with_base(&format!("--output={}", Fixture::text(&planted)?))
        .await?;
    let answer = fixture
        .merge(json!({"worktree_id": WORKTREE.to_string()}))
        .await;
    assert!(
        !planted.exists(),
        "the recorded fork was read as a git diff option"
    );
    assert_eq!(answer, fixture.reconciled(&tip, false)?);
    Ok(())
}

/// Push refusals: an unknown row, a detached row, and a remote Git cannot reach, whose
/// error is Git's own report.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn push_refusals_and_failure_match_python() -> Result<()> {
    let fixture = Fixture::open(Base::WorktreeAhead).await?;
    let id = WORKTREE.to_string();
    let unknown = Uuid::new_v4().to_string();
    assert_eq!(
        fixture.push(json!({"worktree_id": unknown})).await,
        failure(format!("Worktree '{unknown}' not found"))
    );

    let answer = fixture
        .push(json!({"worktree_id": id, "remote": "missing"}))
        .await;
    let result = &answer["result"];
    let stderr = result["stderr"].as_str().context("push stderr")?;
    assert!(
        stderr.contains("'missing' does not appear to be a git repository"),
        "{answer}"
    );
    assert_eq!(
        answer,
        json!({"result": {
            "success": false,
            "worktree_id": id,
            "worktree_path": Fixture::text(&fixture.worktree)?,
            "branch": "existing-worktree",
            "remote": "missing",
            "target_branch": "existing-worktree",
            "force_with_lease": false,
            "stdout": "",
            "stderr": stderr,
            "error": stderr.trim(),
        }})
    );

    fixture
        .pool
        .get()
        .await?
        .execute(
            "UPDATE worktrees SET branch_name = NULL WHERE id = $1",
            &[&WORKTREE],
        )
        .await?;
    assert_eq!(
        fixture.push(json!({"worktree_id": id})).await,
        failure(format!("Detached worktree '{id}' cannot be pushed"))
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn push_refuses_repository_credential_helpers() -> Result<()> {
    let fixture = Fixture::open(Base::WorktreeAhead).await?;
    git(
        &fixture.checkout(),
        &[
            "config",
            "credential.helper",
            "fixture-credential-placeholder",
        ],
    )?;
    let before = fixture.git_state()?;
    let rows = fixture.rows().await?;
    let reply = fixture
        .push(json!({"worktree_id": WORKTREE, "target_branch": "published"}))
        .await;
    assert_eq!(reply["result"]["success"], false, "{reply}");
    let error = reply["result"]["error"]
        .as_str()
        .context("credential configuration refusal")?;
    assert!(error.contains("credential"), "{reply}");
    assert!(!reply.to_string().contains("fixture-credential-placeholder"));
    assert_eq!(fixture.git_state()?, before);
    assert_eq!(fixture.rows().await?, rows);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn push_refuses_url_credentials_without_echoing_them() -> Result<()> {
    use tracing::instrument::WithSubscriber;

    const PASSWORD: &str = "fixture-password-marker";
    let fixture = Fixture::open(Base::WorktreeAhead).await?;
    let config = fixture.checkout().join(".git/config");
    let original = std::fs::read_to_string(&config)?;
    let url = format!("https://fixture-user:{PASSWORD}@127.0.0.1:1/no-repo");
    let clean = "https://127.0.0.1:1/no-repo";
    let variants = [
        (format!("url = {url}"), String::new(), "credential"),
        (
            format!("url = {clean}\n\tpushurl = {url}"),
            String::new(),
            "pushurl",
        ),
        (
            format!("url = {clean}"),
            format!("\n[url \"{url}\"]\n\tinsteadOf = {clean}\n"),
            "insteadof",
        ),
    ];
    let before = fixture.git_state()?;
    for (setting, rewrite, reason) in variants {
        std::fs::write(
            &config,
            format!("{original}\n[remote \"credential-fixture\"]\n\t{setting}\n{rewrite}"),
        )?;
        let capture = tempfile::NamedTempFile::new()?;
        let writer = capture.reopen()?;
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_writer(move || writer.try_clone().expect("clone fixture log writer"))
            .finish();
        let reply = fixture
            .push(json!({"worktree_id": WORKTREE, "remote": "credential-fixture"}))
            .with_subscriber(subscriber)
            .await;
        assert!(
            !reply.to_string().contains(PASSWORD),
            "push echoed credentials"
        );
        assert!(
            !std::fs::read_to_string(capture.path())?.contains(PASSWORD),
            "push logged credentials"
        );
        assert_eq!(reply["result"]["success"], false);
        let error = reply["result"]["error"].as_str().context("push refusal")?;
        assert!(
            error.to_ascii_lowercase().contains(reason),
            "missing credential refusal for {reason}"
        );
        assert_eq!(fixture.git_state()?, before);
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn push_lease_lost_while_git_runs_is_unsettled_without_retry() -> Result<()> {
    use crate::ag4_checkouts_fence::{arm, rebind};
    use std::{sync::Arc, time::Duration};
    use tokio::net::TcpListener;

    let fixture = Arc::new(Fixture::open(Base::WorktreeAhead).await?);
    let owner = arm(&fixture._database, &fixture.pool).await?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("ssh://{}/fixture.git", listener.local_addr()?);
    git(&fixture.checkout(), &["remote", "add", "held", &endpoint])?;
    let before = fixture.git_state()?;
    let rows = fixture.rows().await?;
    let mut push = tokio::spawn({
        let fixture = Arc::clone(&fixture);
        async move {
            fixture
                .push(json!({"worktree_id": WORKTREE, "remote": "held"}))
                .await
        }
    });
    let stream = tokio::time::timeout(Duration::from_secs(15), async {
        tokio::select! {
            reply = &mut push => anyhow::bail!("push answered before opening the fixture transport: {}", reply?),
            connected = listener.accept() => Ok(connected?.0),
        }
    })
    .await
    .context("waiting for the loopback SSH connection")??;
    rebind(&owner, &fixture.pool).await?;
    drop(stream);
    let reply = tokio::time::timeout(Duration::from_secs(15), &mut push)
        .await
        .context("push did not settle after transport closed")??;
    assert_unsettled(&reply);
    assert!(
        tokio::time::timeout(Duration::from_millis(100), listener.accept())
            .await
            .is_err(),
        "push opened a second connection"
    );
    assert_eq!(fixture.git_state()?, before);
    assert_eq!(fixture.rows().await?, rows);
    Ok(())
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn merge_and_push_suppress_repository_hooks() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::open(Base::WorktreeAhead).await?;
    let target = fixture.checkout();
    let remote = fixture.root.join("remote.git");
    for hook in [
        target.join(".git/hooks/post-merge"),
        target.join(".git/hooks/pre-push"),
        target.join(".git/hooks/reference-transaction"),
        remote.join("hooks/reference-transaction"),
    ] {
        std::fs::write(&hook, "#!/bin/sh\n: > hook-ran\n")?;
        std::fs::set_permissions(hook, std::fs::Permissions::from_mode(0o700))?;
    }

    let merge = fixture.merge(json!({"worktree_id": WORKTREE})).await;
    assert_eq!(merge["result"]["merged"], true, "{merge}");
    let push = fixture
        .push(json!({"worktree_id": WORKTREE, "target_branch": "published"}))
        .await;
    assert_eq!(push["result"]["target_branch"], "published", "{push}");
    assert_eq!(push["result"]["error"], Value::Null, "{push}");
    assert_eq!(
        git(&remote, &["rev-parse", "refs/heads/published"])?,
        git(&fixture.worktree, &["rev-parse", "HEAD"])?
    );
    for directory in [&target, &fixture.worktree, &remote] {
        assert!(!directory.join("hook-ran").exists(), "{directory:?}");
    }
    Ok(())
}

/// An explicit target branch and `force_with_lease` reach Git as Python sends them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn push_to_a_named_target_with_lease() -> Result<()> {
    let fixture = Fixture::open(Base::WorktreeAhead).await?;
    let id = WORKTREE.to_string();
    let answer = fixture
        .push(json!({
            "worktree_id": id,
            "target_branch": "published",
            "force_with_lease": true,
        }))
        .await;
    let result = &answer["result"];
    assert_eq!(result.get("success"), None, "{answer}");
    assert_eq!(result["target_branch"], "published", "{answer}");
    assert_eq!(result["force_with_lease"], true, "{answer}");
    assert_eq!(result["error"], Value::Null, "{answer}");
    let head = git(&fixture.worktree, &["rev-parse", "HEAD"])?;
    let published = git(
        &fixture.root.join("remote.git"),
        &["rev-parse", "refs/heads/published"],
    )?;
    assert_eq!(published.trim(), head.trim());
    Ok(())
}

/// Remote and branch text Git would read as an option, a transport, a refspec or a forced
/// update is refused before any Git runs, with one fixed answer that does not echo it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn push_refuses_hostile_remote_and_branch_names() -> Result<()> {
    let fixture = Fixture::open(Base::WorktreeAhead).await?;
    let id = WORKTREE.to_string();
    let bare = fixture.root.join("remote.git");
    let refs_before = git(&bare, &["for-each-ref"])?;
    for (key, hostile) in [
        ("remote", "--receive-pack=touch injected"),
        ("remote", "ext::sh -c touch% injected"),
        ("remote", "origin\n"),
        ("branch", "-x"),
        ("branch", "+existing-worktree"),
        ("branch", "existing-worktree:refs/heads/main"),
        ("target_branch", "+main"),
        ("target_branch", "refs/heads/main:x"),
        ("target_branch", "main\u{7}"),
    ] {
        let mut arguments = json!({"worktree_id": id});
        arguments[key] = json!(hostile);
        assert_eq!(
            fixture.push(arguments).await,
            failure(PUSH_REFUSAL),
            "{key} {hostile:?}"
        );
    }
    assert_eq!(git(&bare, &["for-each-ref"])?, refs_before);
    for directory in [
        fixture.root.clone(),
        fixture.checkout(),
        fixture.worktree.clone(),
    ] {
        assert!(!directory.join("injected").exists(), "no command ran");
    }
    Ok(())
}

/// A configured remote whose URL names a command transport is not run: push allows only the
/// file, ssh and https transports.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn push_runs_only_allowed_transports() -> Result<()> {
    let fixture = Fixture::open(Base::WorktreeAhead).await?;
    git(
        &fixture.checkout(),
        &["config", "protocol.ext.allow", "always"],
    )?;
    git(
        &fixture.checkout(),
        &["remote", "add", "smuggled", "ext::sh -c touch% injected"],
    )?;
    let answer = fixture
        .push(json!({"worktree_id": WORKTREE.to_string(), "remote": "smuggled"}))
        .await;
    assert_eq!(answer["result"]["success"], false, "{answer}");
    assert_eq!(answer["result"]["remote"], "smuggled", "{answer}");
    for directory in [
        fixture.root.clone(),
        fixture.checkout(),
        fixture.worktree.clone(),
    ] {
        assert!(!directory.join("injected").exists(), "no command ran");
    }
    Ok(())
}
