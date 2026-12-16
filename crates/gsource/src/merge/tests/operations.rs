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
    Ok(())
}

#[tokio::test]
async fn start_persists_attempt_before_git_and_corroborates_the_marker() -> Result<()> {
    let fixture = unstarted().await?;
    let root = fixture.repo.path();
    fixture.ddl(
        "ALTER TABLE merge_resolutions ADD CONSTRAINT fixture_refuse_operation CHECK (git_operation IS NULL)",
    ).await?;

    let denied = start(&fixture).await;

    assert_eq!(denied["success"], false);
    assert!(!root.join(".git/MERGE_HEAD").exists());
    fixture
        .ddl("ALTER TABLE merge_resolutions DROP CONSTRAINT fixture_refuse_operation")
        .await?;

    let response = start(&fixture).await;

    assert_eq!(
        response["resolution_id"],
        fixture.id.to_string(),
        "{response}"
    );
    assert_eq!(response["conflicts"], json!([{"file": "conflict.txt"}]));
    let row = fixture
        .pool
        .get()
        .await?
        .query_one(
            "SELECT git_operation FROM merge_resolutions WHERE id = $1",
            &[&fixture.id],
        )
        .await?;
    let operation = row.get::<_, serde_json::Value>("git_operation");
    assert_eq!(operation["phase"], "active");
    let attempt = operation["attempt_id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing attempt id"))?;
    Uuid::parse_str(attempt)?;
    assert!(fs::read_to_string(root.join(".git/MERGE_MSG"))?.contains(attempt));
    let status = merge_status(&fixture.pool, root, &fixture.id.to_string(), false).await;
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
        response["error_code"], "merge_operation_unverified",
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
async fn abort_retry_deletes_only_and_preserves_replacement_merge() -> Result<()> {
    let fixture = unstarted().await?;
    let root = fixture.repo.path();
    let id = fixture.id.to_string();
    let started = start(&fixture).await;
    assert_eq!(started["resolution_id"], id, "{started}");
    fixture.ddl(
        "CREATE FUNCTION fixture_refuse_delete() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NULL; END;';
         CREATE TRIGGER fixture_refuse_delete BEFORE DELETE ON merge_resolutions FOR EACH ROW EXECUTE FUNCTION fixture_refuse_delete();",
    ).await?;

    let failed = merge_abort(&fixture.pool, root, &id).await;

    assert_eq!(failed["error"], "Failed to abort merge", "{failed}");
    assert!(!root.join(".git/MERGE_HEAD").exists());
    let row = fixture
        .pool
        .get()
        .await?
        .query_one(
            "SELECT git_operation->>'phase' AS phase FROM merge_resolutions WHERE id = $1",
            &[&fixture.id],
        )
        .await?;
    assert_eq!(row.get::<_, &str>("phase"), "aborted");
    fixture
        .ddl("DROP TRIGGER fixture_refuse_delete ON merge_resolutions")
        .await?;
    git(root, &["merge", "topic"], 1)?;
    let replacement = fs::read(root.join(".git/MERGE_MSG"))?;

    let retried = merge_abort(&fixture.pool, root, &id).await;

    assert_eq!(retried["success"], true, "{retried}");
    assert_eq!(fs::read(root.join(".git/MERGE_MSG"))?, replacement);
    assert!(root.join(".git/MERGE_HEAD").is_file());
    assert!(
        fixture
            .pool
            .get()
            .await?
            .query_opt(
                "SELECT id FROM merge_resolutions WHERE id = $1",
                &[&fixture.id]
            )
            .await?
            .is_none()
    );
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

    assert_eq!(response["error_code"], "untrusted_git_config", "{response}");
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
