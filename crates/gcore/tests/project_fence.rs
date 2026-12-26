//! Isolated PostgreSQL checks for the project write fence.

use std::{io::Write as _, sync::Arc, time::Duration};

use anyhow::Context;
use gobby_core::{
    postgres::connect_readwrite_without_grant,
    postgres_pool::{Pool, PoolSettings, TransactionError},
    project_fence::{ProjectFenceError, ProjectWriteFence},
    schema::SchemaRunner,
};
use gobby_test_support::{
    database::{RunDatabase, start_run_database},
    hub_guard::{
        DbUrlError, FIXTURE_DATABASE_PREFIX, check_derived_url, check_test_hub,
        database_url_for_tests,
    },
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
    SchemaRunner::new(&mut client, "public")?
        .with_catalog_lock_wait(
            SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
            SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
        )
        .apply()?;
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

#[tokio::test]
async fn cancelled_purge_admission_releases_global_gate_and_pool_slot() -> anyhow::Result<()> {
    let Some((database, project_id)) = tokio::task::spawn_blocking(fixture).await?? else {
        return Ok(());
    };
    let shared_pool = pool(&database)?;
    let holder = shared_pool.dedicated_session().await?;
    let key = format!("gobby:project-write-fence:v1:project:{project_id}");
    holder
        .query(
            "SELECT pg_advisory_lock_shared(hashtextextended($1, 0))",
            &[&key],
        )
        .await?;

    let observer = ProjectWriteFence::new(pool(&database)?);
    let purge_pool = Arc::clone(&shared_pool);
    let mut purge = tokio::spawn(async move {
        ProjectWriteFence::new(purge_pool)
            // Keep the server's drain budget longer than the recovery probe so
            // the probe cannot pass on the server deadline alone.
            .exclusive(project_id, CHECKOUT_BUDGET * 2, async {})
            .await
    });
    let acquire_global = tokio::time::timeout(CHECKOUT_BUDGET, async {
        loop {
            let rows = holder.query(
                "SELECT EXISTS (SELECT 1 FROM pg_locks \
                 WHERE locktype = 'advisory' AND NOT granted \
                   AND database = (SELECT oid FROM pg_database WHERE datname = current_database()))",
                &[],
            ).await?;
            if rows[0].try_get(0)? {
                return Ok::<_, anyhow::Error>(());
            }
            tokio::task::yield_now().await;
        }
    });
    let seen = tokio::select! {
        completed = &mut purge => anyhow::bail!("purge completed while target gate was held: {completed:?}"),
        seen = acquire_global => seen,
    };

    purge.abort();
    assert!(matches!(purge.await, Err(error) if error.is_cancelled()));
    seen??;
    wait_for_global_admission(&observer)
        .await
        .context("cancelled purge kept the global gate blocked by the live project writer")?;
    drop(holder);
    let fence = ProjectWriteFence::new(shared_pool);
    fence.global_writer(async {}).await?;
    Ok(())
}

#[tokio::test]
async fn timed_out_purge_releases_global_gate_before_the_project_writer_finishes()
-> anyhow::Result<()> {
    let Some((database, project_id)) = tokio::task::spawn_blocking(fixture).await?? else {
        return Ok(());
    };
    let shared_pool = pool(&database)?;
    let holder = shared_pool.dedicated_session().await?;
    let key = format!("gobby:project-write-fence:v1:project:{project_id}");
    holder
        .query(
            "SELECT pg_advisory_lock_shared(hashtextextended($1, 0))",
            &[&key],
        )
        .await?;

    let purge = ProjectWriteFence::new(shared_pool);
    let result = purge.exclusive(project_id, CHECKOUT_BUDGET, async {}).await;
    assert!(matches!(result, Err(ProjectFenceError::DrainTimeout(id)) if id == project_id));
    let observer = ProjectWriteFence::new(pool(&database)?);
    wait_for_global_admission(&observer)
        .await
        .context("timed-out purge kept the global gate blocked by the live project writer")?;
    drop(holder);
    Ok(())
}

async fn wait_for_global_admission(fence: &ProjectWriteFence) -> anyhow::Result<()> {
    tokio::time::timeout(CHECKOUT_BUDGET, async {
        loop {
            match fence.global_writer(async {}).await {
                Err(ProjectFenceError::Busy) => tokio::task::yield_now().await,
                result => return result,
            }
        }
    })
    .await??;
    Ok(())
}

#[tokio::test]
async fn shared_transaction_waits_for_a_global_drain_and_then_runs() -> anyhow::Result<()> {
    let (database, project_id) = tokio::task::spawn_blocking(fixture)
        .await??
        .context("isolated test hub required")?;
    let purge_pool = pool(&database)?;
    let writer = ProjectWriteFence::new(pool(&database)?);
    let other_project = Uuid::new_v4();
    let registration = ProjectWriteFence::new(Arc::clone(&purge_pool))
        .exclusive(project_id, CHECKOUT_BUDGET, async {
            let mut registration = tokio::spawn(async move {
                writer
                    .shared_transaction(other_project, CHECKOUT_BUDGET, async |tx| {
                        let row = tx.query_one("SELECT 1", &[]).await?;
                        row.try_get::<_, i32>(0).map_err(anyhow::Error::from)
                    })
                    .await
            });
            let observer = purge_pool.get().await?;
            tokio::select! {
                early = &mut registration => anyhow::bail!("shared transaction finished before the global drain released: {early:?}"),
                observed = tokio::time::timeout(CHECKOUT_BUDGET, async {
                    loop {
                        let waiting: bool = observer
                            .query_one(
                                "SELECT EXISTS (SELECT 1 FROM pg_locks
                                  WHERE locktype = 'advisory' AND NOT granted
                                    AND database = (SELECT oid FROM pg_database
                                                    WHERE datname = current_database()))",
                                &[],
                            )
                            .await?
                            .try_get(0)?;
                        if waiting {
                            break Ok::<_, anyhow::Error>(());
                        }
                    }
                }) => observed.context("shared transaction did not reach the held fence")??,
            }
            Ok(registration)
        })
        .await??;

    assert_eq!(
        tokio::time::timeout(CHECKOUT_BUDGET, registration).await???,
        1
    );
    Ok(())
}

#[tokio::test]
async fn shared_transaction_times_out_at_the_project_fence() -> anyhow::Result<()> {
    let (database, project_id) = tokio::task::spawn_blocking(fixture)
        .await??
        .context("isolated test hub required")?;
    let purge_pool = pool(&database)?;
    let holder = purge_pool.dedicated_session().await?;
    let key = format!("gobby:project-write-fence:v1:project:{project_id}");
    holder
        .query("SELECT pg_advisory_lock(hashtextextended($1, 0))", &[&key])
        .await?;
    let writer = ProjectWriteFence::new(pool(&database)?);
    let result = writer
        .shared_transaction(
            project_id,
            Duration::from_millis(50),
            async |_| -> anyhow::Result<()> {
                panic!("transaction callback ran under a conflicting advisory lock")
            },
        )
        .await;
    let error = result.expect_err("caller wait bound cancels the blocked acquisition");
    assert!(matches!(
        error.downcast_ref::<TransactionError>(),
        Some(TransactionError::Server(error))
            if error.code() == Some(&tokio_postgres::error::SqlState::QUERY_CANCELED)
    ));
    writer
        .exclusive(Uuid::new_v4(), CHECKOUT_BUDGET, async {})
        .await
        .context("timed-out transaction kept its global shared lock")?;
    drop(holder);
    writer
        .shared_transaction(project_id, CHECKOUT_BUDGET, async |_| {
            Ok::<_, anyhow::Error>(())
        })
        .await
}

#[tokio::test]
async fn two_shared_transactions_hold_the_same_project_fence_together() -> anyhow::Result<()> {
    let (database, project_id) = tokio::task::spawn_blocking(fixture)
        .await??
        .context("isolated test hub required")?;
    let first = ProjectWriteFence::new(pool(&database)?);
    let second = ProjectWriteFence::new(pool(&database)?);
    let rendezvous = tokio::sync::Barrier::new(2);
    tokio::time::timeout(CHECKOUT_BUDGET, async {
        tokio::try_join!(
            first.shared_transaction(project_id, CHECKOUT_BUDGET, async |_| {
                rendezvous.wait().await;
                Ok::<_, anyhow::Error>(())
            }),
            second.shared_transaction(project_id, CHECKOUT_BUDGET, async |_| {
                rendezvous.wait().await;
                Ok::<_, anyhow::Error>(())
            }),
        )
    })
    .await
    .context("same-project sharers did not enter together")??;
    Ok(())
}

// Executed by the prepared Python integration suite against its own isolated hub.
#[tokio::test]
async fn python_probe_gate() -> anyhow::Result<()> {
    let mode = match std::env::var("GOBBY_FENCE_TEST_MODE") {
        Ok(mode) => mode,
        Err(std::env::VarError::NotPresent) => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let database_url = std::env::var("GOBBY_FENCE_TEST_DSN")?;
    let database_name = std::env::var("GOBBY_FENCE_TEST_DATABASE")?;
    anyhow::ensure!(database_name.starts_with(FIXTURE_DATABASE_PREFIX));
    check_derived_url(&database_url, &database_name, None)?;
    let project_id = std::env::var("GOBBY_FENCE_TEST_PROJECT")?.parse()?;
    let pool = Arc::new(Pool::build(
        &database_url,
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-project-fence-python-probe".to_owned(),
            acquire_timeout: CHECKOUT_BUDGET,
        },
    )?);
    let fence = ProjectWriteFence::new(pool);
    match mode.as_str() {
        "writer" => match fence.writer(project_id, async {}).await {
            Ok(()) => println!("project fence admitted"),
            Err(ProjectFenceError::Busy) => println!("project fence refused"),
            Err(error) => return Err(error.into()),
        },
        "exclusive" => {
            fence
                .exclusive(project_id, CHECKOUT_BUDGET, async {
                    println!("project fence admitted");
                    std::io::stdout().flush()?;
                    tokio::task::spawn_blocking(|| std::io::stdin().read_line(&mut String::new()))
                        .await??;
                    Ok::<(), anyhow::Error>(())
                })
                .await??;
        }
        _ => anyhow::bail!("unknown project fence probe mode"),
    }
    Ok(())
}
