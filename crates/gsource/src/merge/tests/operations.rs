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

async fn fresh() -> Result<Fixture> {
    fresh_from(divergent_checkout).await
}

pub(super) async fn fresh_from(
    checkout: impl FnOnce() -> Result<TempDir> + Send + 'static,
) -> Result<Fixture> {
    let fixture = Fixture::open(checkout).await?;
    fixture
        .pool
        .get()
        .await?
        .execute(
            "DELETE FROM merge_resolutions WHERE id = $1",
            &[&fixture.id],
        )
        .await?;
    Ok(fixture)
}

pub(super) async fn start_main(fixture: &Fixture) -> Value {
    super::super::operation::start(
        &fixture.pool,
        &fixture
            .repo
            .path()
            .canonicalize()
            .expect("fixture checkout"),
        fixture.project,
        fixture.worktree,
        "main",
        "topic",
        "auto",
        None,
        None,
    )
    .await
}

async fn resolution_snapshot(fixture: &Fixture, id: &str) -> Result<Value> {
    let row = fixture.pool.get().await?.query_one(
        "SELECT jsonb_build_object('resolution',to_jsonb(r),'conflicts',
            (SELECT jsonb_agg(to_jsonb(c) ORDER BY c.id) FROM merge_conflicts c WHERE c.resolution_id=r.id))
         FROM merge_resolutions r WHERE id=$1",
        &[&Uuid::parse_str(id)?],
    ).await?;
    Ok(row.get(0))
}

pub(super) fn oid(root: &Path, reference: &str) -> Result<String> {
    let args = [OsString::from("rev-parse"), OsString::from(reference)];
    let output = run_git(root, &args, None, TIMEOUT)?;
    ensure!(output.status == GitExit::Code(0), "fixture ref {reference}");
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

#[tokio::test]
async fn fresh_conflict_reuses_exact_operation_then_aborts_only_that_merge() -> Result<()> {
    let fixture = fresh().await?;
    let root = fixture.repo.path();
    let path = root.join("conflict.txt");
    let marker = root.join(".git/MERGE_HEAD");
    let original = fs::read(&path)?;
    let response = start_main(&fixture).await;
    assert_eq!(response["success"], false, "{response}");
    assert_eq!(
        response["conflicts"],
        json!([{"file": "conflict.txt"}]),
        "{response}"
    );
    assert_eq!(response["needs_human_review"], true);
    let id = response["resolution_id"]
        .as_str()
        .expect("persisted resolution");
    let merge_head = fs::read(&marker)?;
    let conflict = fs::read(&path)?;
    assert_ne!(conflict, original);
    let stored = resolution_snapshot(&fixture, id).await?;
    let operation = &stored["resolution"]["git_operation"];
    assert_eq!(operation["phase"], "active");
    assert_eq!(operation["head"], oid(root, "HEAD")?);
    assert_eq!(operation["target"], oid(root, "topic")?);
    assert_eq!(operation["branch"], "main");
    assert_eq!(operation["worktree_id"], fixture.worktree.to_string());
    assert!(
        operation["attempt_id"]
            .as_str()
            .is_some_and(|s| Uuid::parse_str(s).is_ok())
    );
    let index = fs::read(root.join(".git/index"))?;
    let reused = start_main(&fixture).await;
    assert_eq!(reused["reused_resolution"], true, "{reused}");
    assert_eq!(reused["resolution_id"], id);
    assert_eq!(fs::read(&path)?, conflict);

    fs::write(&marker, fs::read(root.join(".git/refs/heads/main"))?)?;
    let foreign = fs::read(&marker)?;
    let refused =
        super::super::operation::abort(&fixture.pool, &root.canonicalize()?, id, None).await;
    assert_eq!(refused["success"], false, "{refused}");
    assert!(refused["error_code"].is_string(), "{refused}");
    assert_eq!(fs::read(&marker)?, foreign);
    assert_eq!(fs::read(&path)?, conflict);
    let stale = start_main(&fixture).await;
    assert_eq!(stale["success"], false, "{stale}");
    assert!(stale["error_code"].is_string(), "{stale}");
    assert!(stale.get("reused_resolution").is_none());
    assert_eq!(resolution_snapshot(&fixture, id).await?, stored);
    assert_eq!(fs::read(root.join(".git/index"))?, index);

    fs::write(&marker, merge_head)?;
    let aborted =
        super::super::operation::abort(&fixture.pool, &root.canonicalize()?, id, None).await;
    assert_eq!(aborted["success"], true, "{aborted}");
    assert_eq!(fs::read(&path)?, original);
    assert!(!marker.exists());
    let status = merge_status(&fixture.pool, root, id, false).await;
    assert_eq!(status["success"], false, "{status}");
    Ok(())
}

#[tokio::test]
async fn fresh_start_refuses_an_unrelated_active_merge_without_adopting_it() -> Result<()> {
    let fixture = fresh().await?;
    let root = fixture.repo.path();
    git(root, &["merge", "topic"], 1)?;
    let marker = root.join(".git/MERGE_HEAD");
    let head = fs::read(&marker)?;
    let conflict = fs::read(root.join("conflict.txt"))?;
    let refused = start_main(&fixture).await;
    assert_eq!(refused["success"], false, "{refused}");
    assert!(refused["error_code"].is_string(), "{refused}");
    assert_eq!(fs::read(marker)?, head);
    assert_eq!(fs::read(root.join("conflict.txt"))?, conflict);
    let row = fixture
        .pool
        .get()
        .await?
        .query_one(
            "SELECT count(*) FROM merge_resolutions WHERE worktree_id = $1",
            &[&fixture.worktree],
        )
        .await?;
    assert_eq!(row.get::<_, i64>(0), 0);
    Ok(())
}

#[tokio::test]
async fn fresh_clean_start_records_the_merged_target_and_reuses_it() -> Result<()> {
    let fixture = fresh().await?;
    let root = fixture.repo.path();
    git(root, &["switch", "topic"], 0)?;
    git(root, &["restore", "--source=main", "conflict.txt"], 0)?;
    fs::write(root.join("incoming.txt"), "incoming\n")?;
    git(root, &["add", "incoming.txt", "conflict.txt"], 0)?;
    git(root, &["commit", "-m", "clean target"], 0)?;
    git(root, &["switch", "main"], 0)?;
    let original = oid(root, "HEAD")?;
    let started = start_main(&fixture).await;
    assert_eq!(started["success"], true, "{started}");
    assert_eq!(started["tier"], "git_auto");
    assert_eq!(oid(root, "HEAD")?, original);
    assert_eq!(oid(root, "MERGE_HEAD")?, oid(root, "topic")?);
    assert_eq!(oid(root, "ORIG_HEAD")?, original);
    git(
        root,
        &["diff", "--cached", "--quiet", "--", "incoming.txt"],
        1,
    )?;
    assert_eq!(fs::read_to_string(root.join("incoming.txt"))?, "incoming\n");
    let reused = start_main(&fixture).await;
    assert_eq!(reused["success"], true, "{reused}");
    assert_eq!(reused["reused_resolution"], true);
    assert_eq!(reused["resolution_id"], started["resolution_id"]);
    Ok(())
}

#[tokio::test]
async fn stale_operation_refuses_changed_branch_target_index_and_checkout() -> Result<()> {
    let fixture = fresh().await?;
    let root = fixture.repo.path();
    let started = start_main(&fixture).await;
    let id = started["resolution_id"].as_str().expect("started merge");
    let stored = resolution_snapshot(&fixture, id).await?;
    let head = root.join(".git/HEAD");
    let target = root.join(".git/refs/heads/topic");
    let index = root.join(".git/index");
    let marker = root.join(".git/MERGE_HEAD");
    let conflict = fs::read(root.join("conflict.txt"))?;
    let original_marker = fs::read(&marker)?;
    let original_head = fs::read(&head)?;
    let original_target = fs::read(&target)?;
    let original_index = fs::read(&index)?;
    git(root, &["branch", "other", "HEAD"], 0)?;
    for (path, replacement) in [
        (&head, b"ref: refs/heads/other\n".to_vec()),
        (&target, fs::read(root.join(".git/refs/heads/main"))?),
        (&index, {
            git(root, &["add", "conflict.txt"], 0)?;
            fs::read(&index)?
        }),
    ] {
        fs::write(&index, &original_index)?;
        let original = fs::read(path)?;
        fs::write(path, &replacement)?;
        let refused = merge_abort(&fixture.pool, root, id).await;
        assert_eq!(refused["success"], false, "{refused}");
        assert!(refused["error_code"].is_string(), "{refused}");
        assert_eq!(fs::read(path)?, replacement);
        assert_eq!(fs::read(&marker)?, original_marker);
        assert_eq!(fs::read(root.join("conflict.txt"))?, conflict);
        assert_eq!(resolution_snapshot(&fixture, id).await?, stored);
        fs::write(path, original)?;
    }
    assert_eq!(fs::read(&head)?, original_head);
    assert_eq!(fs::read(&target)?, original_target);
    assert_eq!(fs::read(&index)?, original_index);
    let other = conflict_checkout()?;
    let other_index = fs::read(other.path().join(".git/index"))?;
    let refused = merge_abort(&fixture.pool, other.path(), id).await;
    assert_eq!(refused["success"], false, "{refused}");
    assert!(refused["error_code"].is_string(), "{refused}");
    assert_eq!(fs::read(other.path().join(".git/index"))?, other_index);
    assert_eq!(resolution_snapshot(&fixture, id).await?, stored);
    Ok(())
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
                &json!({"attempt_id": Uuid::new_v4().to_string(), "phase": "complete"}),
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
