mod support;

use std::time::Duration;

use anyhow::Result;
use gobby_core::postgres_pool::{Pool, PoolSettings, TransactionError};
use gobby_core::write_fence::WriteFence;
use gobby_tasks::write::WriteError;
use gobby_tasks::write::dispatch_mutex::clear_dispatch_mutex_by_run;
use serde_json::{Value, json};
use tokio_postgres::Client;
use uuid::Uuid;

use support::{BLOCKED, BLOCKER, CHILD, ROOT, with_database_url};

const FENCE: &str = "task-dispatch-mutex-test";
const RUN_A: &str = "40000000-0000-4000-8000-00000000000a";
const RUN_B: &str = "40000000-0000-4000-8000-00000000000b";
const RUN_UNKNOWN: &str = "40000000-0000-4000-8000-0000000000ff";

/// Two leases for run A, one for run B and one with no run, each on its own task.
async fn seed_leases(client: &Client) -> Result<()> {
    let leases = [
        (ROOT, Some(RUN_A), "holder-root"),
        (CHILD, Some(RUN_A), "holder-child"),
        (BLOCKED, Some(RUN_B), "holder-blocked"),
        (BLOCKER, None, "holder-blocker"),
    ];
    for (task, run, holder) in leases {
        client
            .execute(
                "INSERT INTO task_dispatch_mutex
                    (task_id, lease_until, lease_holder, run_id, action_kind, updated_at)
                 VALUES ($1::text::uuid, TIMESTAMPTZ '2026-12-15 12:00:00+00', $2,
                    $3::text::uuid, 'spawn', TIMESTAMPTZ '2026-12-15 11:00:00+00')",
                &[&task, &holder, &run],
            )
            .await?;
    }
    Ok(())
}

/// Every lease row, ordered by task.
async fn leases(client: &Client) -> Result<Value> {
    Ok(client
        .query_one(
            "SELECT COALESCE(jsonb_agg(to_jsonb(m) ORDER BY m.task_id), '[]'::jsonb)
             FROM task_dispatch_mutex m",
            &[],
        )
        .await?
        .get(0))
}

fn without_run(snapshot: &Value, run: &str) -> Value {
    let rows = snapshot.as_array().expect("lease snapshot array");
    Value::Array(
        rows.iter()
            .filter(|row| row["run_id"] != json!(run))
            .cloned()
            .collect(),
    )
}

async fn armed_pool(client: &Client, url: &str) -> Result<Pool> {
    client
        .execute(
            "INSERT INTO deployment_runtime(deployment_token, fencing_epoch, grant_signing_secret)
             VALUES ($1, 1, 'fixture')",
            &[&FENCE],
        )
        .await?;
    Ok(unarmed_pool(url)?.with_fence(WriteFence::new(FENCE, 1)))
}

fn unarmed_pool(url: &str) -> Result<Pool> {
    Ok(Pool::build(
        url,
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-dispatch-mutex-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?)
}

#[test]
fn clearing_a_run_deletes_only_its_leases() -> Result<()> {
    with_database_url(async |client, url| {
        seed_leases(&client).await?;
        let pool = armed_pool(&client, &url).await?;
        let before = leases(&client).await?;
        assert_eq!(before.as_array().map(Vec::len), Some(4));
        let cleared = clear_dispatch_mutex_by_run(&pool, RUN_A.parse()?).await;
        assert!(cleared.is_ok(), "clear must succeed: {cleared:?}");
        assert_eq!(cleared?, 2);
        let after = leases(&client).await?;
        assert_eq!(after, without_run(&before, RUN_A));
        assert_eq!(after.as_array().map(Vec::len), Some(2));
        Ok(())
    })
}

#[test]
fn clearing_a_run_twice_deletes_nothing_the_second_time() -> Result<()> {
    with_database_url(async |client, url| {
        seed_leases(&client).await?;
        let pool = armed_pool(&client, &url).await?;
        let before = leases(&client).await?;
        let run: Uuid = RUN_A.parse()?;
        let first = clear_dispatch_mutex_by_run(&pool, run).await;
        assert!(first.is_ok(), "first clear must succeed: {first:?}");
        assert_eq!(first?, 2);
        let cleared = leases(&client).await?;
        assert_eq!(cleared, without_run(&before, RUN_A));
        assert_eq!(clear_dispatch_mutex_by_run(&pool, run).await?, 0);
        assert_eq!(leases(&client).await?, cleared);
        Ok(())
    })
}

#[test]
fn clearing_an_unknown_run_deletes_nothing() -> Result<()> {
    with_database_url(async |client, url| {
        seed_leases(&client).await?;
        let pool = armed_pool(&client, &url).await?;
        let before = leases(&client).await?;
        let cleared = clear_dispatch_mutex_by_run(&pool, RUN_UNKNOWN.parse()?).await;
        assert!(cleared.is_ok(), "clear must succeed: {cleared:?}");
        assert_eq!(cleared?, 0);
        assert_eq!(leases(&client).await?, before);
        Ok(())
    })
}

#[test]
fn an_unarmed_pool_is_refused_and_deletes_nothing() -> Result<()> {
    with_database_url(async |client, url| {
        seed_leases(&client).await?;
        let pool = unarmed_pool(&url)?;
        let before = leases(&client).await?;
        let refused = clear_dispatch_mutex_by_run(&pool, RUN_A.parse()?).await;
        assert!(
            matches!(
                refused,
                Err(WriteError::Transaction(TransactionError::Unfenced))
            ),
            "an unarmed pool must refuse as Unfenced: {refused:?}"
        );
        assert_eq!(leases(&client).await?, before);
        Ok(())
    })
}
