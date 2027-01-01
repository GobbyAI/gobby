use super::{
    Base, CLONE, Fixture, MACHINE, PROJECT, WORKTREE, api_key, clone_status, git as fixture_git,
};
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

fn git(directory: &Path, arguments: &[&str]) -> Result<String> {
    Ok(fixture_git(directory, arguments)?
        .trim_end_matches('\n')
        .to_owned())
}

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

fn executable_marker(path: &Path, marker: &Path) -> Result<()> {
    std::fs::write(path, format!("#!/bin/sh\ntouch '{}'\n", marker.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    Ok(())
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
    let target_marker = fixture.root.join("unexpected-target-hook");
    for hook in ["reference-transaction", "post-merge", "pre-merge-commit"] {
        executable_marker(&target.join(".git/hooks").join(hook), &target_marker)?;
    }

    let reply = merge(&fixture).await;
    assert_eq!(reply["success"], true, "{reply}");
    assert_eq!(reply["landing"], "merge", "{reply}");
    assert!(
        !target_marker.exists(),
        "target hook ran during guarded merge"
    );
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
        executable_marker(&program, &marker)?;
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
async fn exact_temporary_ref_without_operation_ownership_is_preserved_and_refused() -> Result<()> {
    for existing in ["other OID", "same OID", "symbolic"] {
        let fixture = Fixture::open(Base::Unchanged).await?;
        let target = fixture.root.join("checkout");
        let base = git(&target, &["rev-parse", "HEAD"])?;
        let source = commit_file(&fixture.clone, "from-clone.txt", "clone edit\n")?;
        let temp_ref = format!("refs/heads/clone-merge/{CLONE}/{source}");
        let target_head = commit_file(&target, "tracked.txt", "target edit\n")?;
        let preexisting = if existing == "same OID" {
            git(
                &target,
                &[
                    "fetch",
                    "--no-write-fetch-head",
                    fixture.clone.to_str().context("fixture clone path")?,
                    "refs/heads/existing-clone",
                ],
            )?;
            &source
        } else {
            &base
        };
        if existing == "symbolic" {
            git(&target, &["symbolic-ref", &temp_ref, "refs/heads/main"])?;
        } else {
            git(&target, &["update-ref", &temp_ref, preexisting])?;
        };
        let rows = fixture.rows().await?;

        let reply = merge(&fixture).await;
        assert_eq!(reply["success"], false, "{existing}: {reply}");
        assert_eq!(git(&target, &["rev-parse", "HEAD"])?, target_head);
        assert_eq!(fixture.rows().await?, rows);
        if existing == "symbolic" {
            assert_eq!(
                git(&target, &["symbolic-ref", &temp_ref])?,
                "refs/heads/main"
            );
        } else {
            assert_eq!(git(&target, &["rev-parse", &temp_ref])?, *preexisting);
        }
        assert_eq!(temporary_ref(&target)?, temp_ref);
    }
    Ok(())
}

#[tokio::test]
async fn incoming_clone_symlinks_are_refused() -> Result<()> {
    let fixture = Fixture::open(Base::Unchanged).await?;
    let target = fixture.root.join("checkout");
    let head = git(&target, &["rev-parse", "HEAD"])?;
    symlink("tracked.txt", fixture.clone.join("incoming-link"))?;
    git(&fixture.clone, &["add", "--", "incoming-link"])?;
    git(&fixture.clone, &["commit", "-m", "Add synthetic symlink"])?;

    let reply = merge(&fixture).await;
    assert_eq!(reply["success"], false, "{reply}");
    assert_eq!(
        reply["error"],
        "Merge would change a symbolic link: incoming-link"
    );
    assert_eq!(git(&target, &["rev-parse", "HEAD"])?, head);
    assert_no_temporary_refs(&target)?;
    assert_eq!(clone_status(&fixture).await?, "active");
    Ok(())
}

#[tokio::test]
async fn clone_merge_ignores_an_unconfigured_merge_driver() -> Result<()> {
    let fixture = Fixture::open(Base::Unchanged).await?;
    let target = fixture.root.join("checkout");
    commit_file(
        &fixture.clone,
        ".gitattributes",
        "tracked.txt merge=fixture-unused\n",
    )?;
    commit_file(&fixture.clone, "tracked.txt", "from clone\n")?;
    let head = commit_file(&target, "tracked.txt", "from target\n")?;
    let index = git(&target, &["ls-files", "--stage"])?;
    let refs = git(&target, &["for-each-ref", "refs/heads/"])?;
    let target_bytes = std::fs::read(target.join("tracked.txt"))?;
    let target_blob = git(&target, &["rev-parse", "HEAD:tracked.txt"])?;
    let rows = fixture.rows().await?;
    let lease_sql =
        "SELECT jsonb_agg(to_jsonb(l) ORDER BY deployment_token) FROM deployment_runtime l";
    let lease: Option<Value> = fixture
        .pool
        .get()
        .await?
        .query_one(lease_sql, &[])
        .await?
        .try_get(0)?;

    assert!(python_clone_merge(&fixture, &target)?.is_err());
    let paths = git(&target, &["diff", "--name-only", "--diff-filter=U"])?;
    assert_eq!(paths, "tracked.txt");
    git(&target, &["merge", "--abort"])?;
    git(&target, &["branch", "-D", "clone-merge/existing-clone"])?;

    let reply = merge(&fixture).await;
    assert_eq!(reply["success"], false, "{reply}");
    assert_eq!(reply["has_conflicts"], true, "{reply}");
    assert_eq!(reply["conflicted_files"], json!([paths]));
    assert_eq!(reply["step"], "merge", "{reply}");
    assert_eq!(reply["error"], "Merge conflict in 1 files", "{reply}");
    assert_eq!(
        reply["message"], "Merge conflicts detected in 1 files. Use gobby-merge tools to resolve.",
        "{reply}"
    );
    assert_eq!(git(&target, &["rev-parse", "HEAD"])?, head);
    assert_eq!(
        git(&target, &["rev-parse", "HEAD:tracked.txt"])?,
        target_blob
    );
    assert_eq!(git(&target, &["ls-files", "--stage"])?, index);
    assert_eq!(git(&target, &["for-each-ref", "refs/heads/"])?, refs);
    assert_eq!(std::fs::read(target.join("tracked.txt"))?, target_bytes);
    assert!(!target.join(".git/MERGE_HEAD").exists());
    assert_no_temporary_refs(&target)?;
    assert_eq!(fixture.rows().await?, rows);
    assert_eq!(
        fixture
            .pool
            .get()
            .await?
            .query_one(lease_sql, &[])
            .await?
            .try_get::<_, Option<Value>>(0)?,
        lease
    );
    Ok(())
}

#[tokio::test]
async fn clone_merge_ignores_an_unconfigured_filter() -> Result<()> {
    let fixture = Fixture::open(Base::Unchanged).await?;
    commit_file(
        &fixture.clone,
        ".gitattributes",
        "tracked.txt filter=fixture-unused\n",
    )?;
    commit_file(&fixture.clone, "tracked.txt", "from clone\n")?;
    assert_python_clone_landing(&fixture, &["tracked.txt"]).await
}

// The clean-target Git path from _clones_operations.py and clones/merge.py.
fn python_clone_merge(fixture: &Fixture, target: &Path) -> Result<Result<String>> {
    git(
        target,
        &[
            "fetch",
            fixture.clone.to_str().context("fixture clone path")?,
            "refs/heads/existing-clone:refs/heads/clone-merge/existing-clone",
        ],
    )?;
    git(target, &["fetch", "origin"])?;
    git(target, &["checkout", "main"])?;
    git(target, &["pull", "origin", "main"])?;
    Ok(git(
        target,
        &[
            "merge",
            "refs/heads/clone-merge/existing-clone",
            "--no-edit",
        ],
    ))
}

fn landed_file(target: &Path, name: &str) -> Result<(String, Vec<u8>)> {
    Ok((
        git(target, &["rev-parse", &format!("HEAD:{name}")])?,
        std::fs::read(target.join(name))?,
    ))
}

async fn assert_python_clone_landing(fixture: &Fixture, names: &[&str]) -> Result<()> {
    let target = fixture.root.join("checkout");
    let head = git(&target, &["rev-parse", "HEAD"])?;
    python_clone_merge(fixture, &target)??;
    let expected = names
        .iter()
        .map(|name| landed_file(&target, name))
        .collect::<Result<Vec<_>>>()?;
    git(&target, &["branch", "-D", "clone-merge/existing-clone"])?;
    git(&target, &["reset", "--hard", &head])?;

    let reply = merge(fixture).await;
    assert_eq!(reply["success"], true, "{reply}");
    assert_eq!(
        reply["message"],
        "Successfully merged existing-clone into main"
    );
    assert_eq!(reply["landing"], "merge");
    assert_eq!(reply["merge_sha"], git(&target, &["rev-parse", "HEAD"])?);
    for (name, expected) in names.iter().zip(expected) {
        assert_eq!(landed_file(&target, name)?, expected, "{name}");
    }
    assert_no_temporary_refs(&target)?;
    assert_eq!(clone_status(fixture).await?, "merged");
    Ok(())
}

#[tokio::test]
async fn clone_merge_materializes_working_tree_encoding() -> Result<()> {
    let fixture = Fixture::open(Base::Unchanged).await?;
    commit_file(
        &fixture.clone,
        ".gitattributes",
        "encoded.txt text working-tree-encoding=UTF-16\n",
    )?;
    let utf16_le = b"\xff\xfeC\0a\0f\0\xe9\0\n\0";
    std::fs::write(fixture.clone.join("encoded.txt"), utf16_le)?;
    git(&fixture.clone, &["add", "--", "encoded.txt"])?;
    git(&fixture.clone, &["commit", "-m", "Write UTF-16 fixture"])?;
    assert_eq!(git(&fixture.clone, &["show", "HEAD:encoded.txt"])?, "Café");
    assert_python_clone_landing(&fixture, &["encoded.txt"]).await
}

#[tokio::test]
async fn clone_merge_materializes_crlf_line_endings() -> Result<()> {
    let fixture = Fixture::open(Base::Unchanged).await?;
    commit_file(&fixture.clone, ".gitattributes", "line.txt text eol=crlf\n")?;
    commit_file(&fixture.clone, "line.txt", "one\ntwo\n")?;
    assert_python_clone_landing(&fixture, &["line.txt"]).await
}

#[tokio::test]
async fn clone_merge_applies_the_builtin_union_driver() -> Result<()> {
    let fixture = Fixture::open(Base::Unchanged).await?;
    let target = fixture.root.join("checkout");
    for (checkout, content) in [(&target, "target\n"), (&fixture.clone, "clone\n")] {
        commit_file(checkout, ".gitattributes", "tracked.txt merge=union\n")?;
        commit_file(checkout, "tracked.txt", content)?;
    }

    assert_python_clone_landing(&fixture, &["tracked.txt"]).await?;
    let content = std::fs::read_to_string(target.join("tracked.txt"))?;
    assert_eq!(content.lines().count(), 2, "{content:?}");
    assert!(content.lines().any(|line| line == "target"), "{content:?}");
    assert!(content.lines().any(|line| line == "clone"), "{content:?}");
    Ok(())
}

const ATTRIBUTE_PROBE: &str = "ag4_checkouts_sync::merge_clone::global_attribute_probe";
const ATTRIBUTE_MARKER: &str = "GOBBY_CLONE_ATTRIBUTE_MARKER";
const ATTRIBUTE_KIND: &str = "GOBBY_CLONE_ATTRIBUTE_KIND";

#[tokio::test]
async fn clone_merge_refuses_helpers_configured_only_in_a_global_include() -> Result<()> {
    let config = tempfile::tempdir()?;
    let global = config.path().join("gitconfig");
    let helpers = config.path().join("helpers");
    let marker = config.path().join("ran-helper");
    let marker_argument = marker
        .to_str()
        .context("marker path")?
        .replace('\'', "'\\''");
    let helper = format!("touch '{marker_argument}'");
    std::fs::write(&global, "[include]\n\tpath = helpers\n")?;
    for (kind, setting) in [
        ("filter", format!("[filter \"lfs\"]\n\tsmudge = {helper}\n")),
        ("merge", format!("[merge \"union\"]\n\tdriver = {helper}\n")),
    ] {
        std::fs::write(&helpers, setting)?;
        let output = tokio::process::Command::new(std::env::current_exe()?)
            .args(["--ignored", "--exact", ATTRIBUTE_PROBE])
            .env("GIT_CONFIG_GLOBAL", &global)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("GIT_CONFIG_COUNT")
            .env_remove("GIT_CONFIG_PARAMETERS")
            .env(ATTRIBUTE_MARKER, &marker)
            .env(ATTRIBUTE_KIND, kind)
            .output()
            .await?;
        let log = String::from_utf8(output.stdout)?;
        assert!(
            output.status.success() && log.contains("1 passed"),
            "{kind}: {log}"
        );
        assert!(!marker.exists(), "{kind} helper executed");
    }
    Ok(())
}

#[tokio::test]
#[ignore = "launched with a private global Git config by the parent test"]
async fn global_attribute_probe() -> Result<()> {
    let kind = std::env::var(ATTRIBUTE_KIND)?;
    let marker = std::env::var_os(ATTRIBUTE_MARKER).context("fixture marker")?;
    let fixture = Fixture::open(Base::Unchanged).await?;
    let target = fixture.root.join("checkout");
    let path = if kind == "filter" {
        std::fs::create_dir(fixture.clone.join("nested"))?;
        commit_file(
            &fixture.clone,
            "nested/.gitattributes",
            "data.txt filter=lfs\n",
        )?;
        commit_file(&fixture.clone, "nested/data.txt", "fixture payload\n")?;
        "nested/data.txt"
    } else {
        assert_eq!(kind, "merge");
        std::fs::create_dir_all(target.join(".git/info"))?;
        std::fs::write(
            target.join(".git/info/attributes"),
            "tracked.txt merge=union\n",
        )?;
        commit_file(&fixture.clone, "tracked.txt", "clone\n")?;
        commit_file(&target, "tracked.txt", "target\n")?;
        "tracked.txt"
    };
    let git_before = fixture.git_state()?;
    let rows_before = fixture.rows().await?;
    let bytes_before = target
        .join(path)
        .exists()
        .then(|| std::fs::read(target.join(path)))
        .transpose()?;
    let reply = merge(&fixture).await;
    assert_eq!(reply["success"], false, "{reply}");
    assert_eq!(
        reply["error"],
        format!("Git configuration or attribute refused: {kind} at {path}")
    );
    assert_eq!(fixture.git_state()?, git_before);
    assert_eq!(fixture.rows().await?, rows_before);
    assert_eq!(target.join(path).exists(), bytes_before.is_some());
    if let Some(bytes) = bytes_before {
        assert_eq!(std::fs::read(target.join(path))?, bytes);
    }
    assert_no_temporary_refs(&target)?;
    assert!(!Path::new(&marker).exists());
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
    observe_clone_call(fixture, effect, json!({"clone_id": CLONE}))
}

fn observe_clone_call(
    fixture: &Arc<Fixture>,
    effect: Effect,
    arguments: Value,
) -> (JoinHandle<Value>, Observer) {
    let (gate, observer) = checkout_merge_test::arm(effect);
    let capture = fixture.pool.capture_fence();
    let fixture = Arc::clone(fixture);
    let operation =
        tokio::spawn(capture.scope(gate.scope(async move { call(&fixture, &arguments).await })));
    (operation, observer)
}

async fn observed(
    operation: &mut JoinHandle<Value>,
    observer: &mut Observer,
    expected: Effect,
) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(15), &mut observer.admitted)
        .await
        .context("waiting for initial clone merge admission")?
        .context("observe initial clone merge admission")?;
    let arrived = tokio::select! {
        biased;
        reply = &mut *operation => anyhow::bail!("merge answered before {expected:?}: {}", reply?),
        result = &mut observer.reached => result,
        _ = tokio::time::sleep(Duration::from_secs(15)) => anyhow::bail!("timed out before {expected:?}"),
    };
    let actual = match arrived {
        Ok(effect) => effect,
        Err(_) => anyhow::bail!("merge answered before {expected:?}: {}", operation.await?),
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

fn operation_record(fixture: &Fixture) -> std::path::PathBuf {
    fixture
        .root
        .join("gobby/checkout-merge")
        .join(format!("{MACHINE}-{PROJECT}-{CLONE}.json"))
}

fn assert_recovery(reply: &Value, record: &Path, reference: &str) {
    assert_eq!(reply["error_code"], "merge_unsettled", "{reply}");
    assert_eq!(
        reply["operation_record"].as_str(),
        record.to_str(),
        "{reply}"
    );
    assert_eq!(reply["temporary_ref"], reference, "{reply}");
    assert!(
        reply["recovery"]
            .as_str()
            .is_some_and(|guidance| guidance.contains("Restore the recorded checkout state")),
        "{reply}"
    );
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

async fn preserve_replaced_temporary_ref(same_oid: bool) -> Result<()> {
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
    let replacement = if same_oid {
        git(
            &target,
            &["update-ref", "--no-deref", "-d", &reference, &source],
        )?;
        git(
            &target,
            &[
                "update-ref",
                "--no-deref",
                "--create-reflog",
                "-m",
                "foreign fixture recreation",
                &reference,
                &source,
            ],
        )?;
        &source
    } else {
        git(
            &target,
            &["update-ref", "--no-deref", &reference, &base, &source],
        )?;
        &base
    };
    observer
        .release
        .send(())
        .expect("release temporary ref cleanup");

    let reply = operation.await?;
    assert_eq!(reply["error_code"], "merge_unsettled", "{reply}");
    assert_eq!(reply["merge_sha"], landed, "{reply}");
    assert_eq!(git(&target, &["rev-parse", "HEAD"])?, landed);
    assert_eq!(git(&target, &["rev-parse", &reference])?, *replacement);
    assert_eq!(fixture.rows().await?, rows);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cleanup_preserves_a_temporary_ref_replaced_after_landing() -> Result<()> {
    preserve_replaced_temporary_ref(false).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cleanup_preserves_a_foreign_temporary_ref_recreated_at_the_same_oid() -> Result<()> {
    preserve_replaced_temporary_ref(true).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_clone_delete_cannot_change_a_checkout_owned_by_merge() -> Result<()> {
    let fixture = Arc::new(Fixture::open(Base::Unchanged).await?);
    let _lease_owner = crate::ag4_checkouts_fence::arm(&fixture._database, &fixture.pool).await?;
    commit_file(&fixture.clone, "from-clone.txt", "local clone tip\n")?;
    let before = fixture.git_state()?;
    let rows = fixture.rows().await?;
    let (mut operation, mut observer) = observe_effect(&fixture, Effect::Fetch);
    observed(&mut operation, &mut observer, Effect::Fetch).await?;
    let deletion = tokio::time::timeout(
        Duration::from_secs(5),
        fixture.mcp(
            &api_key(),
            "gobby-clones",
            "delete_clone",
            &json!({ "clone_id": CLONE }),
        ),
    )
    .await?;
    assert_eq!(deletion["result"]["error_code"], "clone_busy", "{deletion}");
    assert_eq!(fixture.git_state()?, before);
    assert_eq!(fixture.rows().await?, rows);
    observer.release.send(()).expect("release clone fetch");
    let merged = operation.await?;
    assert_eq!(merged["success"], true, "{merged}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replacing_the_admitted_clone_with_an_ordinary_repository_refuses_fetch() -> Result<()> {
    let fixture = Arc::new(Fixture::open(Base::Unchanged).await?);
    let target = fixture.root.join("checkout");
    let target_head = git(&target, &["rev-parse", "HEAD"])?;
    let original_tip = commit_file(&fixture.clone, "from-clone.txt", "original clone tip\n")?;
    let replacement = fixture.root.join("replacement");
    git(
        &fixture.root,
        &[
            "clone",
            "--no-hardlinks",
            fixture.clone.to_str().context("fixture clone path")?,
            replacement.to_str().context("replacement clone path")?,
        ],
    )?;
    git(&replacement, &["config", "user.name", "Synthetic Checkout"])?;
    git(
        &replacement,
        &["config", "user.email", "checkout@example.test"],
    )?;
    let replacement_tip = commit_file(&replacement, "replacement.txt", "replacement clone\n")?;
    let rows = fixture.rows().await?;
    let (mut operation, mut observer) = observe_effect(&fixture, Effect::Fetch);
    observed(&mut operation, &mut observer, Effect::Fetch).await?;
    let original = fixture.root.join("original-clone");
    std::fs::rename(&fixture.clone, &original)?;
    std::fs::rename(&replacement, &fixture.clone)?;
    observer.release.send(()).expect("release clone fetch");

    let reply = operation.await?;
    assert_ne!(reply["success"], true, "{reply}");
    assert_eq!(git(&target, &["rev-parse", "HEAD"])?, target_head);
    assert!(git(&target, &["cat-file", "-e", &original_tip]).is_err());
    assert!(git(&target, &["cat-file", "-e", &replacement_tip]).is_err());
    assert_no_temporary_refs(&target)?;
    assert_eq!(fixture.rows().await?, rows);
    Ok(())
}

async fn replace_locked_target(metadata_only: bool) -> Result<()> {
    let fixture = Arc::new(Fixture::open(Base::Unchanged).await?);
    let target = fixture.root.join("checkout");
    let head = git(&target, &["rev-parse", "HEAD"])?;
    let incoming = commit_file(&fixture.clone, "from-clone.txt", "local clone tip\n")?;
    let rows = fixture.rows().await?;
    let replacement = fixture.root.join("replacement-target");
    git(
        &fixture.root,
        &[
            "clone",
            "--no-hardlinks",
            target.to_str().context("target path")?,
            replacement.to_str().context("replacement path")?,
        ],
    )?;
    let (mut operation, mut observer) = observe_effect(&fixture, Effect::Fetch);
    observed(&mut operation, &mut observer, Effect::Fetch).await?;
    let original = fixture.root.join("original-target");
    if metadata_only {
        std::fs::rename(target.join(".git"), &original)?;
        std::fs::rename(replacement.join(".git"), target.join(".git"))?;
    } else {
        std::fs::rename(&target, &original)?;
        std::fs::rename(&replacement, &target)?;
    }
    observer.release.send(()).expect("release clone fetch");

    let reply = operation.await?;
    assert_ne!(reply["success"], true, "{reply}");
    for checkout in [&target, if metadata_only { &target } else { &original }] {
        assert_eq!(git(checkout, &["rev-parse", "HEAD"])?, head);
        assert_no_temporary_refs(checkout)?;
        assert!(!checkout.join("from-clone.txt").exists());
        assert!(git(checkout, &["cat-file", "-e", &incoming]).is_err());
    }
    if metadata_only {
        let git_dir = original.to_str().context("original Git directory")?;
        assert_eq!(
            git(&target, &["--git-dir", git_dir, "rev-parse", "HEAD"])?,
            head
        );
        assert!(
            git(
                &target,
                &["--git-dir", git_dir, "cat-file", "-e", &incoming]
            )
            .is_err()
        );
    }
    assert_eq!(fixture.rows().await?, rows);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replacing_the_locked_target_directory_refuses_the_admitted_fetch() -> Result<()> {
    replace_locked_target(false).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn same_directory_metadata_replacement_refuses_the_admitted_fetch() -> Result<()> {
    replace_locked_target(true).await
}

#[tokio::test]
async fn requested_local_branch_lands_and_restores_the_original_checkout_branch() -> Result<()> {
    let fixture = Fixture::open(Base::Unchanged).await?;
    let target = fixture.root.join("checkout");
    let base = git(&target, &["rev-parse", "HEAD"])?;
    let source = commit_file(&fixture.clone, "from-clone.txt", "local clone tip\n")?;
    git(&target, &["branch", "destination", "main"])?;

    let reply = call(
        &fixture,
        &json!({"clone_id": CLONE, "target_branch": "destination"}),
    )
    .await;
    assert_eq!(reply["success"], true, "{reply}");
    assert_eq!(git(&target, &["symbolic-ref", "--short", "HEAD"])?, "main");
    assert_eq!(git(&target, &["rev-parse", "HEAD"])?, base);
    assert_eq!(
        reply["merge_sha"],
        git(&target, &["rev-parse", "destination"])?
    );
    assert_eq!(git(&target, &["rev-parse", "destination^2"])?, source);
    assert_eq!(clone_status(&fixture).await?, "merged");
    assert_no_temporary_refs(&target)?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rotation_after_branch_switch_reports_unsettled_before_fetch() -> Result<()> {
    let fixture = Arc::new(Fixture::open(Base::Unchanged).await?);
    let target = fixture.root.join("checkout");
    let base = git(&target, &["rev-parse", "HEAD"])?;
    let source = commit_file(&fixture.clone, "from-clone.txt", "local clone tip\n")?;
    git(&target, &["branch", "destination", "main"])?;
    let arguments = json!({"clone_id": CLONE, "target_branch": "destination"});
    let rows = fixture.rows().await?;
    let owner = arm(&fixture._database, &fixture.pool).await?;
    let (mut operation, mut observer) =
        observe_clone_call(&fixture, Effect::Fetch, arguments.clone());
    observed(&mut operation, &mut observer, Effect::Fetch).await?;
    assert_eq!(
        git(&target, &["symbolic-ref", "--short", "HEAD"])?,
        "destination"
    );
    rebind(&owner, &fixture.pool).await?;
    observer.release.send(()).expect("release clone fetch");

    let reply = operation.await?;
    let reference = format!("refs/heads/clone-merge/{CLONE}/{source}");
    assert_recovery(&reply, &operation_record(&fixture), &reference);
    assert_eq!(git(&target, &["rev-parse", "HEAD"])?, base);
    assert_eq!(fixture.rows().await?, rows);
    assert_no_temporary_refs(&target)?;
    let retry = call(&fixture, &arguments).await;
    assert_eq!(retry["success"], true, "{retry}");
    assert_eq!(git(&target, &["symbolic-ref", "--short", "HEAD"])?, "main");
    assert_eq!(git(&target, &["rev-parse", "destination^2"])?, source);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refused_import_after_staged_source_sync_reports_and_preserves_source_commit() -> Result<()>
{
    let fixture = Arc::new(Fixture::open(Base::Unchanged).await?);
    let target = fixture.root.join("checkout");
    let source = commit_file(&fixture.clone, "from-clone.txt", "local clone tip\n")?;
    let target_head = commit_file(&target, "target-only.txt", "target tip\n")?;
    std::fs::write(target.join("staged.txt"), "keep staged\n")?;
    git(&target, &["add", "--", "staged.txt"])?;
    let rows = fixture.rows().await?;
    let (mut operation, mut observer) = observe_effect(&fixture, Effect::ImportSyncedSource);
    observed(&mut operation, &mut observer, Effect::ImportSyncedSource).await?;
    let reference = temporary_ref(&target)?;
    let synced = git(&fixture.clone, &["rev-parse", "HEAD"])?;
    assert_ne!(synced, source);
    assert_eq!(git(&fixture.clone, &["rev-parse", "HEAD^2"])?, target_head);
    git(
        &fixture.clone,
        &["config", "filter.synthetic.required", "true"],
    )?;
    observer
        .release
        .send(())
        .expect("release synced source import");

    let reply = operation.await?;
    assert_recovery(&reply, &operation_record(&fixture), &reference);
    assert_eq!(reply["source_sha"], synced, "{reply}");
    assert_eq!(git(&target, &["rev-parse", "HEAD"])?, target_head);
    assert_eq!(git(&target, &["rev-parse", &reference])?, source);
    assert_eq!(fixture.rows().await?, rows);
    git(
        &fixture.clone,
        &["config", "--unset", "filter.synthetic.required"],
    )?;
    let retry = merge(&fixture).await;
    assert_eq!(retry["success"], true, "{retry}");
    assert_eq!(git(&target, &["rev-parse", "HEAD"])?, synced);
    assert_eq!(git(&fixture.clone, &["rev-parse", "HEAD"])?, synced);
    assert_no_temporary_refs(&target)?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_merge_owner_releases_the_clone_and_retry_recovers_its_ref() -> Result<()> {
    let fixture = Arc::new(Fixture::open(Base::Unchanged).await?);
    let target = fixture.root.join("checkout");
    let target_head = git(&target, &["rev-parse", "HEAD"])?;
    let source = commit_file(&fixture.clone, "from-clone.txt", "local clone tip\n")?;
    let (mut operation, mut observer) = observe_effect(&fixture, Effect::Merge);
    observed(&mut operation, &mut observer, Effect::Merge).await?;
    let reference = temporary_ref(&target)?;
    assert_eq!(git(&target, &["rev-parse", &reference])?, source);
    operation.abort();
    let failure = operation.await.expect_err("merge owner was cancelled");
    assert!(failure.is_cancelled());
    drop(observer);

    assert_eq!(git(&target, &["rev-parse", "HEAD"])?, target_head);
    let retry = tokio::time::timeout(Duration::from_secs(15), merge(&fixture)).await?;
    assert_eq!(retry["success"], true, "{retry}");
    assert_eq!(git(&target, &["rev-parse", "HEAD^2"])?, source);
    assert_no_temporary_refs(&target)?;
    assert_eq!(clone_status(&fixture).await?, "merged");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retry_reports_the_original_landed_oid_after_the_target_advances() -> Result<()> {
    let fixture = Arc::new(Fixture::open(Base::Unchanged).await?);
    let target = fixture.root.join("checkout");
    let source = commit_file(&fixture.clone, "from-clone.txt", "local clone tip\n")?;
    let owner = arm(&fixture._database, &fixture.pool).await?;
    let (mut operation, mut observer) = observe_effect(&fixture, Effect::Settle);
    observed(&mut operation, &mut observer, Effect::Settle).await?;
    let landed = git(&target, &["rev-parse", "HEAD"])?;
    assert_eq!(git(&target, &["rev-parse", "HEAD^2"])?, source);
    rebind(&owner, &fixture.pool).await?;
    let advanced = commit_file(&target, "later.txt", "another landing\n")?;
    assert_ne!(advanced, landed);
    observer.release.send(()).expect("release row settlement");

    let reply = operation.await?;
    assert_eq!(reply["error_code"], "merge_unsettled", "{reply}");
    assert_eq!(reply["merge_sha"], landed, "{reply}");
    assert_eq!(clone_status(&fixture).await?, "active");
    let retry = merge(&fixture).await;
    assert_eq!(retry["success"], true, "{retry}");
    assert_eq!(retry["merge_sha"], landed, "{retry}");
    assert_eq!(git(&target, &["rev-parse", "HEAD"])?, advanced);
    assert_eq!(clone_status(&fixture).await?, "merged");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retry_does_not_settle_a_replacement_clone_at_the_same_source_oid() -> Result<()> {
    let fixture = Arc::new(Fixture::open(Base::Unchanged).await?);
    let target = fixture.root.join("checkout");
    let source = commit_file(&fixture.clone, "from-clone.txt", "local clone tip\n")?;
    let owner = arm(&fixture._database, &fixture.pool).await?;
    let (mut operation, mut observer) = observe_effect(&fixture, Effect::Settle);
    observed(&mut operation, &mut observer, Effect::Settle).await?;
    let landed = git(&target, &["rev-parse", "HEAD"])?;
    let replacement = fixture.clone.with_file_name("replacement-clone");
    let replacement_path = replacement.to_str().context("replacement clone path")?;
    git(
        &fixture.root,
        &[
            "clone",
            "--no-hardlinks",
            fixture.clone.to_str().context("fixture clone path")?,
            replacement_path,
        ],
    )?;
    assert_eq!(git(&replacement, &["rev-parse", "HEAD"])?, source);
    fixture
        .pool
        .get()
        .await?
        .execute(
            "UPDATE clones SET clone_path = $2 WHERE id = $1",
            &[&CLONE, &replacement_path],
        )
        .await?;
    let changed_rows = fixture.rows().await?;
    rebind(&owner, &fixture.pool).await?;
    observer.release.send(()).expect("release row settlement");

    let reply = operation.await?;
    assert_eq!(reply["error_code"], "merge_unsettled", "{reply}");
    assert_eq!(reply["merge_sha"], landed, "{reply}");
    let retry = merge(&fixture).await;
    assert_ne!(retry["success"], true, "{retry}");
    assert_eq!(fixture.rows().await?, changed_rows);
    assert_eq!(git(&target, &["rev-parse", "HEAD"])?, landed);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unreadable_operation_record_refuses_retry_and_preserves_the_fetched_ref() -> Result<()> {
    let fixture = Arc::new(Fixture::open(Base::Unchanged).await?);
    let target = fixture.root.join("checkout");
    let target_head = git(&target, &["rev-parse", "HEAD"])?;
    let source = commit_file(&fixture.clone, "from-clone.txt", "local clone tip\n")?;
    let rows = fixture.rows().await?;
    let (mut operation, mut observer) = observe_effect(&fixture, Effect::Merge);
    observed(&mut operation, &mut observer, Effect::Merge).await?;
    let reference = temporary_ref(&target)?;
    let record = operation_record(&fixture);
    let record_bytes = std::fs::read(&record)?;
    let mode = std::fs::metadata(&record)?.permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    operation.abort();
    assert!(operation.await.expect_err("cancelled merge").is_cancelled());
    drop(observer);
    std::fs::write(&record, b"incomplete fixture record\n")?;

    let retry = merge(&fixture).await;
    assert_recovery(&retry, &record, &reference);
    assert_eq!(git(&target, &["rev-parse", &reference])?, source);
    assert_eq!(git(&target, &["rev-parse", "HEAD"])?, target_head);
    assert_eq!(fixture.rows().await?, rows);
    assert_eq!(std::fs::read(&record)?, b"incomplete fixture record\n");
    std::fs::write(&record, record_bytes)?;
    let recovered = merge(&fixture).await;
    assert_eq!(recovered["success"], true, "{recovered}");
    assert_eq!(clone_status(&fixture).await?, "merged");
    assert_no_temporary_refs(&target)?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unchanged_head_alone_does_not_authorize_retry_after_index_changes() -> Result<()> {
    let fixture = Arc::new(Fixture::open(Base::Unchanged).await?);
    let target = fixture.root.join("checkout");
    let target_head = git(&target, &["rev-parse", "HEAD"])?;
    let source = commit_file(&fixture.clone, "from-clone.txt", "local clone tip\n")?;
    let rows = fixture.rows().await?;
    let original = std::fs::read(target.join("tracked.txt"))?;
    let (mut operation, mut observer) = observe_effect(&fixture, Effect::Merge);
    observed(&mut operation, &mut observer, Effect::Merge).await?;
    let reference = temporary_ref(&target)?;
    operation.abort();
    assert!(operation.await.expect_err("cancelled merge").is_cancelled());
    drop(observer);
    std::fs::write(target.join("tracked.txt"), "changed index\n")?;
    git(&target, &["add", "--", "tracked.txt"])?;
    let index = git(&target, &["ls-files", "--stage"])?;

    let retry = merge(&fixture).await;
    assert_recovery(&retry, &operation_record(&fixture), &reference);
    assert_eq!(git(&target, &["rev-parse", &reference])?, source);
    assert_eq!(git(&target, &["rev-parse", "HEAD"])?, target_head);
    assert_eq!(git(&target, &["ls-files", "--stage"])?, index);
    assert_eq!(fixture.rows().await?, rows);
    std::fs::write(target.join("tracked.txt"), original)?;
    git(&target, &["add", "--", "tracked.txt"])?;
    let recovered = merge(&fixture).await;
    assert_eq!(recovered["success"], true, "{recovered}");
    assert_no_temporary_refs(&target)?;
    assert_eq!(clone_status(&fixture).await?, "merged");
    Ok(())
}

async fn interrupted_stash(effect: Effect, index_flag: Option<&str>) -> Result<()> {
    let fixture = Arc::new(Fixture::open(Base::Unchanged).await?);
    let target = fixture.root.join("checkout");
    let source = commit_file(&fixture.clone, "from-clone.txt", "local clone tip\n")?;
    std::fs::create_dir(target.join(".gobby"))?;
    let target_head = commit_file(&target, ".gobby/synthetic-sync.txt", "clean sync\n")?;
    let metadata = target.join(".gobby/synthetic-sync.txt");
    std::fs::write(&metadata, "retain these changes\n")?;
    let rows = fixture.rows().await?;
    let (mut operation, mut observer) = observe_effect(&fixture, effect);
    observed(&mut operation, &mut observer, effect).await?;
    let reference = temporary_ref(&target)?;
    let stash = git(&target, &["rev-parse", "refs/stash"])?;
    let head = git(&target, &["rev-parse", "HEAD"])?;
    if effect == Effect::Restore {
        assert_ne!(head, target_head);
        assert_eq!(git(&target, &["rev-parse", "HEAD^1"])?, target_head);
        assert_eq!(git(&target, &["rev-parse", "HEAD^2"])?, source);
    } else {
        assert_eq!(head, target_head);
    }
    assert_eq!(git(&target, &["rev-parse", &reference])?, source);
    assert_eq!(std::fs::read_to_string(&metadata)?, "clean sync\n");
    assert_eq!(
        git(
            &target,
            &["show", &format!("{stash}:.gobby/synthetic-sync.txt")]
        )?,
        "retain these changes"
    );
    operation.abort();
    assert!(operation.await.expect_err("cancelled merge").is_cancelled());
    drop(observer);

    let retry = merge(&fixture).await;
    assert_recovery(&retry, &operation_record(&fixture), &reference);
    assert_ne!(retry["success"], true, "{retry}");
    assert_eq!(retry["stash_sha"], stash, "{retry}");
    assert_eq!(git(&target, &["rev-parse", "refs/stash"])?, stash);
    assert_eq!(git(&target, &["rev-parse", "HEAD"])?, head);
    assert_eq!(std::fs::read_to_string(&metadata)?, "clean sync\n");
    assert_eq!(fixture.rows().await?, rows);
    if effect == Effect::Restore {
        assert_eq!(retry["merge_sha"], head, "{retry}");
    }

    git(&target, &["stash", "apply", "--index", &stash])?;
    if let Some(flag) = index_flag {
        let stage = git(&target, &["ls-files", "--stage", "-z"])?;
        let status = git(&target, &["status", "--porcelain=v1", "-z"])?;
        let diff = git(&target, &["diff", "--", "."])?;
        let normal_entry = git(&target, &["ls-files", "-v", "--", "tracked.txt"])?;
        git(
            &target,
            &["update-index", &format!("--{flag}"), "--", "tracked.txt"],
        )?;
        assert_ne!(
            git(&target, &["ls-files", "-v", "--", "tracked.txt"])?,
            normal_entry
        );
        assert_eq!(git(&target, &["ls-files", "--stage", "-z"])?, stage);
        assert_eq!(git(&target, &["status", "--porcelain=v1", "-z"])?, status);
        assert_eq!(git(&target, &["diff", "--", "."])?, diff);

        let refused = merge(&fixture).await;
        assert_eq!(refused["error_code"], "merge_unsettled", "{refused}");
        assert_recovery(&refused, &operation_record(&fixture), &reference);
        assert_eq!(refused["stash_sha"], stash, "{refused}");
        assert_eq!(git(&target, &["rev-parse", "HEAD"])?, head);
        assert_eq!(git(&target, &["rev-parse", &reference])?, source);
        assert_eq!(git(&target, &["rev-parse", "refs/stash"])?, stash);
        assert_eq!(fixture.rows().await?, rows);

        git(
            &target,
            &["update-index", &format!("--no-{flag}"), "--", "tracked.txt"],
        )?;
        assert_eq!(
            git(&target, &["ls-files", "-v", "--", "tracked.txt"])?,
            normal_entry
        );
    }
    let recovered = merge(&fixture).await;
    assert_eq!(recovered["success"], true, "{recovered}");
    if effect == Effect::Restore {
        assert_eq!(recovered["merge_sha"], head, "{recovered}");
        assert_eq!(git(&target, &["rev-parse", "HEAD"])?, head);
    } else {
        assert_eq!(git(&target, &["rev-parse", "HEAD^2"])?, source);
    }
    assert_eq!(std::fs::read_to_string(metadata)?, "retain these changes\n");
    assert_eq!(git(&target, &["rev-parse", "refs/stash"])?, stash);
    assert_no_temporary_refs(&target)?;
    assert_eq!(clone_status(&fixture).await?, "merged");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupted_stash_reports_and_retains_its_exact_oid_before_retry() -> Result<()> {
    interrupted_stash(Effect::Merge, None).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interruption_after_landing_reports_exact_stash_and_commit_until_restored() -> Result<()> {
    interrupted_stash(Effect::Restore, None).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retry_refuses_changed_assume_unchanged_index_flag() -> Result<()> {
    interrupted_stash(Effect::Merge, Some("assume-unchanged")).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retry_refuses_changed_skip_worktree_index_flag() -> Result<()> {
    interrupted_stash(Effect::Merge, Some("skip-worktree")).await
}

async fn worktree_call(fixture: &Fixture, tool: &str) -> Value {
    fixture
        .mcp(
            &api_key(),
            "gobby-worktrees",
            tool,
            &json!({"worktree_id": WORKTREE}),
        )
        .await["result"]
        .clone()
}

fn observe_worktree(fixture: &Arc<Fixture>, effect: Effect) -> (JoinHandle<Value>, Observer) {
    let (gate, observer) = checkout_merge_test::arm(effect);
    let capture = fixture.pool.capture_fence();
    let fixture = Arc::clone(fixture);
    let operation = tokio::spawn(
        capture.scope(gate.scope(async move { worktree_call(&fixture, "merge_worktree").await })),
    );
    (operation, observer)
}

#[tokio::test]
async fn lock_held_via_linked_checkout_refuses_merge_and_push_for_the_same_repository() -> Result<()>
{
    let fixture = Fixture::open(Base::WorktreeAhead).await?;
    let target = fixture.root.join("checkout");
    let _lock =
        checkout_merge_test::hold_target_lock(fixture.context.home(), &fixture.worktree).await?;
    let before = fixture.git_state()?;
    let rows = fixture.rows().await?;
    let index = std::fs::read(target.join(".git/index"))?;
    for tool in ["merge_worktree", "push_branch"] {
        let reply = worktree_call(&fixture, tool).await;
        assert_eq!(reply["error"], "Target checkout is busy", "{tool}: {reply}");
        assert_eq!(fixture.git_state()?, before);
        assert_eq!(fixture.rows().await?, rows);
        assert_eq!(std::fs::read(target.join(".git/index"))?, index);
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rotating_after_the_late_head_read_refuses_worktree_git_mutation() -> Result<()> {
    let fixture = Arc::new(Fixture::open(Base::WorktreeAhead).await?);
    let target = fixture.root.join("checkout");
    let owner = arm(&fixture._database, &fixture.pool).await?;
    let before = fixture.git_state()?;
    let rows = fixture.rows().await?;
    let index = std::fs::read(target.join(".git/index"))?;
    let (mut operation, mut observer) = observe_worktree(&fixture, Effect::WorktreeMerge);
    observed(&mut operation, &mut observer, Effect::WorktreeMerge).await?;
    rebind(&owner, &fixture.pool).await?;
    observer
        .release
        .send(())
        .expect("release late worktree authority");

    let reply = operation.await?;
    assert_eq!(reply["isError"], true, "{reply}");
    assert_eq!(fixture.git_state()?, before);
    assert_eq!(fixture.rows().await?, rows);
    assert_eq!(std::fs::read(target.join(".git/index"))?, index);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn target_move_after_source_sync_is_unsettled_and_leaves_the_exact_stash_intact() -> Result<()>
{
    let fixture = Arc::new(Fixture::open(Base::Unchanged).await?);
    let target = fixture.root.join("checkout");
    // Match the repository's exclusion of its metadata lock sidecar. The
    // linked source must stay clean when the guard opens its tracked .gobby.
    commit_file(&target, ".gitignore", "/.gobby/.project.json.lock\n")?;
    std::fs::create_dir(target.join(".gobby"))?;
    let common = commit_file(&target, ".gobby/synthetic-sync.txt", "clean sync\n")?;
    git(&fixture.worktree, &["merge", "--ff-only", &common])?;
    let source_before = commit_file(&fixture.worktree, "source-only.txt", "source tip\n")?;
    let start = commit_file(&target, "target-only.txt", "target tip\n")?;
    let tree = git(&target, &["rev-parse", "HEAD^{tree}"])?;
    let moved = git(
        &target,
        &[
            "commit-tree",
            &tree,
            "-p",
            &start,
            "-m",
            "Concurrent fixture writer",
        ],
    )?;
    std::fs::write(
        target.join(".gobby/synthetic-sync.txt"),
        "retain sync changes\n",
    )?;
    std::fs::write(target.join("staged.txt"), "keep staged\n")?;
    git(&target, &["add", "--", "staged.txt"])?;
    let staged = git(&target, &["ls-files", "--stage", "--", "staged.txt"])?;
    let (mut operation, mut observer) =
        observe_worktree(&fixture, Effect::WorktreeBeforeFastForward);
    observed(
        &mut operation,
        &mut observer,
        Effect::WorktreeBeforeFastForward,
    )
    .await?;
    let synced = git(&fixture.worktree, &["rev-parse", "HEAD"])?;
    assert_ne!(synced, source_before);
    let stash = git(&target, &["rev-parse", "refs/stash"])?;
    git(&target, &["update-ref", "refs/heads/main", &moved, &start])?;
    observer
        .release
        .send(())
        .expect("release worktree fast-forward");

    let reply = operation.await?;
    assert_eq!(reply["error_code"], "merge_unsettled", "{reply}");
    assert_eq!(reply["stash_sha"], stash, "{reply}");
    assert_eq!(git(&target, &["rev-parse", "HEAD"])?, moved);
    assert_eq!(
        git(&target, &["ls-files", "--stage", "--", "staged.txt"])?,
        staged
    );
    assert_eq!(git(&target, &["rev-parse", "refs/stash"])?, stash);
    assert_eq!(
        std::fs::read_to_string(target.join(".gobby/synthetic-sync.txt"))?,
        "clean sync\n"
    );
    Ok(())
}
