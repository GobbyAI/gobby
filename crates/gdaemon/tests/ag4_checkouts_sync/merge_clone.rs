use super::{Base, CLONE, Fixture, api_key, clone_status, git};
use anyhow::{Context, Result};
use gobby_agents::checkout_merge_test::{self, Effect, Observer};
use serde_json::{Value, json};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinHandle;
use tokio_postgres::NoTls;

use crate::ag4_checkouts_fence::{arm, rebind, rotate};

const UNKNOWN: &str =
    include_str!("../../../../tests/contracts/v3/worktrees_clone_merge_unknown.json");

async fn call(fixture: &Fixture, arguments: &Value) -> Value {
    fixture
        .mcp(&api_key(), "gobby-clones", "merge_clone", arguments)
        .await["result"]
        .clone()
}

async fn merge(fixture: &Fixture) -> Value {
    call(fixture, &json!({ "clone_id": CLONE })).await
}

fn commit_file(repo: &Path, path: &str, contents: &str) -> Result<String> {
    std::fs::write(repo.join(path), contents)?;
    git(repo, &["add", "--", path])?;
    git(repo, &["commit", "-m", "Synthetic clone merge change"])?;
    git(repo, &["rev-parse", "HEAD"])
}

fn assert_no_temporary_refs(target: &Path) -> Result<()> {
    assert_eq!(
        git(target, &["for-each-ref", "refs/heads/clone-merge/"])?,
        ""
    );
    Ok(())
}

#[tokio::test]
async fn recorded_unknown_clone_changes_neither_git_nor_rows() -> Result<()> {
    let fixture = Fixture::open(Base::Unchanged).await?;
    let recording: Value = serde_json::from_str(UNKNOWN)?;
    let before = fixture.git_state()?;
    let rows = fixture.rows().await?;
    let reply = call(&fixture, &recording["invocation"]["arguments"]).await;
    assert_eq!(reply, recording["response"], "{reply}");
    assert_eq!(fixture.git_state()?, before);
    assert_eq!(fixture.rows().await?, rows);
    Ok(())
}

#[tokio::test]
async fn lands_the_local_clone_tip_and_restores_gobby_stash_by_oid() -> Result<()> {
    let fixture = Fixture::open(Base::Unchanged).await?;
    let target = fixture.root.join("checkout");
    let source_head = commit_file(&fixture.clone, "from-clone.txt", "local clone tip\n")?;
    std::fs::create_dir(target.join(".gobby"))?;
    let target_head = commit_file(&target, ".gobby/synthetic-sync.txt", "clean sync\n")?;
    let metadata = target.join(".gobby/synthetic-sync.txt");
    std::fs::write(&metadata, "earlier stash\n")?;
    git(&target, &["stash", "push", "-m", "earlier fixture stash"])?;
    let earlier = git(&target, &["rev-parse", "refs/stash"])?;
    std::fs::write(&metadata, "dirty sync\n")?;

    let reply = merge(&fixture).await;
    assert_eq!(reply["success"], true, "{reply}");
    assert_eq!(reply["landing"], "merge", "{reply}");
    assert_eq!(reply["merge_sha"], git(&target, &["rev-parse", "HEAD"])?);
    assert_eq!(git(&target, &["rev-parse", "HEAD^1"])?, target_head);
    assert_eq!(git(&target, &["rev-parse", "HEAD^2"])?, source_head);
    assert_eq!(std::fs::read_to_string(metadata)?, "dirty sync\n");
    let stash = reply["stash_sha"].as_str().context("retained stash OID")?;
    assert_ne!(stash, earlier);
    assert_eq!(
        git(&target, &["stash", "list", "--format=%H"])?,
        format!("{stash}\n{earlier}")
    );
    assert_no_temporary_refs(&target)?;
    assert_eq!(clone_status(&fixture).await?, "merged");
    let cleanup = reply["cleanup_after"]
        .as_str()
        .context("cleanup timestamp")?;
    let recorded: bool = fixture.pool.get().await?.query_one(
        "SELECT cleanup_after = $2::text::timestamptz AND last_sync_at IS NOT NULL \
         AND cleanup_after BETWEEN now() + interval '6 days 23 hours' AND now() + interval '7 days 1 hour' \
         FROM clones WHERE id = $1",
        &[&CLONE, &cleanup],
    ).await?.get(0);
    assert!(recorded, "{reply}");
    Ok(())
}

#[tokio::test]
async fn staged_target_keeps_index_entries_when_clone_lands() -> Result<()> {
    let fixture = Fixture::open(Base::Unchanged).await?;
    let target = fixture.root.join("checkout");
    let source_head = commit_file(&fixture.clone, "from-clone.txt", "local clone tip\n")?;
    let target_head = commit_file(&target, "target-only.txt", "target tip\n")?;
    std::fs::create_dir(target.join(".gobby"))?;
    std::fs::write(target.join(".gobby/staged.txt"), "staged\n")?;
    git(&target, &["add", "--", ".gobby/staged.txt"])?;
    let staged = git(&target, &["ls-files", "--stage", "--", ".gobby/staged.txt"])?;

    let reply = merge(&fixture).await;
    assert_eq!(reply["success"], true, "{reply}");
    assert_eq!(reply["landing"], "fast-forward", "{reply}");
    assert_eq!(git(&target, &["rev-parse", "HEAD^1"])?, source_head);
    assert_eq!(git(&target, &["rev-parse", "HEAD^2"])?, target_head);
    assert_eq!(
        git(&target, &["ls-files", "--stage", "--", ".gobby/staged.txt"])?,
        staged
    );
    assert_eq!(
        std::fs::read_to_string(target.join("target-only.txt"))?,
        "target tip\n"
    );
    assert_no_temporary_refs(&target)?;
    assert_eq!(clone_status(&fixture).await?, "merged");
    Ok(())
}

#[tokio::test]
async fn conflicting_clone_landing_aborts_and_removes_its_temporary_ref() -> Result<()> {
    let fixture = Fixture::open(Base::Unchanged).await?;
    let target = fixture.root.join("checkout");
    commit_file(&fixture.clone, "tracked.txt", "clone edit\n")?;
    let target_head = commit_file(&target, "tracked.txt", "target edit\n")?;
    let index = git(&target, &["ls-files", "--stage"])?;

    let reply = merge(&fixture).await;
    assert_eq!(reply["success"], false, "{reply}");
    assert_eq!(reply["has_conflicts"], true, "{reply}");
    assert_eq!(reply["conflicted_files"], json!(["tracked.txt"]));
    assert_eq!(git(&target, &["rev-parse", "HEAD"])?, target_head);
    assert_eq!(git(&target, &["ls-files", "--stage"])?, index);
    assert_eq!(
        std::fs::read_to_string(target.join("tracked.txt"))?,
        "target edit\n"
    );
    assert!(!target.join(".git/MERGE_HEAD").exists());
    assert_no_temporary_refs(&target)?;
    assert_eq!(clone_status(&fixture).await?, "active");
    Ok(())
}

#[tokio::test]
async fn clone_repository_filter_configuration_is_refused_before_landing() -> Result<()> {
    let fixture = Fixture::open(Base::Unchanged).await?;
    let target = fixture.root.join("checkout");
    commit_file(&fixture.clone, "from-clone.txt", "local clone tip\n")?;
    git(
        &fixture.clone,
        &["config", "filter.synthetic.required", "true"],
    )?;
    let before = fixture.git_state()?;
    let rows = fixture.rows().await?;

    let reply = merge(&fixture).await;
    assert_eq!(reply["success"], false, "{reply}");
    assert_eq!(
        reply["error"], "Git configuration or attribute refused: filter.required",
        "{reply}"
    );
    assert_eq!(fixture.git_state()?, before);
    assert_eq!(fixture.rows().await?, rows);
    assert_no_temporary_refs(&target)?;
    Ok(())
}

#[tokio::test]
async fn clone_configuration_and_hooks_cannot_start_a_program() -> Result<()> {
    for key in [
        "core.fsmonitor",
        "uploadpack.packObjectsHook",
        "include.path",
    ] {
        let fixture = Fixture::open(Base::Unchanged).await?;
        let target = fixture.root.join("checkout");
        let head = git(&target, &["rev-parse", "HEAD"])?;
        commit_file(&fixture.clone, "from-clone.txt", "local clone tip\n")?;
        let marker = fixture.root.join("unexpected-program");
        let program = fixture.root.join("mark.sh");
        std::fs::write(
            &program,
            format!("#!/bin/sh\ntouch '{}'\n", marker.display()),
        )?;
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700))?;
        let hook = fixture.clone.join(".git/hooks/post-merge");
        std::fs::copy(&program, hook)?;
        let indirect = fixture.root.join("include.gitconfig");
        std::fs::write(
            &indirect,
            format!("[core]\n\tfsmonitor = {}\n", program.display()),
        )?;
        let value = if key == "include.path" {
            &indirect
        } else {
            &program
        };
        git(
            &fixture.clone,
            &["config", key, value.to_str().context("fixture path")?],
        )?;

        let reply = merge(&fixture).await;
        assert_eq!(reply["success"], false, "{key}: {reply}");
        assert_eq!(
            reply["error"],
            format!(
                "Git configuration or attribute refused: {}",
                key.to_ascii_lowercase()
            ),
            "{reply}"
        );
        assert!(!marker.exists(), "repository program ran for {key}");
        assert_eq!(git(&target, &["rev-parse", "HEAD"])?, head);
        assert!(!target.join(".git/FETCH_HEAD").exists());
        assert_no_temporary_refs(&target)?;
    }
    Ok(())
}

#[tokio::test]
async fn redirected_clone_or_git_directory_is_refused_before_fetch() -> Result<()> {
    for kind in ["clone symlink", "git symlink", "gitfile"] {
        let fixture = Fixture::open(Base::Unchanged).await?;
        let target = fixture.root.join("checkout");
        let head = git(&target, &["rev-parse", "HEAD"])?;
        let rows = fixture.rows().await?;
        let moved = fixture.root.join("moved-clone-data");
        if kind == "clone symlink" {
            std::fs::rename(&fixture.clone, &moved)?;
            symlink(&moved, &fixture.clone)?;
        } else {
            let git_dir = fixture.clone.join(".git");
            std::fs::rename(&git_dir, &moved)?;
            if kind == "git symlink" {
                symlink(&moved, git_dir)?;
            } else {
                std::fs::write(git_dir, format!("gitdir: {}\n", moved.display()))?;
            }
        }

        let reply = merge(&fixture).await;
        assert_eq!(reply["success"], false, "{kind}: {reply}");
        assert_eq!(
            reply["error"], "Checkout failed Git safety verification",
            "{reply}"
        );
        assert_eq!(git(&target, &["rev-parse", "HEAD"])?, head);
        assert_eq!(fixture.rows().await?, rows);
        assert!(!target.join(".git/FETCH_HEAD").exists());
        assert_no_temporary_refs(&target)?;
    }
    Ok(())
}

#[tokio::test]
async fn a_failed_merge_preserves_existing_direct_and_symbolic_temporary_refs() -> Result<()> {
    let temp_ref = "refs/heads/clone-merge/existing-clone";
    for symbolic in [false, true] {
        let fixture = Fixture::open(Base::Unchanged).await?;
        let target = fixture.root.join("checkout");
        let base = git(&target, &["rev-parse", "HEAD"])?;
        commit_file(&fixture.clone, "tracked.txt", "clone edit\n")?;
        let target_head = commit_file(&target, "tracked.txt", "target edit\n")?;
        if symbolic {
            git(&target, &["symbolic-ref", temp_ref, "refs/heads/main"])?;
        } else {
            git(&target, &["update-ref", temp_ref, &base])?;
        }

        let reply = merge(&fixture).await;
        assert_eq!(reply["success"], false, "{reply}");
        assert_eq!(git(&target, &["rev-parse", "HEAD"])?, target_head);
        assert_eq!(clone_status(&fixture).await?, "active");
        if symbolic {
            assert_eq!(
                git(&target, &["symbolic-ref", temp_ref])?,
                "refs/heads/main"
            );
        } else {
            assert_eq!(git(&target, &["rev-parse", temp_ref])?, base);
        }
        assert_eq!(temporary_ref(&target)?, temp_ref);
    }
    Ok(())
}

#[tokio::test]
async fn incoming_clone_attributes_and_symlinks_are_refused() -> Result<()> {
    for attributes in [true, false] {
        let fixture = Fixture::open(Base::Unchanged).await?;
        let target = fixture.root.join("checkout");
        let head = git(&target, &["rev-parse", "HEAD"])?;
        if attributes {
            commit_file(&fixture.clone, ".gitattributes", "tracked.txt merge=ours\n")?;
        } else {
            symlink("tracked.txt", fixture.clone.join("incoming-link"))?;
            git(&fixture.clone, &["add", "--", "incoming-link"])?;
            git(&fixture.clone, &["commit", "-m", "Add synthetic symlink"])?;
        }

        let reply = merge(&fixture).await;
        let error = reply["error"].as_str().unwrap_or_default();
        let expected = if attributes {
            "Git configuration or attribute refused:"
        } else {
            "Merge would change a symbolic link: incoming-link"
        };
        assert_eq!(reply["success"], false, "{reply}");
        assert!(error.starts_with(expected), "{reply}");
        assert_eq!(git(&target, &["rev-parse", "HEAD"])?, head);
        assert_no_temporary_refs(&target)?;
        assert_eq!(clone_status(&fixture).await?, "active");
    }
    Ok(())
}

#[tokio::test]
async fn deleting_syncing_and_detached_clone_rows_are_refused_without_changes() -> Result<()> {
    for status in ["deleting", "syncing", "active"] {
        let fixture = Fixture::open(Base::Unchanged).await?;
        if status == "active" {
            fixture
                .pool
                .get()
                .await?
                .execute(
                    "UPDATE clones SET branch_name = NULL WHERE id = $1",
                    &[&CLONE],
                )
                .await?;
        } else {
            super::set_clone_status(&fixture, status).await?;
        }
        let before = fixture.git_state()?;
        let rows = fixture.rows().await?;

        let reply = merge(&fixture).await;
        assert_eq!(reply["success"], false, "{status}: {reply}");
        assert!(
            !reply["error"].as_str().unwrap_or_default().is_empty(),
            "{reply}"
        );
        assert_eq!(fixture.git_state()?, before);
        assert_eq!(fixture.rows().await?, rows);
    }
    Ok(())
}

fn start_admitted(fixture: &Arc<Fixture>) -> JoinHandle<Value> {
    let capture = fixture.pool.capture_fence();
    let fixture = Arc::clone(fixture);
    tokio::spawn(capture.scope(async move { merge(&fixture).await }))
}

async fn wait_for_boundary<T>(
    operation: &JoinHandle<Value>,
    mut probe: impl AsyncFnMut() -> Result<Option<T>>,
) -> Result<T> {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let Some(value) = probe().await? {
                return Ok(value);
            }
            anyhow::ensure!(!operation.is_finished(), "merge ended before the boundary");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .context("waiting for clone merge boundary")?
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn superseded_capture_refuses_before_fetch_writes() -> Result<()> {
    let fixture = Arc::new(Fixture::open(Base::Unchanged).await?);
    let target = fixture.root.join("checkout");
    commit_file(&fixture.clone, "from-clone.txt", "local clone tip\n")?;
    let before = fixture.git_state()?;
    let rows = fixture.rows().await?;
    let index = std::fs::read(target.join(".git/index"))?;
    let owner = arm(&fixture._database, &fixture.pool).await?;
    let owner_pid: i32 = owner
        .query_one("SELECT pg_backend_pid()", &[])
        .await?
        .get(0);
    let (observer, connection) = tokio_postgres::connect(fixture._database.url(), NoTls).await?;
    tokio::spawn(connection);
    owner
        .batch_execute("BEGIN; LOCK TABLE deployment_runtime IN ACCESS EXCLUSIVE MODE")
        .await?;
    let operation = start_admitted(&fixture);
    let reached = wait_for_boundary(&operation, async || {
        let waiting: bool = observer
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE datname = current_database() \
                 AND application_name = 'gobby-gdaemon-ag4-sync-fixture' \
                 AND wait_event_type = 'Lock' AND query LIKE '%deployment_runtime%' \
                 AND $1 = ANY(pg_blocking_pids(pid)))",
                &[&owner_pid],
            )
            .await?
            .get(0);
        Ok(waiting.then_some(()))
    })
    .await;
    if reached.is_ok() {
        rotate(&owner).await?;
        fixture.pool.revoke_fence();
    }
    owner.batch_execute("COMMIT").await?;
    let reply = operation.await?;
    reached.with_context(|| format!("merge response: {reply}"))?;
    assert_eq!(reply["isError"], true, "{reply}");
    assert_eq!(fixture.git_state()?, before);
    assert_eq!(std::fs::read(target.join(".git/index"))?, index);
    assert_eq!(fixture.rows().await?, rows);
    assert_no_temporary_refs(&target)?;
    assert!(!target.join(".git/FETCH_HEAD").exists());
    Ok(())
}

async fn change_while_settlement_waits(replace_row: bool) -> Result<()> {
    let fixture = Arc::new(Fixture::open(Base::Unchanged).await?);
    let target = fixture.root.join("checkout");
    commit_file(&fixture.clone, "from-clone.txt", "local clone tip\n")?;
    let target_ref = target.join(".git/refs/heads/main");
    let before = std::fs::read_to_string(&target_ref)?;
    let owner = arm(&fixture._database, &fixture.pool).await?;
    owner.batch_execute("BEGIN").await?;
    owner
        .query_one("SELECT id FROM clones WHERE id = $1 FOR UPDATE", &[&CLONE])
        .await?;
    let operation = start_admitted(&fixture);
    let moved = wait_for_boundary(&operation, async || {
        let current = std::fs::read_to_string(&target_ref)?;
        Ok((current != before).then_some(current))
    })
    .await;
    if replace_row && moved.is_ok() {
        owner
            .execute(
                "UPDATE clones SET updated_at = now() WHERE id = $1",
                &[&CLONE],
            )
            .await?;
    } else {
        fixture.pool.revoke_fence();
    }
    owner.batch_execute("COMMIT").await?;
    let reply = operation.await?;
    let landed = moved.with_context(|| format!("merge response: {reply}"))?;
    let landed = landed.trim();
    assert_eq!(reply["merge_sha"], landed, "{reply}");
    if replace_row {
        assert_eq!(reply["error_code"], "merge_unsettled", "{reply}");
        assert_eq!(clone_status(&fixture).await?, "active");
        rebind(&owner, &fixture.pool).await?;
        let retry = merge(&fixture).await;
        assert_eq!(retry["success"], true, "{retry}");
        assert_eq!(retry["merge_sha"], landed, "{retry}");
    } else {
        assert_eq!(reply["success"], true, "{reply}");
    }
    assert_eq!(git(&target, &["rev-parse", "HEAD"])?, landed);
    assert_eq!(clone_status(&fixture).await?, "merged");
    assert_no_temporary_refs(&target)?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn revoked_binding_preserves_admitted_epoch_through_settlement() -> Result<()> {
    change_while_settlement_waits(false).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replaced_row_reports_landed_oid_and_retry_does_not_commit_again() -> Result<()> {
    change_while_settlement_waits(true).await
}

fn observe_effect(fixture: &Arc<Fixture>, effect: Effect) -> (JoinHandle<Value>, Observer) {
    let (gate, observer) = checkout_merge_test::arm(effect);
    let capture = fixture.pool.capture_fence();
    let fixture = Arc::clone(fixture);
    let operation = tokio::spawn(capture.scope(gate.scope(async move { merge(&fixture).await })));
    (operation, observer)
}

async fn observed(
    operation: &mut JoinHandle<Value>,
    observer: &mut Observer,
    expected: Effect,
) -> Result<()> {
    let actual = tokio::select! {
        biased;
        reply = operation => anyhow::bail!("merge answered before {expected:?}: {}", reply?),
        result = &mut observer.reached => result.context("observe clone merge effect")?,
        _ = tokio::time::sleep(Duration::from_secs(15)) => anyhow::bail!("timed out before {expected:?}"),
    };
    assert_eq!(actual, expected);
    Ok(())
}

fn temporary_ref(target: &Path) -> Result<String> {
    let reference = git(
        target,
        &[
            "for-each-ref",
            "--format=%(refname)",
            "refs/heads/clone-merge/",
        ],
    )?;
    anyhow::ensure!(reference.lines().count() == 1, "expected one temporary ref");
    Ok(reference)
}

async fn lease_at_effect(effect: Effect, supersede: bool) -> Result<()> {
    let fixture = Arc::new(Fixture::open(Base::Unchanged).await?);
    let target = fixture.root.join("checkout");
    let source = commit_file(&fixture.clone, "from-clone.txt", "local clone tip\n")?;
    let before = git(&target, &["rev-parse", "HEAD"])?;
    let rows = fixture.rows().await?;
    let owner = arm(&fixture._database, &fixture.pool).await?;
    let (mut operation, mut observer) = observe_effect(&fixture, effect);
    observed(&mut operation, &mut observer, effect).await?;
    let at_boundary = git(&target, &["rev-parse", "HEAD"])?;
    let landed = matches!(effect, Effect::DeleteTemporaryRef | Effect::Settle);
    if landed {
        assert_ne!(at_boundary, before);
        assert_eq!(git(&target, &["rev-parse", "HEAD^2"])?, source);
    } else {
        assert_eq!(at_boundary, before);
        assert!(!target.join("from-clone.txt").exists());
    }
    assert_eq!(fixture.rows().await?, rows);
    assert!(!target.join(".git/FETCH_HEAD").exists());
    let temporary = if matches!(effect, Effect::Merge | Effect::DeleteTemporaryRef) {
        let reference = temporary_ref(&target)?;
        assert_eq!(git(&target, &["rev-parse", &reference])?, source);
        Some(reference)
    } else {
        assert_no_temporary_refs(&target)?;
        None
    };

    fixture.pool.revoke_fence();
    if supersede {
        rebind(&owner, &fixture.pool).await?;
    }
    observer.release.send(()).expect("release observed effect");
    let reply = operation.await?;

    if supersede {
        let after = git(&target, &["rev-parse", "HEAD"])?;
        assert_eq!(after, at_boundary, "{effect:?}: {reply}");
        assert_eq!(fixture.rows().await?, rows);
        if let Some(reference) = temporary {
            assert_eq!(git(&target, &["rev-parse", &reference])?, source);
        } else {
            assert_no_temporary_refs(&target)?;
        }
        if landed {
            assert_eq!(
                reply["error_code"], "merge_unsettled",
                "{effect:?}: {reply}"
            );
            assert_eq!(reply["merge_sha"], at_boundary, "{effect:?}: {reply}");
        } else {
            assert_ne!(reply["success"], true, "{effect:?}: {reply}");
        }
        let retry = merge(&fixture).await;
        assert_eq!(retry["success"], true, "retry after {effect:?}: {retry}");
        if landed {
            assert_eq!(
                retry["merge_sha"], at_boundary,
                "retry after {effect:?}: {retry}"
            );
            assert_eq!(git(&target, &["rev-parse", "HEAD"])?, at_boundary);
        }
    } else {
        assert_eq!(reply["success"], true, "{effect:?}: {reply}");
        assert_eq!(reply["merge_sha"], git(&target, &["rev-parse", "HEAD"])?);
    }
    assert_eq!(clone_status(&fixture).await?, "merged");
    assert_no_temporary_refs(&target)?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn revoked_binding_keeps_admitted_fetch() -> Result<()> {
    lease_at_effect(Effect::Fetch, false).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn revoked_binding_keeps_admitted_merge() -> Result<()> {
    lease_at_effect(Effect::Merge, false).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn revoked_binding_keeps_admitted_temporary_ref_cleanup() -> Result<()> {
    lease_at_effect(Effect::DeleteTemporaryRef, false).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn revoked_binding_keeps_admitted_row_publication() -> Result<()> {
    lease_at_effect(Effect::Settle, false).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rotated_epoch_refuses_fetch() -> Result<()> {
    lease_at_effect(Effect::Fetch, true).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rotated_epoch_refuses_merge_and_retry_uses_the_fetched_oid() -> Result<()> {
    lease_at_effect(Effect::Merge, true).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rotated_epoch_refuses_temporary_ref_cleanup_after_landing() -> Result<()> {
    lease_at_effect(Effect::DeleteTemporaryRef, true).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rotated_epoch_refuses_row_publication_and_retry_does_not_commit_again() -> Result<()> {
    lease_at_effect(Effect::Settle, true).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cleanup_preserves_a_temporary_ref_replaced_after_landing() -> Result<()> {
    let fixture = Arc::new(Fixture::open(Base::Unchanged).await?);
    let target = fixture.root.join("checkout");
    let base = git(&target, &["rev-parse", "HEAD"])?;
    let source = commit_file(&fixture.clone, "from-clone.txt", "local clone tip\n")?;
    let rows = fixture.rows().await?;
    let (mut operation, mut observer) = observe_effect(&fixture, Effect::DeleteTemporaryRef);
    observed(&mut operation, &mut observer, Effect::DeleteTemporaryRef).await?;
    let reference = temporary_ref(&target)?;
    let landed = git(&target, &["rev-parse", "HEAD"])?;
    assert_eq!(git(&target, &["rev-parse", "HEAD^2"])?, source);
    assert_eq!(git(&target, &["rev-parse", &reference])?, source);
    assert_eq!(fixture.rows().await?, rows);
    git(
        &target,
        &["update-ref", "--no-deref", &reference, &base, &source],
    )?;
    observer
        .release
        .send(())
        .expect("release temporary ref cleanup");

    let reply = operation.await?;
    assert_eq!(reply["error_code"], "merge_unsettled", "{reply}");
    assert_eq!(reply["merge_sha"], landed, "{reply}");
    assert_eq!(git(&target, &["rev-parse", "HEAD"])?, landed);
    assert_eq!(git(&target, &["rev-parse", &reference])?, base);
    assert_eq!(fixture.rows().await?, rows);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_clone_delete_cannot_change_a_checkout_owned_by_merge() -> Result<()> {
    let fixture = Arc::new(Fixture::open(Base::Unchanged).await?);
    commit_file(&fixture.clone, "from-clone.txt", "local clone tip\n")?;
    let before = fixture.git_state()?;
    let rows = fixture.rows().await?;
    let (mut operation, mut observer) = observe_effect(&fixture, Effect::Fetch);
    observed(&mut operation, &mut observer, Effect::Fetch).await?;
    let mut deletion = tokio::spawn({
        let fixture = Arc::clone(&fixture);
        async move {
            fixture
                .mcp(
                    &api_key(),
                    "gobby-clones",
                    "delete_clone",
                    &json!({ "clone_id": CLONE }),
                )
                .await
        }
    });
    let deletion_waited =
        match tokio::time::timeout(Duration::from_millis(200), &mut deletion).await {
            Ok(reply) => {
                let reply = reply?;
                assert_ne!(reply["result"]["success"], true, "{reply}");
                false
            }
            Err(_) => true,
        };
    assert_eq!(fixture.git_state()?, before);
    assert_eq!(fixture.rows().await?, rows);
    observer.release.send(()).expect("release clone fetch");
    let merged = operation.await?;
    assert_eq!(merged["success"], true, "{merged}");
    if deletion_waited {
        tokio::time::timeout(Duration::from_secs(15), deletion).await??;
    }
    Ok(())
}
