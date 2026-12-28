use std::time::Duration;

use anyhow::Result;
use gobby_core::{
    postgres::connect_readwrite_without_grant,
    postgres_pool::PoolSettings,
    schema::{SchemaRunner, schema_identity},
    write_fence::WriteFence,
};
use gobby_test_support::{
    database::{RunDatabase, start_migrated_run_database},
    hub_guard::{check_test_hub, database_url_for_tests},
};

use super::{
    Candidate, Kind, Pool, Uuid, WriteError, expiry_candidate_is_current,
    missing_candidate_is_current,
};

#[tokio::test]
async fn missing_recheck_rejects_a_matching_deleting_version() -> Result<()> {
    let (_database, pool, candidate) = recheck_fixture("deleting").await?;
    // Use the row's current xmin so the version check cannot mask the status check.
    let eligible = pool
        .fenced_transaction(None, async |tx| {
            missing_candidate_is_current(&pool, tx, &candidate).await
        })
        .await
        .map_err(|error: WriteError| error.0)?;
    assert!(
        !eligible,
        "the locked recheck admitted a recovery reservation"
    );
    Ok(())
}

#[tokio::test]
async fn expiry_recheck_independently_requires_merged_status_and_current_version() -> Result<()> {
    let (_database, pool, mut candidate) = recheck_fixture("active").await?;
    assert!(
        !expiry_recheck(&pool, &candidate).await?,
        "a current active row must be kept"
    );
    let version = pool
        .get()
        .await?
        .query_one(
            "UPDATE worktrees SET status='merged' WHERE id=$1 RETURNING xmin::text",
            &[&candidate.id],
        )
        .await?
        .get(0);
    assert!(
        !expiry_recheck(&pool, &candidate).await?,
        "a stale selection must be kept"
    );
    candidate.version = version;
    assert!(
        expiry_recheck(&pool, &candidate).await?,
        "a current merged row must be eligible"
    );
    Ok(())
}

async fn expiry_recheck(pool: &Pool, candidate: &Candidate) -> Result<bool> {
    pool.fenced_transaction(None, async |tx| {
        expiry_candidate_is_current(pool, tx, candidate).await
    })
    .await
    .map_err(|error: WriteError| error.0.into())
}

async fn recheck_fixture(status: &str) -> Result<(RunDatabase, Pool, Candidate)> {
    let database = tokio::task::spawn_blocking(|| -> Result<_> {
        let url = database_url_for_tests()?;
        let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
        let identity = schema_identity();
        Ok(start_migrated_run_database(
            &guard,
            identity.runner_protocol_version,
            &identity.root_hash,
            |url| {
                let mut client = connect_readwrite_without_grant(url)?;
                SchemaRunner::new(&mut client, "public")?.apply()?;
                Ok(())
            },
        )?)
    })
    .await??;
    let pool = Pool::build(
        database.url(),
        PoolSettings {
            max_size: 3,
            application_name: "gobby-gdaemon-missing-recheck-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?;
    let deployment = "missing-recheck-test";
    let id = Uuid::new_v4();
    let owner = Uuid::new_v4();
    let project = Uuid::new_v4();
    let machine = Uuid::new_v4();
    let root = tempfile::tempdir()?;
    let path = root
        .path()
        .canonicalize()?
        .join("missing")
        .display()
        .to_string();
    let conn = pool.get().await?;
    conn.execute(
        "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
         VALUES ($1, 1, 'synthetic')",
        &[&deployment],
    )
    .await?;
    conn.execute(
        "INSERT INTO users (id, email, name, password_hash)
         VALUES ($1, 'fixture@example.test', 'Fixture', 'synthetic')",
        &[&owner],
    )
    .await?;
    conn.execute(
        "INSERT INTO machines (id, hostname, owner_user_id) VALUES ($1, 'fixture', $2)",
        &[&machine, &owner],
    )
    .await?;
    conn.execute(
        "INSERT INTO projects (id, name) VALUES ($1, 'fixture')",
        &[&project],
    )
    .await?;
    let row = conn
        .query_one(
            "INSERT INTO worktrees
             (id, project_id, machine_id, worktree_path, branch_name, base_branch, status, cleanup_after)
         VALUES ($1, $2, $3, $4, 'fixture', 'main', $5, now() - interval '1 day') RETURNING xmin::text",
            &[&id, &project, &machine, &path, &status],
        )
        .await?;
    drop(conn);
    pool.rebind_fence(WriteFence::new(deployment, 1));
    let candidate = Candidate {
        kind: Kind::Worktree,
        id,
        project,
        machine,
        path,
        source: None,
        branch: Some("fixture".into()),
        version: row.get(0),
        cleanup_after: None,
    };
    Ok((database, pool, candidate))
}
