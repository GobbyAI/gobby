mod support;

use std::time::Duration;

use anyhow::Result;
use chrono::{DateTime, TimeDelta, Utc};
use gobby_core::postgres_pool::{Pool, PoolSettings, TransactionError};
use gobby_core::session_variables::SessionVariableMutation;
use gobby_core::write_fence::WriteFence;
use gobby_tasks::write::WriteError;
use gobby_tasks::write::dispatch_mutex::{
    DispatchLease, DispatchLeaseHeld, acquire_dispatch_lease_in, clear_dispatch_mutex_by_run,
};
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

// `acquire_dispatch_lease_in` (RED 3983): Python's `acquire_mutex`
// (`storage/tasks/_dispatch_mutex.py:79-124`) with the run given up front, in the caller's
// transaction. Each test seeds by SQL, so its one acquire is the line under test.

/// The spawn attempt that asks for the lease.
const HOLDER: &str = "spawn-agent:attempt-1";
/// Another spawn attempt.
const OTHER_HOLDER: &str = "spawn-agent:attempt-2";
const SPAWN: &str = "spawn_agent";
const TTL_SECONDS: i64 = 600;

/// The caller's clock, with microseconds so a truncation shows.
fn now() -> Result<DateTime<Utc>> {
    Ok(DateTime::parse_from_rfc3339("2026-12-16T12:00:00.123456Z")?.with_timezone(&Utc))
}

fn ttl() -> TimeDelta {
    TimeDelta::seconds(TTL_SECONDS)
}

/// A stored lease: lease_until, lease_holder, run_id, action_kind, updated_at.
type Lease = (DateTime<Utc>, String, Option<Uuid>, String, DateTime<Utc>);

async fn seed_lease(
    client: &Client,
    task: &str,
    until: DateTime<Utc>,
    holder: &str,
    run: Option<&str>,
) -> Result<()> {
    let updated = DateTime::parse_from_rfc3339("2026-12-16T11:00:00Z")?.with_timezone(&Utc);
    let run = run.map(str::parse::<Uuid>).transpose()?;
    let task: Uuid = task.parse()?;
    client
        .execute(
            "INSERT INTO task_dispatch_mutex
                (task_id, lease_until, lease_holder, run_id, action_kind, updated_at)
             VALUES ($1, $2, $3, $4, 'spawn', $5)",
            &[&task, &until, &holder, &run, &updated],
        )
        .await?;
    Ok(())
}

async fn lease_row(client: &Client, task: &str) -> Result<Option<Lease>> {
    let task: Uuid = task.parse()?;
    Ok(client
        .query_opt(
            "SELECT lease_until, lease_holder, run_id, action_kind, updated_at
             FROM task_dispatch_mutex WHERE task_id = $1",
            &[&task],
        )
        .await?
        .map(|row| (row.get(0), row.get(1), row.get(2), row.get(3), row.get(4))))
}

/// The row a written acquire of `task` by `holder` for `run` leaves.
fn written(holder: &str, run: &str) -> Result<Lease> {
    Ok((
        now()? + ttl(),
        holder.to_owned(),
        Some(run.parse()?),
        SPAWN.to_owned(),
        now()?,
    ))
}

/// Acquire `task` for `holder` and `run` in a transaction of its own, committed whatever the
/// answer.
async fn acquire(
    pool: &Pool,
    task: &str,
    holder: &str,
    run: &str,
) -> Result<Result<Result<(), DispatchLeaseHeld>, WriteError>> {
    let lease = DispatchLease {
        task_id: task.parse()?,
        holder,
        action_kind: SPAWN,
        run_id: run.parse()?,
        now: now()?,
        ttl: ttl(),
    };
    Ok(pool
        .fenced_transaction(None, async |tx| acquire_dispatch_lease_in(tx, &lease).await)
        .await)
}

#[test]
fn a_free_task_takes_the_lease_bound_to_its_run() -> Result<()> {
    with_database_url(async |client, url| {
        let pool = armed_pool(&client, &url).await?;
        let taken = acquire(&pool, ROOT, HOLDER, RUN_A).await?;
        assert!(matches!(taken, Ok(Ok(()))), "{taken:?}");
        assert_eq!(
            lease_row(&client, ROOT).await?,
            Some(written(HOLDER, RUN_A)?)
        );
        Ok(())
    })
}

/// A lease that has not expired, `lease_until` equal to now included, refuses another holder
/// and keeps its row.
#[test]
fn an_active_lease_of_another_holder_refuses_and_writes_nothing() -> Result<()> {
    with_database_url(async |client, url| {
        let until = now()? + TimeDelta::seconds(60);
        seed_lease(&client, ROOT, until, OTHER_HOLDER, Some(RUN_B)).await?;
        seed_lease(&client, CHILD, now()?, OTHER_HOLDER, None).await?;
        let pool = armed_pool(&client, &url).await?;
        let before = leases(&client).await?;
        for task in [ROOT, CHILD] {
            let refused = acquire(&pool, task, HOLDER, RUN_A).await?;
            assert!(
                matches!(refused, Ok(Err(DispatchLeaseHeld))),
                "{task}: {refused:?}"
            );
        }
        assert_eq!(leases(&client).await?, before);
        Ok(())
    })
}

/// The same holder cannot move its active lease to another run.
#[test]
fn the_same_holder_bound_to_another_run_is_refused() -> Result<()> {
    with_database_url(async |client, url| {
        let until = now()? + TimeDelta::seconds(60);
        seed_lease(&client, ROOT, until, HOLDER, Some(RUN_B)).await?;
        let pool = armed_pool(&client, &url).await?;
        let before = leases(&client).await?;
        let refused = acquire(&pool, ROOT, HOLDER, RUN_A).await?;
        assert!(matches!(refused, Ok(Err(DispatchLeaseHeld))), "{refused:?}");
        assert_eq!(leases(&client).await?, before);
        Ok(())
    })
}

/// The same holder renews its active lease, bound to no run or to this one: every column is
/// rewritten and an unbound lease takes the run.
#[test]
fn the_same_holder_renews_and_binds_the_run() -> Result<()> {
    with_database_url(async |client, url| {
        let until = now()? + TimeDelta::seconds(60);
        seed_lease(&client, ROOT, until, HOLDER, None).await?;
        seed_lease(&client, CHILD, until, HOLDER, Some(RUN_A)).await?;
        let pool = armed_pool(&client, &url).await?;
        for task in [ROOT, CHILD] {
            let renewed = acquire(&pool, task, HOLDER, RUN_A).await?;
            assert!(matches!(renewed, Ok(Ok(()))), "{task}: {renewed:?}");
            assert_eq!(
                lease_row(&client, task).await?,
                Some(written(HOLDER, RUN_A)?),
                "{task}"
            );
        }
        Ok(())
    })
}

/// An expired lease is replaced whoever held it and whatever run it named.
#[test]
fn an_expired_lease_is_replaced() -> Result<()> {
    with_database_url(async |client, url| {
        let expired = now()? - TimeDelta::microseconds(1);
        seed_lease(&client, ROOT, expired, OTHER_HOLDER, Some(RUN_B)).await?;
        let pool = armed_pool(&client, &url).await?;
        let replaced = acquire(&pool, ROOT, HOLDER, RUN_A).await?;
        assert!(matches!(replaced, Ok(Ok(()))), "{replaced:?}");
        assert_eq!(
            lease_row(&client, ROOT).await?,
            Some(written(HOLDER, RUN_A)?)
        );
        Ok(())
    })
}

/// The acquire joins a spawn's transaction that already holds a session's variable lock
/// (priority 950), holds Python's `dispatch_mutex:<task>` key until that transaction ends, and
/// leaves nothing when the caller rolls back.
#[test]
fn the_acquire_joins_and_rolls_back_with_the_callers_transaction() -> Result<()> {
    const SESSION: &str = "40000000-0000-4000-8000-0000000000c1";
    with_database_url(async |client, url| {
        let pool = armed_pool(&client, &url).await?;
        let lease = DispatchLease {
            task_id: ROOT.parse()?,
            holder: HOLDER,
            action_kind: SPAWN,
            run_id: RUN_A.parse()?,
            now: now()?,
            ttl: ttl(),
        };
        let try_key = async |key: String| -> Result<bool> {
            Ok(client
                .query_one("SELECT pg_try_advisory_xact_lock(hashtext($1))", &[&key])
                .await?
                .get(0))
        };
        let inside: Result<(bool, bool), WriteError> = pool
            .fenced_transaction(None, async |tx| {
                tx.acquire_lock(&SessionVariableMutation {
                    session_id: SESSION
                        .parse()
                        .map_err(|_| WriteError::Invalid(SESSION.into()))?,
                })
                .await?;
                let taken = acquire_dispatch_lease_in(tx, &lease).await?;
                assert_eq!(taken, Ok(()));
                let held = try_key(format!("dispatch_mutex:{ROOT}"))
                    .await
                    .map_err(|error| WriteError::Invalid(error.to_string()))?;
                let free = try_key(format!("dispatch_mutex:{CHILD}"))
                    .await
                    .map_err(|error| WriteError::Invalid(error.to_string()))?;
                Err(WriteError::Invalid(format!("roll back: {held} {free}")))
            })
            .await;
        let Err(WriteError::Invalid(rolled_back)) = inside else {
            panic!("the caller's transaction must roll back: {inside:?}");
        };
        assert_eq!(rolled_back, "roll back: false true");
        assert_eq!(lease_row(&client, ROOT).await?, None);
        Ok(())
    })
}
