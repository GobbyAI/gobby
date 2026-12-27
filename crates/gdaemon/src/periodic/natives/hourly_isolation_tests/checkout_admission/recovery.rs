use gobby_agents::recovery::recover_deleting;

use super::*;

#[tokio::test]
async fn recovery_keeps_an_ambiguous_ref_and_finishes_a_python_retirement() -> Result<()> {
    let fixture = Fixture::new().await?;
    fixture.source_checkout().await?;
    let complete = fixture.checkout(Kind::Worktree, "complete-retirement")?;
    let ambiguous = fixture.checkout(Kind::Worktree, "ambiguous-retirement")?;
    let complete_id = fixture
        .register_expired(Kind::Worktree, "complete-retirement", &complete)
        .await?;
    let ambiguous_id = fixture
        .register_expired(Kind::Worktree, "ambiguous-retirement", &ambiguous)
        .await?;
    let conn = fixture.pool.get().await?;
    conn.execute(
        "UPDATE worktrees SET status = 'deleting', created_at = CASE WHEN id = $1
            THEN '2020-01-02'::timestamptz ELSE '2020-01-01'::timestamptz END WHERE id IN ($1, $2)",
        &[&ambiguous_id, &complete_id],
    )
    .await?;
    drop(conn);

    for tree in [&complete, &ambiguous] {
        git(&fixture.source, &["worktree", "remove", path(tree)?])?;
    }
    git(
        &fixture.source,
        &["branch", "--delete", "complete-retirement"],
    )?;
    git(
        &fixture.source,
        &[
            "commit",
            "--allow-empty",
            "-m",
            "advance base after interruption",
        ],
    )?;
    git(
        &fixture.source,
        &["branch", "--force", "ambiguous-retirement", "main"],
    )?;

    let report = recover_deleting(&fixture.family).await;
    assert_eq!(report.attempted, 2);
    assert_eq!(report.completed, 1);
    assert_eq!(
        fixture.rows(Kind::Worktree).await?,
        BTreeSet::from([ambiguous_id])
    );
    git(
        &fixture.source,
        &[
            "show-ref",
            "--verify",
            "--quiet",
            "refs/heads/ambiguous-retirement",
        ],
    )?;
    fixture.run(MISSING_RECORDS).await?;
    assert_eq!(
        fixture.rows(Kind::Worktree).await?,
        BTreeSet::from([ambiguous_id])
    );
    Ok(())
}
