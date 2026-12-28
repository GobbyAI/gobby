use super::*;
use gobby_daemon::nodes::agents::sandbox::checkout_component;

fn targets(fixture: &Fixture) -> Result<[PathBuf; 3]> {
    let build = fixture._home.path().canonicalize()?.join("cache");
    Ok(targets_at(fixture, &build))
}

fn targets_at(fixture: &Fixture, build: &Path) -> [PathBuf; 3] {
    let component = checkout_component(&fixture.checkout);
    let project = build
        .join("cargo-target-v2")
        .join(fixture.project.to_string());
    [
        project.join(&component),
        project.join(format!("{component}-agent")),
        build.join("sandbox/cargo-target").join(component),
    ]
}

fn arguments(fixture: &Fixture) -> Value {
    match fixture.kind {
        Kind::Worktree => json!({"worktree_id": fixture.id}),
        Kind::Clone => json!({"clone_id": fixture.id}),
    }
}

async fn mark_expired(fixture: &Fixture) -> Result<()> {
    let _fence_owner = crate::ag4_checkouts_fence::arm(&fixture._database, &fixture.pool).await?;
    let conn = fixture.pool.get().await?;
    conn.execute(
        "UPDATE worktrees SET status='merged', base_branch='main', task_id=$2,
                cleanup_target_branch='main', merged_at=now(),
                cleanup_after=now()-interval '1 minute' WHERE id=$1",
        &[&fixture.id, &fixture.task],
    )
    .await?;
    Ok(())
}

async fn close_fixture_task(fixture: &Fixture) -> Result<()> {
    let conn = fixture.pool.get().await?;
    conn.execute(
        "UPDATE tasks SET closed_at=now(), closed_reason='done' WHERE id=$1",
        &[&fixture.task],
    )
    .await?;
    Ok(())
}

async fn cleanup_expired(fixture: &Fixture, force_delete_branch: bool) -> Result<Value> {
    worktree_mcp(
        fixture,
        "cleanup_stale_worktrees",
        &json!({"dry_run": false, "force_delete_branch": force_delete_branch}),
    )
    .await
}

async fn worktree_mcp(fixture: &Fixture, tool: &str, arguments: &Value) -> Result<Value> {
    let caller = Caller::ApiKey {
        user_id: fixture.owner.to_string(),
        machine_id: fixture.machine.to_string(),
        key_id: Uuid::nil().to_string(),
    };
    gobby_agents::mcp::call(
        &fixture.context,
        fixture.project,
        &caller,
        "gobby-worktrees",
        tool,
        arguments,
    )
    .await
    .map_err(|error| anyhow::anyhow!("{tool} failed: {error:?}"))
}

#[tokio::test]
async fn expired_worktree_retry_keeps_the_branch_for_an_ordinary_delete() -> Result<()> {
    let fixture = Fixture::open(Kind::Worktree).await?;
    mark_expired(&fixture).await?;
    close_fixture_task(&fixture).await?;
    let path = fixture.checkout.to_str().context("checkout path")?;
    git(&fixture.source, &["worktree", "remove", path])?;
    assert!(!fixture.checkout.exists());

    cleanup_expired(&fixture, false).await?;
    assert_eq!(fixture.records().await?, vec![fixture.id]);
    let branch = format!("refs/heads/{}", fixture.kind.branch());
    git(&fixture.source, &["show-ref", "--verify", &branch])?;

    let result = worktree_mcp(
        &fixture,
        "delete_worktree",
        &json!({"worktree_id": fixture.id, "merged_into": "main"}),
    )
    .await?;
    assert_eq!(
        result["event"]["event_type"], "worktree_deleted",
        "{result}"
    );
    assert!(fixture.records().await?.is_empty());
    assert!(git(&fixture.source, &["show-ref", "--verify", &branch]).is_err());
    Ok(())
}

#[tokio::test]
async fn expired_worktree_removes_checkout_and_cargo_targets_only_after_task_close() -> Result<()> {
    let fixture = Fixture::open(Kind::Worktree).await?;
    mark_expired(&fixture).await?;
    let targets = targets(&fixture)?;
    for target in &targets {
        std::fs::create_dir_all(target)?;
    }

    let open = cleanup_expired(&fixture, false).await?;
    assert_eq!(open["count"], 0, "{open}");
    assert_eq!(fixture.row_status().await?.as_deref(), Some("merged"));
    assert!(fixture.checkout.is_dir());
    assert!(targets.iter().all(|path| path.is_dir()));

    close_fixture_task(&fixture).await?;
    let closed = cleanup_expired(&fixture, false).await?;
    assert_eq!(closed["success"], true, "{closed}");
    fixture.assert_deleted().await?;
    assert!(targets.iter().all(|path| !path.exists()));
    Ok(())
}

#[tokio::test]
async fn expired_worktree_cleanup_uses_landing_branch_instead_of_original_base() -> Result<()> {
    let fixture = Fixture::open(Kind::Worktree).await?;
    mark_expired(&fixture).await?;
    close_fixture_task(&fixture).await?;
    git(
        &fixture.checkout,
        &["commit", "--allow-empty", "-m", "later work"],
    )?;
    git(&fixture.checkout, &["branch", "original-base"])?;
    {
        let conn = fixture.pool.get().await?;
        conn.execute(
            "UPDATE worktrees SET base_branch='original-base' WHERE id=$1",
            &[&fixture.id],
        )
        .await?;
    }

    let reply = cleanup_expired(&fixture, false).await?;
    assert_eq!(reply["count"], 1, "{reply}");
    assert_eq!(
        reply["cleaned"][0]["git_skip_reason"], "Git no longer reports the branch as merged",
        "{reply}"
    );
    assert_eq!(fixture.row_status().await?.as_deref(), Some("merged"));
    assert!(fixture.checkout.is_dir());
    Ok(())
}

#[tokio::test]
async fn expired_worktree_cleanup_keeps_a_row_without_a_landing_branch() -> Result<()> {
    assert_eq!(
        check_unavailable_landing_branch(None).await?,
        "Landing branch unavailable"
    );
    Ok(())
}

#[tokio::test]
async fn expired_worktree_cleanup_keeps_a_row_with_a_missing_landing_branch() -> Result<()> {
    assert_eq!(
        check_unavailable_landing_branch(Some("missing-landing")).await?,
        "Landing branch unavailable"
    );
    Ok(())
}

async fn check_unavailable_landing_branch(target: Option<&str>) -> Result<Value> {
    let fixture = Fixture::open(Kind::Worktree).await?;
    mark_expired(&fixture).await?;
    close_fixture_task(&fixture).await?;
    {
        let conn = fixture.pool.get().await?;
        conn.execute(
            "UPDATE worktrees SET cleanup_target_branch=$2 WHERE id=$1",
            &[&fixture.id, &target],
        )
        .await?;
    }

    let reply = cleanup_expired(&fixture, false).await?;
    assert_eq!(reply["count"], 1, "{reply}");
    assert_eq!(fixture.row_status().await?.as_deref(), Some("merged"));
    assert!(fixture.checkout.is_dir());
    Ok(reply["cleaned"][0]["git_skip_reason"].clone())
}

#[tokio::test]
async fn expired_worktree_cleanup_accepts_containment_only_in_landing_branch() -> Result<()> {
    let fixture = Fixture::open(Kind::Worktree).await?;
    mark_expired(&fixture).await?;
    close_fixture_task(&fixture).await?;
    git(&fixture.source, &["branch", "original-base", "main"])?;
    git(
        &fixture.checkout,
        &["commit", "--allow-empty", "-m", "landed work"],
    )?;
    git(
        &fixture.source,
        &["merge", "--ff-only", fixture.kind.branch()],
    )?;
    {
        let conn = fixture.pool.get().await?;
        conn.execute(
            "UPDATE worktrees SET base_branch='original-base' WHERE id=$1",
            &[&fixture.id],
        )
        .await?;
    }

    let reply = cleanup_expired(&fixture, false).await?;
    assert_eq!(reply["count"], 1, "{reply}");
    fixture.assert_deleted().await?;
    Ok(())
}

#[tokio::test]
async fn reactivating_a_worktree_clears_its_old_cleanup_target() -> Result<()> {
    let fixture = Fixture::open(Kind::Worktree).await?;
    mark_expired(&fixture).await?;

    let reply = worktree_mcp(
        &fixture,
        "reactivate_worktree",
        &json!({"worktree_id": fixture.id}),
    )
    .await?;
    assert_eq!(
        fixture.row_status().await?.as_deref(),
        Some("active"),
        "{reply}"
    );
    let conn = fixture.pool.get().await?;
    let row = conn
        .query_one(
            "SELECT cleanup_target_branch, cleanup_after IS NULL, base_branch
             FROM worktrees WHERE id=$1",
            &[&fixture.id],
        )
        .await?;
    assert_eq!(row.get::<_, Option<String>>(0), None, "{reply}");
    assert!(row.get::<_, bool>(1));
    assert_eq!(row.get::<_, String>(2), "main");
    Ok(())
}

#[cfg(unix)]
async fn check_protected_checkout(scenario: &str) -> Result<Value> {
    let fixture = Fixture::open(Kind::Worktree).await?;
    mark_expired(&fixture).await?;
    close_fixture_task(&fixture).await?;
    let target = &targets(&fixture)?[0];
    std::fs::create_dir_all(target)?;

    let mut child = match scenario {
        "dirty" => {
            std::fs::write(fixture.checkout.join("tracked.txt"), "pending edit\n")?;
            None
        }
        "untracked" => {
            std::fs::write(fixture.checkout.join("untracked.txt"), "unsaved work\n")?;
            None
        }
        "locked" => {
            git(
                &fixture.source,
                &[
                    "worktree",
                    "lock",
                    fixture.checkout.to_str().context("checkout path")?,
                ],
            )?;
            None
        }
        "ahead" => {
            git(
                &fixture.checkout,
                &["commit", "--allow-empty", "-m", "later work"],
            )?;
            None
        }
        "live process" => Some(
            tokio::process::Command::new("sh")
                .args(["-c", "read -r line"])
                .current_dir(&fixture.checkout)
                .stdin(std::process::Stdio::piped())
                .kill_on_drop(true)
                .spawn()?,
        ),
        _ => anyhow::bail!("unknown checkout scenario: {scenario}"),
    };

    let result = cleanup_expired(&fixture, scenario == "ahead").await;
    if let Some(child) = &mut child {
        drop(child.stdin.take());
        child.wait().await?;
    }
    let reply = result?;
    assert_eq!(reply["count"], 1, "{scenario}: {reply}");
    let entry = &reply["cleaned"][0];
    assert_eq!(entry["id"], json!(fixture.id), "{scenario}: {reply}");
    assert_eq!(entry["reason"], "expired", "{scenario}: {reply}");
    assert_eq!(
        fixture.row_status().await?.as_deref(),
        Some("merged"),
        "{scenario}: {reply}"
    );
    assert!(fixture.checkout.is_dir(), "{scenario}: {reply}");
    assert!(target.is_dir(), "{scenario}: {reply}");
    Ok(entry["git_skip_reason"].clone())
}

#[cfg(unix)]
#[tokio::test]
async fn expired_worktree_cleanup_keeps_dirty_checkout() -> Result<()> {
    assert_eq!(
        check_protected_checkout("dirty").await?,
        "Worktree has uncommitted changes"
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn expired_worktree_cleanup_keeps_untracked_files() -> Result<()> {
    assert_eq!(
        check_protected_checkout("untracked").await?,
        "Worktree has uncommitted changes"
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn expired_worktree_cleanup_keeps_checkout_ahead_of_landing() -> Result<()> {
    assert_eq!(
        check_protected_checkout("ahead").await?,
        "Git no longer reports the branch as merged"
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn expired_worktree_cleanup_keeps_locked_checkout() -> Result<()> {
    assert_eq!(
        check_protected_checkout("locked").await?,
        "Worktree is locked"
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn expired_worktree_cleanup_keeps_live_process_checkout() -> Result<()> {
    assert_eq!(
        check_protected_checkout("live process").await?,
        "A live process is using the worktree"
    );
    Ok(())
}

async fn removes_targets(kind: Kind) -> Result<bool> {
    let fixture = Fixture::open(kind).await?;
    let targets = targets(&fixture)?;
    for target in &targets {
        std::fs::create_dir_all(target.join("debug"))?;
        std::fs::write(target.join("debug/artifact"), "temporary build artifact")?;
    }
    let unrelated = targets[0]
        .parent()
        .context("project cache")?
        .join("unrelated-checkout");
    std::fs::create_dir(&unrelated)?;
    let _reply = fixture.mcp_delete(&arguments(&fixture)).await;
    fixture.assert_deleted().await?;
    for target in targets {
        assert!(
            !target.exists(),
            "Cargo target remains: {}",
            target.display()
        );
    }
    Ok(unrelated.is_dir())
}

#[tokio::test]
async fn worktree_delete_removes_three_cargo_targets() -> Result<()> {
    assert!(
        removes_targets(Kind::Worktree).await?,
        "unrelated Cargo targets must survive"
    );
    Ok(())
}

#[tokio::test]
async fn clone_delete_removes_three_cargo_targets() -> Result<()> {
    assert!(
        removes_targets(Kind::Clone).await?,
        "unrelated Cargo targets must survive"
    );
    Ok(())
}

#[tokio::test]
async fn missing_cargo_targets_are_clean() -> Result<()> {
    let fixture = Fixture::open(Kind::Worktree).await?;
    let targets = targets(&fixture)?;
    assert!(targets.iter().all(|target| !target.exists()));
    let _reply = fixture.mcp_delete(&arguments(&fixture)).await;
    fixture.assert_deleted().await?;
    assert!(targets.iter().all(|target| !target.exists()));
    Ok(())
}

async fn keeps_row_on_cleanup_error(
    kind: Kind,
    deleted_field: &str,
    prefix: &str,
) -> Result<Value> {
    let fixture = Fixture::open(kind).await?;
    let [target, ..] = targets(&fixture)?;
    // A regular file where a cache directory is expected is a safe, deterministic
    // removal error, independent of the uid running this fixture.
    std::fs::create_dir_all(target.parent().context("project cache")?)?;
    std::fs::write(&target, "not a directory")?;
    let reply = fixture.mcp_delete(&arguments(&fixture)).await;
    assert_eq!(reply["success"], false);
    assert_eq!(reply[deleted_field], true);
    assert!(
        reply["error"]
            .as_str()
            .is_some_and(|message| message.starts_with(prefix)),
        "{reply}"
    );
    assert_eq!(fixture.row_status().await?, Some("deleting".into()));
    assert!(!fixture.checkout.exists());
    assert!(target.is_file());
    Ok(reply)
}

#[tokio::test]
async fn worktree_cargo_cleanup_failure_keeps_row() -> Result<()> {
    let reply = keeps_row_on_cleanup_error(
        Kind::Worktree,
        "git_deleted",
        "Git worktree files were deleted, but Cargo target cleanup failed: ",
    )
    .await?;
    assert_eq!(reply["error_code"], "cargo_target_cleanup_failed");
    Ok(())
}

#[tokio::test]
async fn clone_cargo_cleanup_failure_keeps_row() -> Result<()> {
    let reply = keeps_row_on_cleanup_error(
        Kind::Clone,
        "files_deleted",
        "Clone files were deleted, but Cargo target cleanup failed: ",
    )
    .await?;
    assert_eq!(reply["error_code"], "cargo_target_cleanup_failed");
    Ok(())
}

async fn store_build_root(fixture: &Fixture, value: &str) -> Result<()> {
    let stored = serde_json::to_string(value)?;
    store_build_root_raw(fixture, &stored).await
}

async fn store_build_root_raw(fixture: &Fixture, stored: &str) -> Result<()> {
    let key = gobby_core::agent_build::AGENT_BUILD_ROOT_KEY;
    fixture.pool.get().await?.execute(
        "INSERT INTO config_store (key, value) VALUES ($1, $2) ON CONFLICT (key) DO UPDATE SET value=EXCLUDED.value",
        &[&key, &stored],
    ).await?;
    Ok(())
}

#[tokio::test]
async fn configured_build_root_is_used_for_cargo_cleanup() -> Result<()> {
    let fixture = Fixture::open(Kind::Worktree).await?;
    let build_root = fixture
        ._home
        .path()
        .canonicalize()?
        .join("configured-build-root");
    std::fs::create_dir(&build_root)?;
    store_build_root(&fixture, build_root.to_str().context("build root")?).await?;
    let configured_targets = targets_at(&fixture, &build_root);
    for target in &configured_targets {
        std::fs::create_dir_all(target)?;
        std::fs::write(target.join("artifact"), "configured build artifact")?;
    }
    let [decoy, ..] = targets(&fixture)?;
    std::fs::create_dir_all(&decoy)?;
    std::fs::write(decoy.join("artifact"), "default build artifact")?;
    let _reply = fixture.mcp_delete(&arguments(&fixture)).await;
    fixture.assert_deleted().await?;
    for target in configured_targets {
        assert!(
            !target.exists(),
            "configured Cargo target remains: {}",
            target.display()
        );
    }
    assert!(decoy.join("artifact").is_file());
    Ok(())
}

#[tokio::test]
async fn invalid_stored_build_root_preserves_row_and_default_cache() -> Result<()> {
    let fixture = Fixture::open(Kind::Worktree).await?;
    store_build_root(&fixture, "relative/builds").await?;
    let [decoy, ..] = targets(&fixture)?;
    std::fs::create_dir_all(&decoy)?;
    std::fs::write(decoy.join("artifact"), "default build artifact")?;
    let reply = fixture.mcp_delete(&arguments(&fixture)).await;
    assert_eq!(reply["error_code"], "cargo_target_cleanup_failed");
    assert_eq!(reply["success"], false);
    assert_eq!(reply["git_deleted"], true);
    assert!(reply["error"].as_str().is_some_and(|message| message.starts_with(
        "Git worktree files were deleted, but Cargo target cleanup failed: agent_build.build_root is invalid: "
    )), "{reply}");
    assert_eq!(fixture.row_status().await?, Some("deleting".into()));
    assert!(!fixture.checkout.exists());
    assert!(decoy.join("artifact").is_file());
    Ok(())
}

#[tokio::test]
async fn http_clone_cargo_cleanup_failure_preserves_tool_detail() -> Result<()> {
    let fixture = Fixture::open(Kind::Clone).await?;
    store_build_root(&fixture, "relative/builds").await?;
    let (status, body) = fixture.http_delete().await?;
    assert_eq!(status, 409);
    let expected = json!({
        "success": false,
        "files_deleted": true,
        "error_code": "cargo_target_cleanup_failed",
        "error": "Clone files were deleted, but Cargo target cleanup failed: agent_build.build_root is invalid: agent build root must be absolute: relative/builds",
    });
    assert_eq!(body, json!({"detail": expected}));
    assert_eq!(fixture.row_status().await?, Some("deleting".into()));
    assert!(!fixture.checkout.exists());
    Ok(())
}

#[tokio::test]
async fn null_stored_build_root_uses_default_cargo_targets() -> Result<()> {
    let fixture = Fixture::open(Kind::Worktree).await?;
    store_build_root_raw(&fixture, "null").await?;
    let targets = targets(&fixture)?;
    for target in &targets {
        std::fs::create_dir_all(target)?;
        std::fs::write(target.join("artifact"), "default build artifact")?;
    }
    let reply = fixture.mcp_delete(&arguments(&fixture)).await;
    assert_eq!(reply["event"]["event_type"], "worktree_deleted");
    fixture.assert_deleted().await?;
    assert!(targets.iter().all(|target| !target.exists()));
    Ok(())
}
