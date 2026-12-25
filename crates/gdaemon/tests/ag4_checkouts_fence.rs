//! Rotate the isolated hub's epoch without revoking the serve pool's local binding.
use anyhow::Result;
use gobby_core::{postgres_pool::Pool, write_fence::WriteFence};
use gobby_test_support::database::RunDatabase;
use tokio_postgres::{Client, NoTls};

const TOKEN: &str = "checkoutfence001";

pub(crate) async fn arm(database: &RunDatabase, pool: &Pool) -> Result<Client> {
    let (owner, connection) = tokio_postgres::connect(database.url(), NoTls).await?;
    tokio::spawn(connection);
    owner
        .execute(
            "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
         VALUES ($1, 1, 'fixture-signing-placeholder')",
            &[&TOKEN],
        )
        .await?;
    pool.rebind_fence(WriteFence::new(TOKEN, 1));
    Ok(owner)
}

pub(crate) async fn rotate(owner: &Client) -> Result<()> {
    let changed = owner.execute(
        "UPDATE deployment_runtime SET fencing_epoch=2 WHERE deployment_token=$1 AND fencing_epoch=1",
        &[&TOKEN],
    ).await?;
    assert_eq!(changed, 1);
    Ok(())
}
