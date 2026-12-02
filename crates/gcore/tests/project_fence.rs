//! Isolated PostgreSQL checks for the project write fence.

use std::{sync::Arc, time::Duration};

use gobby_core::{
    postgres::connect_readwrite_without_grant,
    postgres_pool::{Pool, PoolSettings},
    project_fence::ProjectWriteFence,
    schema::SchemaRunner,
};
use gobby_test_support::{
    database::{RunDatabase, start_run_database},
    hub_guard::{DbUrlError, check_test_hub, database_url_for_tests},
};
use uuid::Uuid;

const CHECKOUT_BUDGET: Duration = Duration::from_secs(5);

fn fixture() -> anyhow::Result<Option<(RunDatabase, Uuid)>> {
    let url = match database_url_for_tests() {
        Ok(url) => url,
        Err(DbUrlError::Unset) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let database = start_run_database(&guard)?;
    let mut client = connect_readwrite_without_grant(database.url())?;
    SchemaRunner::new(&mut client, "public")?.apply()?;
    let project_id = Uuid::new_v4();
    client.execute(
        "INSERT INTO projects (id, name) VALUES ($1, 'project-fence-test')",
        &[&project_id],
    )?;
    Ok(Some((database, project_id)))
}

fn pool(database: &RunDatabase) -> anyhow::Result<Arc<Pool>> {
    Ok(Arc::new(Pool::build(
        database.url(),
        PoolSettings {
            max_size: 2,
            application_name: format!("gobby-gdaemon-project-fence-{}", Uuid::new_v4().simple()),
            acquire_timeout: CHECKOUT_BUDGET,
        },
    )?))
}

#[tokio::test]
async fn lock_lifecycle_is_safe() -> anyhow::Result<()> {
    let Some((database, project_id)) = tokio::task::spawn_blocking(fixture).await?? else {
        return Ok(());
    };
    let fence = ProjectWriteFence::new(pool(&database)?);
    let observer_pool = pool(&database)?;
    let observer = observer_pool.dedicated_session().await?;
    let project_key = format!("gobby:project-write-fence:v1:project:{project_id}");
    let key_params: &[&(dyn tokio_postgres::types::ToSql + Sync)] = &[&project_key];
    let can_take_exclusive = || async {
        let rows = observer
            .query(
                "SELECT pg_try_advisory_lock(hashtextextended($1, 0))",
                key_params,
            )
            .await?;
        let granted: bool = rows[0].try_get(0)?;
        if granted {
            observer
                .query(
                    "SELECT pg_advisory_unlock(hashtextextended($1, 0))",
                    key_params,
                )
                .await?;
        }
        Ok::<_, anyhow::Error>(granted)
    };
    let granted_during_write = fence.writer(project_id, can_take_exclusive()).await??;
    assert!(
        !granted_during_write,
        "independent purge lock admitted during a project write"
    );
    assert!(
        can_take_exclusive().await?,
        "writer left its project lock held"
    );
    Ok(())
}

#[tokio::test]
async fn small_pool_progress_is_bounded() -> anyhow::Result<()> {
    let Some((database, project_id)) = tokio::task::spawn_blocking(fixture).await?? else {
        return Ok(());
    };
    let pool = pool(&database)?;
    let outer = ProjectWriteFence::new(Arc::clone(&pool));
    let inner = ProjectWriteFence::new(Arc::clone(&pool));
    let probe = outer
        .global_writer(async {
            inner
                .writer(project_id, async {
                    let client = pool.get().await?;
                    Ok::<_, anyhow::Error>(
                        client
                            .query_one("SELECT 1", &[])
                            .await?
                            .try_get::<_, i32>(0)?,
                    )
                })
                .await?
        })
        .await?;
    assert!(
        matches!(probe, Ok(1)),
        "nested ownership must preserve an ordinary query slot: {probe:?}"
    );
    Ok(())
}
