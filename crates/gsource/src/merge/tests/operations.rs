use super::*;

async fn start(fixture: &Fixture) -> serde_json::Value {
    merge_start(
        &fixture.pool,
        fixture.repo.path(),
        fixture.project,
        fixture.worktree,
        "topic",
        "main",
        "no_ff",
    )
    .await
}

async fn unstarted() -> Result<Fixture> {
    let fixture = Fixture::open(divergent_checkout).await?;
    fixture
        .pool
        .get()
        .await?
        .execute(
            "UPDATE merge_resolutions SET status = 'pending' WHERE id = $1",
            &[&fixture.id],
        )
        .await?;
    Ok(fixture)
}

#[tokio::test]
async fn pending_start_reuses_stored_conflicts_without_git_effects() -> Result<()> {
    let fixture = unstarted().await?;
    fixture
        .pool
        .get()
        .await?
        .execute(
            "INSERT INTO merge_conflicts (id, resolution_id, file_path) VALUES ($1, $2, 'conflict.txt')",
            &[&Uuid::new_v4(), &fixture.id],
        )
        .await?;

    let response = start(&fixture).await;

    assert_eq!(response["reused_resolution"], true, "{response}");
    assert_eq!(response["resolution_id"], fixture.id.to_string());
    assert_eq!(response["conflicts"], json!([{"file": "conflict.txt"}]));
    assert!(!fixture.repo.path().join(".git/MERGE_HEAD").exists());

    let newer = Uuid::new_v4();
    let client = fixture.pool.get().await?;
    client.execute(
        "INSERT INTO merge_resolutions (id, worktree_id, source_branch, target_branch, status, created_at) \
         SELECT $2, worktree_id, source_branch, target_branch, 'pending', created_at + interval '1 second' \
         FROM merge_resolutions WHERE id = $1",
        &[&fixture.id, &newer],
    ).await?;
    let empty_pending = start(&fixture).await;
    assert_eq!(
        empty_pending["error_code"], "git_execution_unavailable",
        "{empty_pending}"
    );
    client
        .execute(
            "UPDATE merge_resolutions SET status = 'resolved' WHERE id = $1",
            &[&newer],
        )
        .await?;
    let resolved = start(&fixture).await;
    assert_eq!(
        resolved["error_code"], "git_execution_unavailable",
        "{resolved}"
    );
    assert!(!fixture.repo.path().join(".git/MERGE_HEAD").exists());
    Ok(())
}

#[tokio::test]
async fn start_refuses_mutation_and_status_omits_operation_metadata() -> Result<()> {
    let fixture = unstarted().await?;
    let root = fixture.repo.path();
    let response = start(&fixture).await;

    assert_eq!(
        response["error_code"], "git_execution_unavailable",
        "{response}"
    );
    assert!(!root.join(".git/MERGE_HEAD").exists());
    let client = fixture.pool.get().await?;
    let row = client
        .query_one(
            "SELECT git_operation IS NULL AS unbound FROM merge_resolutions WHERE id = $1",
            &[&fixture.id],
        )
        .await?;
    assert!(row.get::<_, bool>("unbound"));
    client
        .execute(
            "UPDATE merge_resolutions SET git_operation = $2 WHERE id = $1",
            &[
                &fixture.id,
                &json!({"attempt_id": Uuid::new_v4().to_string(), "phase": "active"}),
            ],
        )
        .await?;
    let status = merge_status(&fixture.pool, root, &fixture.id.to_string(), false).await;
    assert_eq!(status["success"], true, "{status}");
    assert!(status["resolution"].get("git_operation").is_none());
    Ok(())
}

#[tokio::test]
async fn abort_refuses_legacy_operation_and_preserves_git_state() -> Result<()> {
    let fixture = Fixture::conflicting().await?;
    let root = fixture.repo.path();
    let marker = root.join(".git/MERGE_HEAD");
    let merge_head = fs::read(&marker)?;
    fixture
        .pool
        .get()
        .await?
        .execute(
            "UPDATE merge_resolutions SET status = 'pending' WHERE id = $1",
            &[&fixture.id],
        )
        .await?;

    let response = merge_abort(&fixture.pool, root, &fixture.id.to_string()).await;

    assert_eq!(
        response["error_code"], "git_execution_unavailable",
        "{response}"
    );
    assert_eq!(fs::read(marker)?, merge_head);
    let row = fixture
        .pool
        .get()
        .await?
        .query_one(
            "SELECT status FROM merge_resolutions WHERE id = $1",
            &[&fixture.id],
        )
        .await?;
    assert_eq!(row.get::<_, &str>("status"), "pending");
    Ok(())
}

#[tokio::test]
async fn abort_refuses_even_with_stored_attempt_metadata() -> Result<()> {
    let fixture = Fixture::conflicting().await?;
    let root = fixture.repo.path();
    let marker = root.join(".git/MERGE_HEAD");
    let merge_head = fs::read(&marker)?;
    let operation = json!({"attempt_id": Uuid::new_v4().to_string(), "phase": "aborted"});
    let client = fixture.pool.get().await?;
    client
        .execute(
            "UPDATE merge_resolutions SET status = 'pending', git_operation = $2 WHERE id = $1",
            &[&fixture.id, &operation],
        )
        .await?;

    let response = merge_abort(&fixture.pool, root, &fixture.id.to_string()).await;

    assert_eq!(
        response["error_code"], "git_execution_unavailable",
        "{response}"
    );
    assert_eq!(fs::read(marker)?, merge_head);
    let row = client
        .query_one(
            "SELECT git_operation FROM merge_resolutions WHERE id = $1",
            &[&fixture.id],
        )
        .await?;
    assert_eq!(row.get::<_, serde_json::Value>("git_operation"), operation);
    Ok(())
}

#[tokio::test]
async fn untrusted_git_config_refuses_before_merge_effects() -> Result<()> {
    let fixture = unstarted().await?;
    let root = fixture.repo.path();
    let config = root.join(".git/fixture-config");
    fs::write(&config, "[filter \"fixture\"]\n\trequired = true\n")?;
    git(
        root,
        &["config", "--local", "include.path", "fixture-config"],
        0,
    )?;

    let response = start(&fixture).await;

    assert_eq!(
        response["error_code"], "git_execution_unavailable",
        "{response}"
    );
    assert!(!root.join(".git/MERGE_HEAD").exists());
    let row = fixture
        .pool
        .get()
        .await?
        .query_one(
            "SELECT git_operation IS NULL AS unbound FROM merge_resolutions WHERE id = $1",
            &[&fixture.id],
        )
        .await?;
    assert!(row.get::<_, bool>("unbound"));
    Ok(())
}
