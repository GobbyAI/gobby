use std::{sync::Arc, time::Duration};

use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::write_fence::WriteFence;

use super::{KeyResolver, PostgresKeyResolver};
use crate::hook_handlers::test_support::with_hook_database_on_prepared;

const TOKEN: &str = "key-usage-fence-fixture";
const KEY_HASH: &str = "key-usage-fixture-hash";

fn seed(url: &str) -> anyhow::Result<()> {
    let mut db = connect_readwrite_without_grant(url)?;
    db.execute(
        "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
         VALUES ($1, 2, 'fixture')",
        &[&TOKEN],
    )?;
    db.execute(
        "WITH fixture_user AS (
            INSERT INTO users (id, email, name, password_hash)
            VALUES (gen_random_uuid(), 'usage@example.test', 'Fixture', 'fixture')
            RETURNING id
         ), fixture_machine AS (
            INSERT INTO machines (id, hostname, owner_user_id)
            SELECT gen_random_uuid(), 'usage-fixture', id FROM fixture_user
            RETURNING id, owner_user_id
         )
         INSERT INTO api_keys (id, user_id, machine_id, key_hash, key_hint, label)
         SELECT gen_random_uuid(), owner_user_id, id, $1, 'fixture', 'fixture'
         FROM fixture_machine",
        &[&KEY_HASH],
    )?;
    Ok(())
}

async fn usage_updated(resolver: &PostgresKeyResolver) -> anyhow::Result<bool> {
    let _settled =
        tokio::time::timeout(Duration::from_secs(3), resolver.touch_permit.acquire()).await??;
    Ok(resolver
        .pool
        .get()
        .await?
        .query_one(
            "SELECT last_used_at IS NOT NULL FROM api_keys WHERE key_hash = $1",
            &[&KEY_HASH],
        )
        .await?
        .get(0))
}

#[test]
fn usage_update_keeps_its_fence_while_login_reads_fresh() -> anyhow::Result<()> {
    with_hook_database_on_prepared(
        &mut tokio::runtime::Builder::new_current_thread(),
        seed,
        async |pool| {
            let resolver = || PostgresKeyResolver::new(Arc::clone(&pool));

            pool.rebind_fence(WriteFence::new(TOKEN, 1));
            let superseded = resolver();
            assert!(superseded.resolve(KEY_HASH).await?.is_some());
            assert!(!usage_updated(&superseded).await?);

            pool.revoke_fence();
            let revoked = resolver();
            assert!(revoked.resolve(KEY_HASH).await?.is_some());
            assert!(!usage_updated(&revoked).await?);

            pool.rebind_fence(WriteFence::new(TOKEN, 2));
            let queued = resolver();
            assert!(queued.resolve(KEY_HASH).await?.is_some());
            // The current-thread runtime has not polled the spawned update yet.
            pool.revoke_fence();
            pool.rebind_fence(WriteFence::new(TOKEN, 2));
            assert!(!usage_updated(&queued).await?);

            let current = resolver();
            assert!(current.resolve(KEY_HASH).await?.is_some());
            assert!(usage_updated(&current).await?);
            Ok(())
        },
    )
}
