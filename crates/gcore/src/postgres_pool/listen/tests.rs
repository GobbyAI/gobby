use std::time::Duration;

use anyhow::{Context, Result};
use gobby_test_support::hub_guard::{DbUrlError, database_url_with_env};
use tokio::time::timeout;
use tokio_postgres::NoTls;
use uuid::Uuid;

use super::ListenError;
use crate::postgres_pool::{Pool, PoolSettings};

const DEADLINE: Duration = Duration::from_secs(5);

fn database_url() -> Result<Option<String>> {
    match database_url_with_env(&|name| std::env::var(name).ok()) {
        Ok(url) => Ok(Some(url)),
        Err(DbUrlError::Unset) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn pool(url: &str) -> Result<(Pool, String)> {
    let name = format!("gobby-gdaemon-listen-{}", Uuid::new_v4().simple());
    let pool = Pool::build(
        url,
        PoolSettings {
            max_size: 2,
            application_name: name.clone(),
            acquire_timeout: DEADLINE,
        },
    )?;
    Ok((pool, name))
}

#[tokio::test]
async fn ready_listener_receives_committed_notification_with_full_pool() -> Result<()> {
    let Some(url) = database_url()? else {
        return Ok(());
    };
    let (pool, _) = pool(&url)?;
    let mut sender = pool.get().await?;
    let _other_checkout = pool.get().await?;
    assert_eq!(pool.status().available, 0);

    let channel = format!("Test_{}", Uuid::new_v4().simple());
    let mut listener = pool
        .listen(&channel)
        .await
        .context("LISTEN must acknowledge with every pooled connection checked out")?;

    let transaction = sender.transaction().await?;
    transaction
        .query_one("SELECT pg_notify($1, $2)", &[&channel, &"rolled back"])
        .await?;
    transaction.rollback().await?;
    let transaction = sender.transaction().await?;
    transaction
        .query_one("SELECT pg_notify($1, $2)", &[&channel, &"committed"])
        .await?;
    transaction.commit().await?;

    let notification = timeout(DEADLINE, listener.recv())
        .await?
        .context("listener closed before delivery")?;
    assert_eq!(notification.channel(), channel);
    assert_eq!(notification.payload(), "committed");
    Ok(())
}

#[tokio::test]
async fn listener_ends_on_disconnect_and_drop_releases_the_backend() -> Result<()> {
    let Some(url) = database_url()? else {
        return Ok(());
    };
    let (pool, name) = pool(&url)?;
    let (admin, connection) = tokio_postgres::connect(&url, NoTls).await?;
    tokio::spawn(connection);
    let channel = format!("test_{}", Uuid::new_v4().simple());
    let mut listener = pool
        .listen(&channel)
        .await
        .context("LISTEN must acknowledge before testing connection loss")?;
    let terminated: bool = admin
        .query_one(
            "SELECT pg_terminate_backend(pid, 5000) FROM pg_stat_activity WHERE application_name = $1",
            &[&name],
        )
        .await?
        .try_get(0)?;
    assert!(
        terminated,
        "isolated listener backend must receive termination"
    );
    assert!(timeout(DEADLINE, listener.recv()).await?.is_none());

    let pid: i32 = {
        let _listener = pool.listen(&channel).await?;
        admin
            .query_one(
                "SELECT pid FROM pg_stat_activity WHERE application_name = $1",
                &[&name],
            )
            .await?
            .try_get(0)?
    };

    timeout(DEADLINE, async {
        loop {
            let present = admin
                .query_opt("SELECT 1 FROM pg_stat_activity WHERE pid = $1", &[&pid])
                .await?;
            if present.is_none() {
                return Ok::<_, tokio_postgres::Error>(());
            }
        }
    })
    .await
    .context("dropping the listener must release its dedicated backend")??;
    Ok(())
}

#[tokio::test]
async fn malformed_notification_channel_is_refused() -> Result<()> {
    let Some(url) = database_url()? else {
        return Ok(());
    };
    let (pool, _) = pool(&url)?;
    assert!(matches!(
        pool.listen("bad\"; SELECT 1").await,
        Err(ListenError::InvalidChannel)
    ));
    assert!(matches!(
        pool.listen(&"a".repeat(64)).await,
        Err(ListenError::InvalidChannel)
    ));
    Ok(())
}
