use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::{DateTime, TimeDelta, Utc};
use gobby_core::family::FamilyContext;
use gobby_core::periodic::{NativeContext, NativeStop};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::telemetry::{Sample, SampleValue, Telemetry};
use gobby_core::write_fence::WriteFence;
use gobby_pipelines::executions::{ExecutionStatus, ExecutionStore, StepStatus};
use gobby_test_support::database::RunDatabase;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::{pipeline_maintenance::Maintenance, provider_capabilities::tests::migrated_database};
use crate::periodic::registry::SegmentSpec;

const DEPLOYMENT: &str = "pipeline-maintenance-fixture";
const PROJECT: Uuid = Uuid::from_u128(0xd0274470_0000_4000_8000_000000000001);
const MACHINE: Uuid = Uuid::from_u128(0xd0274470_0000_4000_8000_000000000003);
const OTHER_MACHINE: Uuid = Uuid::from_u128(0xd0274470_0000_4000_8000_000000000004);
const STOPPED_OWNER: Uuid = Uuid::from_u128(0xd0274470_0000_4000_8000_000000000005);
const STOPPED_CLAIM: Uuid = Uuid::from_u128(0xd0274470_0000_4000_8000_000000000007);

async fn run_expiry(maintenance: &Maintenance, at: DateTime<Utc>) -> Result<u64> {
    let sink: gobby_sessions::mutate::StatusSink = Arc::new(|_| {});
    maintenance.expire(at, None, &sink).await
}

fn oracle() -> Value {
    serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/contracts/pipeline_execution/maintenance.json"
    )))
    .expect("valid Python maintenance recording")
}

#[test]
fn overlays_match_the_default_python_slots_and_pipeline_cut() {
    let family = FamilyContext::unconfigured();
    let context = NativeContext {
        database_url: "",
        home: Path::new("/unused"),
        fence: None,
        family: Some(&family),
        native_families: None,
        clock: None,
    };
    let groups = crate::periodic::steps::groups();
    for (group, step) in [
        ("approval-timeout-expiry", "approval-timeout-expiry"),
        ("system-automation", "pipeline-maintenance"),
    ] {
        let worker = groups
            .iter()
            .find(|spec| spec.group == group)
            .expect("worker group");
        assert!(worker.segments.iter().any(|segment| match segment {
            SegmentSpec::Python { steps } => steps.iter().any(|name| name == step),
            _ => false,
        }));
        let overlays = super::registered()
            .filter(|entry| entry.group == group && entry.step == step)
            .collect::<Vec<_>>();
        let [native] = overlays.as_slice() else {
            panic!("expected one native overlay for {group}/{step}");
        };
        assert!(native.hub_only);
        assert!(native.spec.is_none());
        assert_eq!(native.family, Some("pipelines"));
        let cut = native.cut.as_ref().expect("pipeline cut");
        assert_eq!(cut.id, "CP-WAVE4-CUT");
        assert!(!(cut.active)(cut.id, &context));
    }
}

struct Fixture {
    pool: Arc<Pool>,
    maintenance: Maintenance,
    at: DateTime<Utc>,
    database: RunDatabase,
}

impl Fixture {
    async fn open() -> Result<Self> {
        let database = tokio::task::spawn_blocking(migrated_database).await??;
        let pool = Arc::new(Pool::build(
            database.url(),
            PoolSettings {
                max_size: 4,
                application_name: "gobby-gdaemon-pipeline-maintenance-test".into(),
                acquire_timeout: Duration::from_secs(10),
            },
        )?);
        let client = pool.get().await?;
        client
            .execute(
                "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
                 VALUES ($1, 1, 'synthetic')",
                &[&DEPLOYMENT],
            )
            .await?;
        client
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1, 'pipeline-maintenance')",
                &[&PROJECT],
            )
            .await?;
        drop(client);
        let fence = WriteFence::new(DEPLOYMENT, 1);
        pool.rebind_fence(fence.clone());
        let maintenance =
            Maintenance::new(Arc::clone(&pool), &fence).context("admit fixture lease")?;
        let at = "2030-01-01T00:00:00Z".parse()?;
        Ok(Self {
            pool,
            maintenance,
            at,
            database,
        })
    }

    async fn seed_expiry(&self, name: &str, age: i64) -> Result<Uuid> {
        let id = Uuid::new_v4();
        let started = self.at - TimeDelta::seconds(age);
        let client = self.pool.get().await?;
        client
            .execute(
                "INSERT INTO pipeline_executions (id, pipeline_name, project_id, status, created_at)
                 VALUES ($1, $2, $3, 'waiting_approval', $4)",
                &[&id, &name, &PROJECT, &started],
            )
            .await?;
        client
            .execute(
                "INSERT INTO step_executions
                     (execution_id, step_id, status, started_at, approval_token, approval_timeout_seconds)
                 VALUES ($1, $2, 'waiting_approval', $3, $2, 60)",
                &[&id, &name, &started],
            )
            .await?;
        Ok(id)
    }

    async fn expiry_row(&self, execution_id: Uuid) -> Result<Value> {
        let row = self
            .pool
            .get()
            .await?
            .query_one(
                "SELECT pe.status, se.status, se.error
                   FROM pipeline_executions pe JOIN step_executions se ON se.execution_id = pe.id
                  WHERE pe.id = $1",
                &[&execution_id],
            )
            .await?;
        Ok(json!({
            "execution": row.get::<_, String>(0),
            "step": {
                "status": row.get::<_, String>(1),
                "error": row.get::<_, Option<String>>(2),
            },
        }))
    }

    async fn seed_pipeline_child(&self, execution_id: Uuid) -> Result<Uuid> {
        let child = Uuid::new_v4();
        let external_id = format!("pipeline-{execution_id}");
        let client = self.pool.get().await?;
        client
            .execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status)
                 VALUES ($1, $2, $3, 'pipeline', $4, 'active')",
                &[&child, &external_id, &MACHINE, &PROJECT],
            )
            .await?;
        client
            .execute(
                "UPDATE pipeline_executions SET session_id = $2 WHERE id = $1",
                &[&execution_id, &child],
            )
            .await?;
        Ok(child)
    }

    async fn seed_machine(&self) -> Result<()> {
        self.pool.get().await?.batch_execute(
            "INSERT INTO users (id, email, name, password_hash) VALUES
                 ('d0274470-0000-4000-8000-000000000002', 'pipeline-maintenance@example.test', 'Fixture', 'fixture');
             INSERT INTO machines (id, hostname, owner_user_id) VALUES
                 ('d0274470-0000-4000-8000-000000000003', 'pipeline-maintenance-test', 'd0274470-0000-4000-8000-000000000002');",
        ).await?;
        Ok(())
    }

    async fn owner_batch(&self, sql: &'static str) -> Result<()> {
        let url = self.database.url().to_owned();
        tokio::task::spawn_blocking(move || -> Result<()> {
            connect_readwrite_without_grant(&url)?.batch_execute(sql)?;
            Ok(())
        })
        .await?
    }

    async fn seed_claim_owners(&self) -> Result<()> {
        self.seed_machine().await?;
        self.pool.get().await?.batch_execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status) VALUES
                 ('d0274470-0000-4000-8000-000000000004', 'live', 'd0274470-0000-4000-8000-000000000003', 'codex', 'd0274470-0000-4000-8000-000000000001', 'active'),
                 ('d0274470-0000-4000-8000-000000000005', 'stopped', 'd0274470-0000-4000-8000-000000000003', 'codex', 'd0274470-0000-4000-8000-000000000001', 'stopped');
             INSERT INTO tasks (id, project_id, title, seq_num, path_cache, claimed_by_session_id) VALUES
                 ('d0274470-0000-4000-8000-000000000006', 'd0274470-0000-4000-8000-000000000001', 'live-owner', 91001, '91001', 'd0274470-0000-4000-8000-000000000004'),
                 ('d0274470-0000-4000-8000-000000000007', 'd0274470-0000-4000-8000-000000000001', 'stopped-owner', 91002, '91002', 'd0274470-0000-4000-8000-000000000005');",
        ).await?;
        Ok(())
    }
}

#[tokio::test]
async fn approval_expiry_replays_python_cutoff_and_continues_after_row_failure() -> Result<()> {
    let fixture = Fixture::open().await?;
    fixture.seed_claim_owners().await?;
    fixture
        .database
        .name()
        .context("expiry fault injection requires an owned database clone")?;
    {
        let mut client = fixture.pool.get().await?;
        let transaction = client.transaction().await?;
        // Only the clone's fixture DDL uses the login role.
        transaction.batch_execute("SET LOCAL ROLE NONE").await?;
        transaction
            .batch_execute(
                "ALTER TABLE step_executions ADD CONSTRAINT fixture_declines_one_expiry
                 CHECK (step_id <> 'oldest-failed-write' OR status <> 'failed')",
            )
            .await?;
        transaction.commit().await?;
    }
    let mut cases = Vec::new();
    for (name, age) in [
        ("oldest-failed-write", 62),
        ("older", 61),
        ("at-cutoff", 60),
        ("newer", 59),
    ] {
        cases.push((name, fixture.seed_expiry(name, age).await?));
    }
    let expired_id = cases[1].1;
    let child = fixture.seed_pipeline_child(expired_id).await?;
    let duplicate = Uuid::new_v4();
    let external_id = format!("pipeline-{expired_id}");
    {
        let client = fixture.pool.get().await?;
        client.batch_execute(
            "INSERT INTO machines (id, hostname, owner_user_id) VALUES
                 ('d0274470-0000-4000-8000-000000000012', 'other-machine', 'd0274470-0000-4000-8000-000000000002');
             INSERT INTO projects (id, name) VALUES
                 ('d0274470-0000-4000-8000-000000000013', 'other-project');",
        ).await?;
        client.execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, updated_at)
             VALUES ($1, $2, 'd0274470-0000-4000-8000-000000000012', 'pipeline',
                     'd0274470-0000-4000-8000-000000000013', 'active', $3)",
            &[&duplicate, &external_id, &fixture.at],
        ).await?;
    }
    let emitted = Arc::new(Mutex::new(Vec::new()));
    let sink: gobby_sessions::mutate::StatusSink = {
        let emitted = Arc::clone(&emitted);
        Arc::new(move |effect| {
            emitted
                .lock()
                .unwrap()
                .push((effect.session_id, effect.event))
        })
    };
    assert_eq!(
        fixture.maintenance.expire(fixture.at, None, &sink).await?,
        1
    );
    let mut observed = Map::new();
    for (name, id) in cases {
        observed.insert(name.into(), fixture.expiry_row(id).await?);
    }
    assert_eq!(Value::Object(observed), oracle()["expiry"]["rows"]);
    let client = fixture.pool.get().await?;
    let status: String = client
        .query_one("SELECT status FROM sessions WHERE id = $1", &[&child])
        .await?
        .try_get(0)?;
    assert_eq!(status, "deleted");
    let status: String = client
        .query_one("SELECT status FROM sessions WHERE id = $1", &[&duplicate])
        .await?
        .try_get(0)?;
    assert_eq!(status, "active");
    assert_eq!(*emitted.lock().unwrap(), [(child, "session_updated")]);
    Ok(())
}

async fn wait_for_row_lock_waiter(fixture: &Fixture, blocker: i32) -> Result<()> {
    let monitor = fixture.pool.get().await?;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let blocked: bool = monitor
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                     WHERE datname = current_database() AND $1 = ANY(pg_blocking_pids(pid)))",
                    &[&blocker],
                )
                .await?
                .try_get(0)?;
            if blocked {
                return Ok::<_, anyhow::Error>(());
            }
        }
    })
    .await
    .context("no transaction reached the held row lock")?
}

#[tokio::test]
async fn stop_during_expiry_closes_the_committed_child_and_leaves_the_next_row() -> Result<()> {
    let fixture = Fixture::open().await?;
    fixture.seed_claim_owners().await?;
    let first = fixture.seed_expiry("drain-in-flight", 62).await?;
    let next = fixture.seed_expiry("drain-next", 61).await?;
    let child = fixture.seed_pipeline_child(first).await?;
    let mut client = fixture.pool.get().await?;
    let held = client.transaction().await?;
    let blocker: i32 = held
        .query_one("SELECT pg_backend_pid()", &[])
        .await?
        .try_get(0)?;
    held.query_one(
        "SELECT id FROM step_executions WHERE execution_id = $1 FOR UPDATE",
        &[&first],
    )
    .await?;
    let (signal, stop) = tokio::sync::watch::channel(false);
    let stop = NativeStop(stop);
    let sink: gobby_sessions::mutate::StatusSink = Arc::new(|_| {});
    let (pass, drain) = tokio::join!(
        fixture.maintenance.expire(fixture.at, Some(&stop), &sink),
        async {
            wait_for_row_lock_waiter(&fixture, blocker)
                .await
                .context("expiry did not reach the held step row")?;
            signal.send(true)?;
            held.commit().await?;
            Ok::<_, anyhow::Error>(())
        },
    );
    drain?;
    assert!(pass.is_err());
    assert_eq!(fixture.expiry_row(first).await?["execution"], "cancelled");
    assert_eq!(
        fixture.expiry_row(next).await?["execution"],
        "waiting_approval"
    );
    let status: String = client
        .query_one("SELECT status FROM sessions WHERE id = $1", &[&child])
        .await?
        .try_get(0)?;
    assert_eq!(status, "deleted");
    Ok(())
}

#[tokio::test]
async fn restart_closes_the_child_after_a_crash_between_expiry_and_close() -> Result<()> {
    let fixture = Fixture::open().await?;
    fixture.seed_machine().await?;
    let execution = fixture.seed_expiry("crash-before-child-close", 61).await?;
    let child = fixture.seed_pipeline_child(execution).await?;
    let client = fixture.pool.get().await?;
    let step: i32 = client
        .query_one(
            "SELECT id FROM step_executions WHERE execution_id = $1",
            &[&execution],
        )
        .await?
        .try_get(0)?;
    drop(client);
    let store = ExecutionStore::new(Arc::clone(&fixture.pool), Some(PROJECT));
    // Leave the durable state at the boundary between expiry and session closure.
    store.expire_approval_timeout(step, execution).await?;
    assert_expired_child_recovers(&fixture, execution, child).await?;

    let interrupted = fixture.seed_expiry("interrupted-child", 61).await?;
    let interrupted_child = fixture.seed_pipeline_child(interrupted).await?;
    store
        .update_execution_status(interrupted, ExecutionStatus::Interrupted, None, None)
        .await?;
    assert_eq!(
        fixture.expiry_row(interrupted).await?["execution"],
        "interrupted"
    );
    assert_eq!(child_status(&fixture, interrupted_child).await?, "active");
    let fence = WriteFence::new(DEPLOYMENT, 2);
    let restarted = Maintenance::new(Arc::clone(&fixture.pool), &fence).context("restart lease")?;
    let sink: gobby_sessions::mutate::StatusSink = Arc::new(|_| {});
    assert_eq!(
        restarted
            .recover_closed_children(fixture.at, MACHINE, &sink)
            .await?,
        1
    );
    assert_eq!(child_status(&fixture, interrupted_child).await?, "deleted");
    Ok(())
}

#[tokio::test]
async fn restart_closes_the_child_after_lease_loss_before_close_admission() -> Result<()> {
    let fixture = Fixture::open().await?;
    fixture.seed_machine().await?;
    let execution = fixture.seed_expiry("lease-lost-before-close", 61).await?;
    let child = fixture.seed_pipeline_child(execution).await?;
    let client = fixture.pool.get().await?;
    let step: i32 = client
        .query_one(
            "SELECT id FROM step_executions WHERE execution_id = $1",
            &[&execution],
        )
        .await?
        .try_get(0)?;
    drop(client);
    let store = ExecutionStore::new(Arc::clone(&fixture.pool), Some(PROJECT));
    store.expire_approval_timeout(step, execution).await?;
    assert_eq!(
        fixture.expiry_row(execution).await?["execution"],
        "cancelled"
    );
    fixture.pool.revoke_fence();
    let sink: gobby_sessions::mutate::StatusSink = Arc::new(|_| {});
    assert!(
        fixture
            .maintenance
            .close_child(execution, fixture.at, &sink)
            .await
            .is_err()
    );
    assert!(
        fixture
            .maintenance
            .recover_closed_children(fixture.at, MACHINE, &sink)
            .await
            .is_err()
    );
    assert_eq!(child_status(&fixture, child).await?, "active");
    assert_expired_child_recovers(&fixture, execution, child).await
}

#[tokio::test]
async fn restart_preserves_a_child_that_becomes_active_during_the_lock_wait() -> Result<()> {
    let fixture = Fixture::open().await?;
    fixture.seed_machine().await?;
    let execution = fixture
        .seed_expiry("activity-before-recovery-close", 61)
        .await?;
    let child = fixture.seed_pipeline_child(execution).await?;
    let mut client = fixture.pool.get().await?;
    let step: i32 = client
        .query_one(
            "SELECT id FROM step_executions WHERE execution_id = $1",
            &[&execution],
        )
        .await?
        .try_get(0)?;
    let store = ExecutionStore::new(Arc::clone(&fixture.pool), Some(PROJECT));
    store.expire_approval_timeout(step, execution).await?;
    assert_eq!(
        fixture.expiry_row(execution).await?["execution"],
        "cancelled"
    );
    assert_eq!(child_status(&fixture, child).await?, "active");

    let held = client.transaction().await?;
    let blocker: i32 = held
        .query_one("SELECT pg_backend_pid()", &[])
        .await?
        .try_get(0)?;
    held.query_one(
        "SELECT id FROM sessions WHERE id = $1 FOR NO KEY UPDATE",
        &[&child],
    )
    .await?;
    let sink: gobby_sessions::mutate::StatusSink = Arc::new(|_| {});
    let (recovery, refresh) = tokio::join!(
        fixture
            .maintenance
            .recover_closed_children(fixture.at, MACHINE, &sink),
        async {
            wait_for_row_lock_waiter(&fixture, blocker)
                .await
                .context("recovery did not reach the held session row")?;
            held.execute(
                "UPDATE sessions SET last_activity = $2 WHERE id = $1",
                &[&child, &fixture.at],
            )
            .await?;
            held.commit().await?;
            Ok::<_, anyhow::Error>(())
        },
    );
    refresh?;
    assert_eq!(recovery?, 0);
    assert_eq!(child_status(&fixture, child).await?, "active");
    Ok(())
}

#[tokio::test]
async fn restart_retries_closing_an_expired_child_after_a_failed_close_write() -> Result<()> {
    let fixture = Fixture::open().await?;
    fixture.seed_machine().await?;
    let execution = fixture.seed_expiry("failed-child-close", 61).await?;
    let child = fixture.seed_pipeline_child(execution).await?;
    fixture
        .owner_batch(
            "CREATE FUNCTION fixture_refuse_child_close() RETURNS trigger LANGUAGE plpgsql AS $$
                 BEGIN RAISE EXCEPTION 'synthetic child close write failure'; END;
             $$;
             CREATE TRIGGER fixture_refuse_child_close BEFORE UPDATE OF status ON sessions
             FOR EACH ROW WHEN (NEW.status = 'deleted')
             EXECUTE FUNCTION fixture_refuse_child_close();",
        )
        .await?;
    assert_eq!(run_expiry(&fixture.maintenance, fixture.at).await?, 1);
    assert_eq!(child_status(&fixture, child).await?, "active");
    fixture
        .owner_batch(
            "DROP TRIGGER fixture_refuse_child_close ON sessions;
             DROP FUNCTION fixture_refuse_child_close();",
        )
        .await?;
    assert_expired_child_recovers(&fixture, execution, child).await
}

async fn child_status(fixture: &Fixture, child: Uuid) -> Result<String> {
    Ok(fixture
        .pool
        .get()
        .await?
        .query_one("SELECT status FROM sessions WHERE id = $1", &[&child])
        .await?
        .try_get(0)?)
}

async fn assert_expired_child_recovers(
    fixture: &Fixture,
    execution: Uuid,
    child: Uuid,
) -> Result<()> {
    assert_eq!(
        fixture.expiry_row(execution).await?["execution"],
        "cancelled"
    );
    assert_eq!(child_status(fixture, child).await?, "active");
    fixture
        .pool
        .get()
        .await?
        .execute(
            "UPDATE deployment_runtime SET fencing_epoch = 2 WHERE deployment_token = $1",
            &[&DEPLOYMENT],
        )
        .await?;
    let fence = WriteFence::new(DEPLOYMENT, 2);
    fixture.pool.rebind_fence(fence.clone());
    let restarted = Maintenance::new(Arc::clone(&fixture.pool), &fence).context("restart lease")?;
    assert_eq!(run_expiry(&restarted, fixture.at).await?, 0);
    assert_eq!(child_status(fixture, child).await?, "active");
    let sink: gobby_sessions::mutate::StatusSink = Arc::new(|_| {});
    assert_eq!(
        restarted
            .recover_closed_children(fixture.at, OTHER_MACHINE, &sink)
            .await?,
        0
    );
    assert_eq!(child_status(fixture, child).await?, "active");
    assert_eq!(
        restarted
            .recover_closed_children(fixture.at, MACHINE, &sink)
            .await?,
        1
    );
    assert_eq!(child_status(fixture, child).await?, "deleted");
    assert_eq!(
        restarted
            .recover_closed_children(fixture.at, MACHINE, &sink)
            .await?,
        0
    );
    Ok(())
}

#[tokio::test]
async fn approval_and_expiry_cannot_both_win() -> Result<()> {
    let fixture = Fixture::open().await?;
    let store = ExecutionStore::new(Arc::clone(&fixture.pool), Some(PROJECT));
    let approved = fixture.seed_expiry("approval-wins", 61).await?;
    assert!(
        store
            .consume_step_approval("approval-wins", StepStatus::Pending, None, None)
            .await?
            .is_some()
    );
    let racing = fixture.seed_expiry("same-step-race", 61).await?;
    let (pass, decision) = tokio::join!(
        run_expiry(&fixture.maintenance, fixture.at),
        store.consume_step_approval("same-step-race", StepStatus::Pending, None, None),
    );
    pass?;
    let approval_won = decision?.is_some();
    let row = fixture.expiry_row(racing).await?;
    assert_ne!(approval_won, row["execution"] == "cancelled");
    assert_eq!(
        row["step"]["status"],
        if approval_won { "pending" } else { "failed" }
    );

    let expired = fixture.seed_expiry("expiry-wins", 61).await?;
    run_expiry(&fixture.maintenance, fixture.at).await?;
    assert!(
        store
            .consume_step_approval("expiry-wins", StepStatus::Pending, None, None)
            .await?
            .is_none()
    );
    assert_eq!(
        fixture.expiry_row(approved).await?["step"]["status"],
        "pending"
    );
    assert_eq!(fixture.expiry_row(expired).await?["execution"], "cancelled");
    Ok(())
}

#[tokio::test]
async fn superseded_lease_cannot_write_even_after_rebind() -> Result<()> {
    let fixture = Fixture::open().await?;
    let expired = fixture.seed_expiry("fenced-expiry", 61).await?;
    fixture.seed_claim_owners().await?;
    let pending = Uuid::new_v4();
    let updated_at = fixture.at - TimeDelta::seconds(121);
    fixture
        .pool
        .get()
        .await?
        .execute(
            "INSERT INTO pipeline_executions (id, pipeline_name, project_id, status, updated_at)
             VALUES ($1, 'fenced-heartbeat', $2, 'pending', $3)",
            &[&pending, &PROJECT, &updated_at],
        )
        .await?;
    let telemetry = Telemetry::new();
    let check_stale = async || -> Result<[bool; 3]> {
        let expiry = run_expiry(&fixture.maintenance, fixture.at).await;
        let heartbeat = fixture
            .maintenance
            .heartbeat(fixture.at, None, &telemetry)
            .await;
        let recovery = fixture
            .maintenance
            .recover_stale_claim(STOPPED_CLAIM, STOPPED_OWNER, fixture.at)
            .await;
        assert_eq!(
            fixture.expiry_row(expired).await?["execution"],
            "waiting_approval"
        );
        let client = fixture.pool.get().await?;
        let execution = client
            .query_one(
                "SELECT status, updated_at FROM pipeline_executions WHERE id = $1",
                &[&pending],
            )
            .await?;
        assert_eq!(execution.get::<_, String>(0), "pending");
        assert_eq!(execution.get::<_, DateTime<Utc>>(1), updated_at);
        let claim = client
            .query_one(
                "SELECT claimed_by_session_id FROM tasks WHERE id = $1",
                &[&STOPPED_CLAIM],
            )
            .await?;
        assert_eq!(claim.get::<_, Option<Uuid>>(0), Some(STOPPED_OWNER));
        Ok([expiry.is_err(), heartbeat.is_err(), recovery.is_err()])
    };
    fixture.pool.revoke_fence();
    let revoked = check_stale().await?;
    fixture
        .pool
        .get()
        .await?
        .execute(
            "UPDATE deployment_runtime SET fencing_epoch = 2 WHERE deployment_token = $1",
            &[&DEPLOYMENT],
        )
        .await?;
    let new_fence = WriteFence::new(DEPLOYMENT, 2);
    fixture.pool.rebind_fence(new_fence.clone());
    let superseded = check_stale().await?;
    assert_eq!(
        [revoked, superseded],
        [[true; 3]; 2],
        "revoked and superseded leases must reject expiry, heartbeat, and claim recovery"
    );
    assert!(telemetry.snapshot().is_empty());
    let new_lease = Maintenance::new(Arc::clone(&fixture.pool), &new_fence).context("new lease")?;
    run_expiry(&new_lease, fixture.at).await?;
    assert_eq!(fixture.expiry_row(expired).await?["execution"], "cancelled");
    Ok(())
}

#[tokio::test]
async fn heartbeat_replays_the_python_execution_claim_and_count_results() -> Result<()> {
    let fixture = Fixture::open().await?;
    fixture.seed_claim_owners().await?;
    let client = fixture.pool.get().await?;
    client
        .execute(
            "INSERT INTO pipeline_executions (id, pipeline_name, project_id, status, updated_at, session_id)
             VALUES (gen_random_uuid(), 'at-cutoff', $1, 'running', $2, 'd0274470-0000-4000-8000-000000000005'),
                    (gen_random_uuid(), 'newer-running', $1, 'running', $3, 'd0274470-0000-4000-8000-000000000005'),
                    (gen_random_uuid(), 'older-pending', $1, 'pending', $4, NULL),
                    (gen_random_uuid(), 'older-running-dead', $1, 'running', $4, 'd0274470-0000-4000-8000-000000000005'),
                    (gen_random_uuid(), 'older-running-live', $1, 'running', $4, 'd0274470-0000-4000-8000-000000000004')",
            &[
                &PROJECT,
                &(fixture.at - TimeDelta::seconds(120)),
                &(fixture.at - TimeDelta::seconds(119)),
                &(fixture.at - TimeDelta::seconds(121)),
            ],
        )
        .await?;
    drop(client);
    let telemetry = Telemetry::new();
    let observed = fixture
        .maintenance
        .heartbeat(fixture.at, None, &telemetry)
        .await?;
    let cases = oracle();
    let expected = &cases["heartbeat"];
    assert_eq!(json!(observed.running), expected["running"]);
    assert_eq!(json!(observed.stalled_failed), expected["stalled_failed"]);
    assert_eq!(
        json!(observed.stale_task_candidates),
        expected["stale_task_candidates"]
    );
    assert_eq!(
        json!(observed.stale_tasks_recovered),
        expected["stale_tasks_recovered"]
    );
    let outcomes = expected["outcomes"]
        .as_array()
        .context("recorded heartbeat outcomes")?;
    let expected_samples = ["failed", "recovered"].map(|outcome| {
        let count = outcomes
            .iter()
            .filter(|value| value.as_str() == Some(outcome))
            .map(|_| 1_u64)
            .sum();
        Sample {
            name: "automation_events_total",
            labels: vec![
                ("component", "pipeline-heartbeat".into()),
                ("outcome", outcome.into()),
            ],
            value: SampleValue::Counter(count),
        }
    });
    assert_eq!(telemetry.snapshot(), expected_samples);
    let client = fixture.pool.get().await?;
    let executions = client
        .query(
            "SELECT pipeline_name, status, updated_at, outputs_json::jsonb
           FROM pipeline_executions WHERE project_id = $1",
            &[&PROJECT],
        )
        .await?;
    let mut execution_state = Map::new();
    for row in executions {
        let name = row.get::<_, String>(0);
        let age = match name.as_str() {
            "at-cutoff" => 120,
            "newer-running" => 119,
            _ => 121,
        };
        execution_state.insert(
            name,
            json!({
                "status": row.get::<_, String>(1),
                "touched": row.get::<_, DateTime<Utc>>(2) != fixture.at - TimeDelta::seconds(age),
                "outputs": row.get::<_, Option<Value>>(3),
            }),
        );
    }
    assert_eq!(Value::Object(execution_state), expected["executions"]);
    let claims = client
        .query(
            "SELECT title, claimed_by_session_id IS NOT NULL FROM tasks WHERE project_id = $1",
            &[&PROJECT],
        )
        .await?;
    let claim_state = claims
        .into_iter()
        .map(|row| (row.get::<_, String>(0), json!(row.get::<_, bool>(1))))
        .collect::<Map<_, _>>();
    assert_eq!(Value::Object(claim_state), expected["claims_retained"]);
    Ok(())
}

#[tokio::test]
async fn heartbeat_preserves_an_execution_whose_owner_becomes_live_before_the_write() -> Result<()>
{
    let fixture = Fixture::open().await?;
    fixture.seed_claim_owners().await?;
    let mut client = fixture.pool.get().await?;
    let stalled_at = fixture.at - TimeDelta::seconds(121);
    let execution: Uuid = client
        .query_one(
            "INSERT INTO pipeline_executions (id, pipeline_name, project_id, status, updated_at, session_id)
             VALUES (gen_random_uuid(), 'owner-became-live', $1, 'running', $2, $3)
             RETURNING id",
            &[&PROJECT, &stalled_at, &STOPPED_OWNER],
        )
        .await?
        .try_get(0)?;
    let held = client.transaction().await?;
    let blocker: i32 = held
        .query_one("SELECT pg_backend_pid()", &[])
        .await?
        .try_get(0)?;
    held.query_one(
        "SELECT id FROM pipeline_executions WHERE id = $1 FOR NO KEY UPDATE",
        &[&execution],
    )
    .await?;

    let telemetry = Telemetry::new();
    let (heartbeat, revive_owner) = tokio::join!(
        fixture.maintenance.heartbeat(fixture.at, None, &telemetry),
        async {
            wait_for_row_lock_waiter(&fixture, blocker).await?;
            held.execute(
                "UPDATE sessions SET status = 'active' WHERE id = $1",
                &[&STOPPED_OWNER],
            )
            .await?;
            held.commit().await?;
            Ok::<_, anyhow::Error>(())
        },
    );
    revive_owner?;
    let pass = heartbeat?;
    let row = client
        .query_one(
            "SELECT status, updated_at FROM pipeline_executions WHERE id = $1",
            &[&execution],
        )
        .await?;
    assert_eq!(row.try_get::<_, String>(0)?, "running");
    assert_eq!(row.try_get::<_, DateTime<Utc>>(1)?, stalled_at);
    assert_eq!(pass.stalled_failed, 0);
    Ok(())
}

#[tokio::test]
async fn stale_claim_recovery_rechecks_the_owner_after_candidate_selection() -> Result<()> {
    let fixture = Fixture::open().await?;
    fixture.seed_claim_owners().await?;
    let client = fixture.pool.get().await?;
    let owner: Uuid = client
        .query_one(
            "SELECT claimed_by_session_id FROM tasks WHERE id = $1",
            &[&STOPPED_CLAIM],
        )
        .await?
        .get(0);
    assert_eq!(owner, STOPPED_OWNER);
    client
        .execute(
            "UPDATE sessions SET status = 'active' WHERE id = $1",
            &[&owner],
        )
        .await?;
    assert!(
        !fixture
            .maintenance
            .recover_stale_claim(STOPPED_CLAIM, owner, fixture.at)
            .await?
    );
    let retained: Option<Uuid> = client
        .query_one(
            "SELECT claimed_by_session_id FROM tasks WHERE id = $1",
            &[&STOPPED_CLAIM],
        )
        .await?
        .get(0);
    assert_eq!(retained, Some(owner));
    client
        .execute(
            "UPDATE sessions SET status = 'stopped' WHERE id = $1",
            &[&owner],
        )
        .await?;
    assert!(
        fixture
            .maintenance
            .recover_stale_claim(STOPPED_CLAIM, owner, fixture.at)
            .await?
    );
    Ok(())
}
