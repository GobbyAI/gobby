//! The agent monitor's dispatch lease renewal, driven through its production registration
//! (`lifecycle_reconciliation.py:283`, `storage/tasks/_dispatch_mutex.py:208`).

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use gobby_core::family::{ConfigEpoch, ContextParts, FamilyContext, config_channel};
use gobby_core::periodic::{NativeOutcome, NativeStep, NativeStop};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::telemetry::{SampleValue, Telemetry};
use gobby_core::write_fence::WriteFence;
use gobby_daemon::periodic::natives::{NATIVE_STEPS, NativeContext};
use gobby_test_support::database::RunDatabase;
use postgres::Client;
use serde_json::{Value, json};
use tokio::sync::watch;
use uuid::Uuid;

use crate::fixture_database;

const MACHINE: Uuid = Uuid::from_u128(201);
const FOREIGN_MACHINE: Uuid = Uuid::from_u128(202);
const PROJECT: Uuid = Uuid::from_u128(101);
const PARENT: Uuid = Uuid::from_u128(301);
const DEPLOYMENT: &str = "dispatch-mutex-refresh-fixture";
const HOLDER: &str = "spawn-agent:attempt";
const SPAWN: &str = "spawn_agent";
const REFRESHED: &str = "agent_lifecycle_dispatch_mutex_refreshed_runs_total";
const SKIPPED: &str = "agent_lifecycle_dispatch_mutex_skipped_runs_total";
const SECONDS: &str = "agent_lifecycle_dispatch_mutex_refresh_seconds";

fn run_id(n: u32) -> Uuid {
    Uuid::from_u128(0x4000_0000 + u128::from(n))
}

fn task_id(n: u32) -> Uuid {
    Uuid::from_u128(0x6000_0000 + u128::from(n))
}

/// One registered step over its own database. A test seeds and reads through `admin`, outside
/// the passes.
struct Bench {
    admin: Client,
    step: Arc<dyn NativeStep>,
    runtime: tokio::runtime::Runtime,
    _home: tempfile::TempDir,
    _database: RunDatabase,
}

impl Bench {
    fn new() -> Result<Self> {
        let database = fixture_database::ready_database().context("the isolated test hub")?;
        let home = tempfile::tempdir()?;
        std::fs::write(home.path().join("machine_id"), MACHINE.to_string())?;
        let mut admin = connect_readwrite_without_grant(database.url())?;
        admin.batch_execute(&format!(
            "INSERT INTO users (id, email, name, password_hash) VALUES
               ('50000000-0000-0000-0000-000000000001', 'lease@example.test', 'Synthetic', 'synthetic');
             INSERT INTO machines (id, hostname, owner_user_id) VALUES
               ('{MACHINE}', 'lease-refresh', '50000000-0000-0000-0000-000000000001'),
               ('{FOREIGN_MACHINE}', 'other-refresh', '50000000-0000-0000-0000-000000000001');
             INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'lease-refresh');
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
               VALUES ('{PARENT}', 'parent', '{MACHINE}', 'codex', '{PROJECT}', 1, 'active');
             INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
               VALUES ('{DEPLOYMENT}', 1, 'synthetic');"
        ))?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let step = {
            let _entered = runtime.enter();
            construct(database.url(), home.path())?
        };
        Ok(Self {
            admin,
            step,
            runtime,
            _home: home,
            _database: database,
        })
    }

    /// Seeds task `n` and its run `n`. Runs start in the order of `n`.
    fn seed(&mut self, n: u32, machine: Uuid, status: &str, metadata: Value) -> Result<()> {
        self.admin.execute(
            "INSERT INTO tasks (id, project_id, title, task_type) VALUES ($1, $2, 'lease', 'epic')",
            &[&task_id(n), &PROJECT],
        )?;
        self.admin.execute(
            "INSERT INTO agent_runs (id, machine_id, parent_session_id, provider, prompt, status,
                task_id, started_at, resume_metadata_json)
             VALUES ($1, $2, $3, 'fixture', '', $4, $5,
                now() - interval '1 day' + $6::bigint * interval '1 second', $7)",
            &[
                &run_id(n),
                &machine,
                &PARENT,
                &status,
                &task_id(n),
                &i64::from(n),
                &metadata,
            ],
        )?;
        Ok(())
    }

    /// Seeds the lease of task `n`, about to end and last written an hour ago.
    fn lease(&mut self, n: u32, run: Option<Uuid>, holder: Option<&str>, kind: &str) -> Result<()> {
        self.admin.execute(
            "INSERT INTO task_dispatch_mutex
                (task_id, lease_until, lease_holder, run_id, action_kind, updated_at)
             VALUES ($1, now() + interval '1 minute', $2, $3, $4, now() - interval '1 hour')",
            &[&task_id(n), &holder, &run, &kind],
        )?;
        Ok(())
    }

    fn pass(&self) -> NativeOutcome {
        let (_stop, stop) = watch::channel(false);
        self.runtime.block_on(self.step.run(NativeStop(stop)))
    }

    /// The whole stored lease of task `n`.
    fn row(&mut self, n: u32) -> Result<Option<Value>> {
        Ok(self
            .admin
            .query_opt(
                "SELECT to_jsonb(m) FROM task_dispatch_mutex m WHERE task_id = $1",
                &[&task_id(n)],
            )?
            .map(|row| row.get(0)))
    }

    /// Run, holder, kind, the lease's length in seconds, and whether it was just written.
    fn renewed(&mut self, n: u32) -> Result<Option<Value>> {
        Ok(self
            .admin
            .query_opt(
                "SELECT jsonb_build_array(run_id, lease_holder, action_kind,
                    round(extract(epoch FROM lease_until - updated_at))::int,
                    updated_at > now() - interval '30 minutes')
                 FROM task_dispatch_mutex WHERE task_id = $1",
                &[&task_id(n)],
            )?
            .map(|row| row.get(0)))
    }

    /// Marks every lease as old again and returns the tasks written since the last call.
    fn take_written(&mut self) -> Result<Vec<Uuid>> {
        let mut written: Vec<Uuid> = self
            .admin
            .query(
                "UPDATE task_dispatch_mutex SET updated_at = now() - interval '1 hour'
                 WHERE updated_at > now() - interval '30 minutes' RETURNING task_id",
                &[],
            )?
            .iter()
            .map(|row| row.get(0))
            .collect();
        written.sort();
        Ok(written)
    }
}

/// The step from the production registry, with only a lease, a pool and a machine id.
fn construct(database_url: &str, home: &std::path::Path) -> Result<Arc<dyn NativeStep>> {
    let entry = NATIVE_STEPS
        .iter()
        .find(|entry| entry.group == "agent-monitor" && entry.step == "dispatch-mutex-refresh")
        .context("the production registry must declare the dispatch lease renewal")?;
    let fence = WriteFence::new(DEPLOYMENT, 1);
    let pool = Pool::build(
        database_url,
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-dispatch-refresh-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?
    .with_fence(fence.clone());
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let family = FamilyContext::new(ContextParts {
        publisher: FamilyContext::unconfigured().publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(Arc::new(pool)),
        config,
        home: home.to_owned(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions: Default::default(),
    });
    Ok((entry.construct)(&NativeContext {
        database_url,
        home,
        fence: Some(&fence),
        family: Some(&family),
        native_families: None,
        clock: None,
    })?)
}

/// The metadata of a run whose own spawn took the task's lease.
fn spawned(n: u32) -> Value {
    json!({"spawn_lease_run_id": run_id(n).to_string()})
}

/// The refreshed runs, the skipped runs and the timed passes counted so far in this process.
fn counted() -> [u64; 3] {
    let samples = Telemetry::global().snapshot();
    [REFRESHED, SKIPPED, SECONDS].map(|name| {
        samples
            .iter()
            .filter(|sample| sample.name == name)
            .map(|sample| match &sample.value {
                SampleValue::Counter(total) => *total,
                SampleValue::Histogram { count, .. } => *count,
                SampleValue::Gauge(_) => 0,
            })
            .sum()
    })
}

fn added(before: [u64; 3]) -> [u64; 3] {
    let after = counted();
    std::array::from_fn(|index| after[index] - before[index])
}

#[test]
fn a_run_renews_the_lease_it_holds() -> Result<()> {
    let mut bench = Bench::new()?;
    for (n, status) in [(1, "running"), (2, "pending"), (3, "queued")] {
        bench.seed(n, MACHINE, status, json!({}))?;
        bench.lease(n, Some(run_id(n)), Some(HOLDER), SPAWN)?;
    }
    let before = counted();

    let outcome = bench.pass();

    assert!(outcome.ok, "{outcome:?}");
    for n in 1..=3 {
        assert_eq!(
            bench.renewed(n)?,
            Some(json!([run_id(n), HOLDER, SPAWN, 600, true])),
            "run {n}"
        );
    }
    assert_eq!(added(before), [3, 0, 1]);
    Ok(())
}

#[test]
fn a_foreign_or_holderless_lease_is_left_alone() -> Result<()> {
    let mut bench = Bench::new()?;
    for n in 1..=4 {
        bench.seed(n, MACHINE, "running", spawned(n))?;
    }
    bench.lease(1, Some(run_id(99)), Some(HOLDER), SPAWN)?;
    bench.lease(2, Some(run_id(2)), None, SPAWN)?;
    bench.lease(3, None, Some(HOLDER), SPAWN)?;
    bench.lease(4, Some(run_id(4)), Some(""), SPAWN)?;
    let rows = (1..=4).map(|n| bench.row(n)).collect::<Result<Vec<_>>>()?;
    let before = counted();

    let outcome = bench.pass();

    assert!(outcome.ok, "{outcome:?}");
    for (n, row) in (1..=4).zip(rows) {
        assert_eq!(bench.row(n)?, row, "task {n}");
    }
    assert_eq!(added(before), [0, 4, 1]);
    Ok(())
}

#[test]
fn a_missing_lease_returns_only_to_the_run_whose_spawn_took_it() -> Result<()> {
    let mut bench = Bench::new()?;
    bench.seed(1, MACHINE, "running", spawned(1))?;
    bench.seed(2, MACHINE, "running", json!({}))?;
    bench.seed(3, MACHINE, "running", spawned(99))?;
    bench.seed(4, MACHINE, "running", json!({"spawn_lease_run_id": null}))?;
    let before = counted();

    let outcome = bench.pass();

    assert!(outcome.ok, "{outcome:?}");
    let restored = format!("spawn-agent:restore:{}", run_id(1));
    assert_eq!(
        bench.renewed(1)?,
        Some(json!([run_id(1), restored, SPAWN, 600, true]))
    );
    for n in 2..=4 {
        assert_eq!(bench.row(n)?, None, "task {n} stays free");
    }
    assert_eq!(added(before), [1, 3, 1]);
    Ok(())
}

#[test]
fn an_old_heartbeat_lease_is_released_only_by_its_own_run() -> Result<()> {
    let mut bench = Bench::new()?;
    for n in 1..=2 {
        bench.seed(n, MACHINE, "running", json!({}))?;
    }
    bench.lease(1, Some(run_id(1)), Some(HOLDER), "heartbeat")?;
    bench.lease(2, Some(run_id(99)), Some(HOLDER), "heartbeat")?;
    let foreign = bench.row(2)?;
    let before = counted();

    let outcome = bench.pass();

    assert!(outcome.ok, "{outcome:?}");
    assert_eq!(bench.row(1)?, None);
    assert_eq!(bench.row(2)?, foreign);
    assert_eq!(added(before), [0, 2, 1]);
    Ok(())
}

#[test]
fn only_active_runs_of_this_machine_with_a_task_are_renewed() -> Result<()> {
    let mut bench = Bench::new()?;
    bench.seed(1, MACHINE, "running", json!({}))?;
    bench.seed(2, FOREIGN_MACHINE, "running", json!({}))?;
    for (n, status) in [
        (3, "success"),
        (4, "error"),
        (5, "timeout"),
        (6, "cancelled"),
    ] {
        bench.seed(n, MACHINE, status, spawned(n))?;
    }
    // Run 7 has no task; the lease of its former task still names it.
    bench.seed(7, MACHINE, "running", json!({}))?;
    bench.admin.execute(
        "UPDATE agent_runs SET task_id = NULL WHERE id = $1",
        &[&run_id(7)],
    )?;
    for n in 1..=7 {
        bench.lease(n, Some(run_id(n)), Some(HOLDER), SPAWN)?;
    }
    let before = counted();

    let outcome = bench.pass();

    assert!(outcome.ok, "{outcome:?}");
    assert_eq!(bench.take_written()?, [task_id(1)]);
    assert_eq!(added(before), [1, 1, 1]);
    Ok(())
}

/// One pass reads at most 100 runs in start order. The next continues behind them and, once the
/// list is through, begins again. An empty page past the start begins again in the same pass.
#[test]
fn a_long_list_is_renewed_page_by_page_and_begins_again() -> Result<()> {
    let mut bench = Bench::new()?;
    for n in 1..=150 {
        bench.seed(n, MACHINE, "running", json!({}))?;
        bench.lease(n, Some(run_id(n)), Some(HOLDER), SPAWN)?;
    }
    let first: Vec<_> = (1..=100).map(task_id).collect();
    let rest: Vec<_> = (101..=150).map(task_id).collect();

    for (pass, expected) in [&first, &rest, &first].into_iter().enumerate() {
        let outcome = bench.pass();
        assert!(outcome.ok, "pass {pass}: {outcome:?}");
        assert_eq!(&bench.take_written()?, expected, "pass {pass}");
    }

    // The next page would start behind run 100, and nothing is left there.
    bench.admin.execute(
        "UPDATE agent_runs SET status = 'success' WHERE id > $1",
        &[&run_id(100)],
    )?;
    let outcome = bench.pass();
    assert!(outcome.ok, "{outcome:?}");
    assert_eq!(bench.take_written()?, first, "the empty page begins again");
    Ok(())
}

/// A lost daemon lease writes nothing and fails the step. A database error is the pass's own
/// loss: Python logs it and the monitor goes on, so the step stays ok and counts nothing.
#[test]
fn a_lost_lease_writes_nothing_and_a_database_error_does_not_fail_the_step() -> Result<()> {
    let mut bench = Bench::new()?;
    for n in 1..=3 {
        bench.seed(n, MACHINE, "running", spawned(n))?;
    }
    bench.lease(1, Some(run_id(1)), Some(HOLDER), SPAWN)?;
    bench.lease(2, Some(run_id(2)), Some(HOLDER), "heartbeat")?;
    let rows = (1..=3).map(|n| bench.row(n)).collect::<Result<Vec<_>>>()?;

    let rename = "ALTER TABLE task_dispatch_mutex RENAME TO task_dispatch_mutex_away";
    bench.admin.batch_execute(rename)?;
    let before = counted();
    let outcome = bench.pass();
    assert!(
        outcome.ok,
        "a database error stopped the monitor: {outcome:?}"
    );
    assert_eq!(added(before), [0, 0, 0]);
    bench
        .admin
        .batch_execute("ALTER TABLE task_dispatch_mutex_away RENAME TO task_dispatch_mutex")?;

    bench
        .admin
        .execute("UPDATE deployment_runtime SET fencing_epoch = 2", &[])?;
    let outcome = bench.pass();
    ensure!(!outcome.ok, "a pass without its lease reported success");
    for (n, row) in (1..=3).zip(rows) {
        assert_eq!(bench.row(n)?, row, "task {n}");
    }
    Ok(())
}
