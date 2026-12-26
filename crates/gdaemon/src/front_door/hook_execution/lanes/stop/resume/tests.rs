use std::time::Duration;

use gobby_core::{
    postgres::connect_readwrite_without_grant,
    postgres_pool::PoolSettings,
    schema::{SchemaRunner, schema_identity},
    write_fence::WriteFence,
};
use gobby_test_support::{
    database::start_migrated_run_database,
    hub_guard::{check_test_hub, database_url_for_tests},
};
use serde_json::json;
use tokio::{sync::watch, time::Instant};

use super::*;
use crate::hook_resume_finalize::seed_resume_worker_test;
use crate::lifecycle::worker_ops::tests::{Answer, rig};

#[test]
fn queued_provider_resume_keeps_its_row_on_lease_loss() -> anyhow::Result<()> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let identity = schema_identity();
    let database = start_migrated_run_database(
        &guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |url| {
            let mut client = connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut client, "public")?.apply()?;
            Ok(())
        },
    )?;
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Arc::new(Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 3,
                    application_name: "gobby-gdaemon-test-provider-resume-lease".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?);
            let session_id = seed_resume_worker_test(&pool).await?;
            let owner = pool.get().await?;
            let token = "provider-resume-fixture";
            owner
                .execute(
                    "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
                     VALUES ($1, 1, 'fixture-signing-placeholder')",
                    &[&token],
                )
                .await?;
            let fence = WriteFence::new(token, 1);
            pool.rebind_fence(fence.clone());

            let rig = rig([
                Answer::Held(json!("probe")),
                Answer::Reply(json!({"status": "capacity"})),
            ]);
            let (_attached, current) = watch::channel(Some(rig.ops.clone()));
            let ops = WorkerOps::new(current);
            let resume = WorkerResume::new(pool, ops);
            let probe = rig.ops.invoke("probe.hold", json!({}), Instant::now() + Duration::from_secs(30));
            tokio::pin!(probe);
            tokio::select! {
                _ = &mut probe => anyhow::bail!("probe should be holding the exchange"),
                () = wait_until(|| rig.worker.ops() == ["probe.hold"]) => {}
            }

            let wake = resume.resume(ProviderErrorResume {
                session_id,
                generation: 7,
                attempts: 2,
                error_type: "fixture-error",
                prompt: "Resume the interrupted work.",
            });
            tokio::pin!(wake);
            tokio::select! {
                _ = &mut wake => anyhow::bail!("the persisted resume should be waiting to wake"),
                () = wait_until(|| rig.queued_requests() == 1) => {}
            }
            fence.mark_lost();
            rig.worker.release();
            assert_eq!(probe.await, Ok(json!("probe")));
            assert!(matches!(wake.await, WakeOutcome::Failed));

            let rows = owner
                .query(
                    "SELECT delivered_at IS NULL FROM inter_session_messages
                     WHERE to_session = $1 AND message_type = 'provider_error_resume'
                       AND metadata_json ->> 'completion_id' = 'provider-error:7:2'",
                    &[&session_id],
                )
                .await?;
            assert_eq!(rows.len(), 1, "the admitted resume row must stay recoverable");
            assert!(rows[0].get::<_, bool>(0));
            assert_eq!(rig.worker.ops(), ["probe.hold"]);
            Ok(())
        });
    database.teardown()?;
    result
}

async fn wait_until(mut ready: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !ready() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("fixture should reach the expected worker admission state");
}
