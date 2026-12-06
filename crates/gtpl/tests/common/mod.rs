use gobby_core::postgres_pool::Pool;
use gobby_core::write_fence::WriteFence;
use postgres::Client;

pub fn bind_stale_fence(client: &mut Client, pool: &Pool) {
    let deployment = "template-sync-fence-fixture";
    client
        .execute(
            "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
             VALUES ($1, 2, 'fixture-signing-placeholder')",
            &[&deployment],
        )
        .unwrap();
    pool.rebind_fence(WriteFence::new(deployment, 1));
}
