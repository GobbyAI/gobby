//! The host of pipeline `wait` steps and the durable rows behind it.
//!
//! The host mirrors `CompletionEventRegistry.wait`
//! (`src/gobby/events/completion_registry.py:225-254`). Tests with a scripted reader run on a
//! paused clock; tests over rows use an isolated migrated database and fail when
//! `DATABASE_URL` is unset.

use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gobby_agents::completion_wait::{
    CompletionRead, CompletionUnread, CompletionWaiter, DurableCompletion,
};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_daemon::pipeline_host::{CompletionReads, PipelineWaitHost};
use gobby_pipelines::executions::ExecutionStore;
use gobby_pipelines::executor::{WaitFailure, WaitHost, WaitRequest};
use gobby_test_support::database::RunDatabase;
use postgres::Client;
use serde_json::{Map, Value, json};
use tokio::runtime::{Builder, Runtime};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep, timeout};
use uuid::Uuid;

use super::fixture_database::ready_database;

#[path = "pipeline_wait_host/expansions.rs"]
mod expansions;

pub(crate) const PROJECT: Uuid = Uuid::from_u128(0x7a01);
pub(crate) const OTHER_PROJECT: Uuid = Uuid::from_u128(0x7a02);
pub(crate) const USER: Uuid = Uuid::from_u128(0x7a03);
pub(crate) const MACHINE: Uuid = Uuid::from_u128(0x7a04);
/// Two sessions that can subscribe to a run.
pub(crate) const FIRST: Uuid = Uuid::from_u128(0x7a11);
pub(crate) const SECOND: Uuid = Uuid::from_u128(0x7a12);
/// The completion of the tests without rows.
pub(crate) const DONE: Uuid = Uuid::from_u128(0x7a21);
/// The pipeline name of every seeded run.
pub(crate) const NAME: &str = "synthetic-run";
/// Ends a test that would otherwise hang.
pub(crate) const LIMIT: Duration = Duration::from_secs(30);

pub(crate) struct Fixture {
    pub(crate) pool: Arc<Pool>,
    runtime: Runtime,
    client: Mutex<Client>,
    _database: RunDatabase,
}

impl Fixture {
    pub(crate) fn new() -> Option<Self> {
        let database = ready_database()?;
        let client =
            connect_readwrite_without_grant(database.url()).expect("connect to the run database");
        let pool = Pool::build(
            database.url(),
            PoolSettings {
                max_size: 4,
                application_name: "gobby-gdaemon-pipeline-host-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .expect("build the test pool");
        let fixture = Self {
            pool: Arc::new(pool),
            runtime: Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("a tokio runtime"),
            client: Mutex::new(client),
            _database: database,
        };
        fixture.sql(&format!(
            "INSERT INTO users (id, email, name, password_hash) VALUES
                ('{USER}', 'pipeline-host@example.test', 'Fixture', 'fixture');
             INSERT INTO machines (id, hostname, owner_user_id) VALUES
                ('{MACHINE}', 'pipeline-host-test', '{USER}');
             INSERT INTO projects (id, name) VALUES
                ('{PROJECT}', 'pipeline-host'), ('{OTHER_PROJECT}', 'pipeline-host-other');
             INSERT INTO sessions (id, external_id, machine_id, source, project_id) VALUES
                ('{FIRST}', 'synthetic-first', '{MACHINE}', 'codex', '{PROJECT}'),
                ('{SECOND}', 'synthetic-second', '{MACHINE}', 'codex', '{PROJECT}');"
        ));
        Some(fixture)
    }

    /// Run `future`. The synchronous client must stay outside it.
    pub(crate) fn run<F: Future>(&self, future: F) -> F::Output {
        self.runtime
            .block_on(async { timeout(LIMIT, future).await.expect("the test ends in time") })
    }

    pub(crate) fn spawn<F>(&self, future: F) -> JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        self.runtime.spawn(future)
    }

    pub(crate) fn sql(&self, statements: &str) {
        self.client
            .lock()
            .unwrap()
            .batch_execute(statements)
            .expect("run fixture SQL");
    }

    pub(crate) fn query(
        &self,
        query: &str,
        params: &[&(dyn postgres::types::ToSql + Sync)],
    ) -> Vec<postgres::Row> {
        self.client
            .lock()
            .unwrap()
            .query(query, params)
            .expect("run fixture query")
    }

    pub(crate) fn store(&self) -> ExecutionStore {
        ExecutionStore::new(Arc::clone(&self.pool), None)
    }

    /// Seed a run of [`NAME`] in [`PROJECT`].
    pub(crate) fn execution(
        &self,
        status: &str,
        outputs: Option<Value>,
        prompt: Option<&str>,
    ) -> Uuid {
        self.execution_in(PROJECT, status, outputs, prompt)
    }

    fn execution_in(
        &self,
        project: Uuid,
        status: &str,
        outputs: Option<Value>,
        prompt: Option<&str>,
    ) -> Uuid {
        let id = Uuid::new_v4();
        self.query(
            "INSERT INTO pipeline_executions
                (id, pipeline_name, project_id, status, outputs_json, continuation_prompt)
             VALUES ($1, $2, $3, $4, $5, $6) RETURNING id",
            &[&id, &NAME, &project, &status, &outputs, &prompt],
        );
        id
    }

    pub(crate) fn step(&self, execution: Uuid, step: &str, status: &str) {
        self.query(
            "INSERT INTO step_executions (execution_id, step_id, status)
             VALUES ($1, $2, $3) RETURNING id",
            &[&execution, &step, &status],
        );
    }

    /// The durable rows with `expansions` as the expansion reader.
    fn reads_with(&self, expansions: impl CompletionRead + 'static) -> CompletionReads {
        CompletionReads::new(Arc::clone(&self.pool), Arc::new(expansions))
    }

    /// What the durable rows say, with no expansion run.
    pub(crate) fn read(&self, id: Uuid) -> Result<DurableCompletion, CompletionUnread> {
        self.run(
            self.reads_with(Reads(Ok(DurableCompletion::Missing)))
                .read(id),
        )
    }

    /// One wait over the durable rows.
    fn wait(&self, id: Uuid, limit: Option<Duration>) -> Result<Value, WaitFailure> {
        let host = host(
            &Arc::default(),
            self.reads_with(Reads(Ok(DurableCompletion::Missing))),
        );
        self.run(host.wait(request(id, limit)))
    }
}

/// A reader with the same answer for every completion.
pub(crate) struct Reads(pub(crate) Result<DurableCompletion, CompletionUnread>);

impl CompletionRead for Reads {
    fn read(&self, _: Uuid) -> BoxFut<'_, Result<DurableCompletion, CompletionUnread>> {
        let answer = self.0.clone();
        Box::pin(async move { answer })
    }
}

/// A reader that knows one completion.
struct Knows(Uuid, DurableCompletion);

impl CompletionRead for Knows {
    fn read(&self, id: Uuid) -> BoxFut<'_, Result<DurableCompletion, CompletionUnread>> {
        let answer = if id == self.0 {
            self.1.clone()
        } else {
            DurableCompletion::Missing
        };
        Box::pin(async move { Ok(answer) })
    }
}

pub(crate) fn host(
    waiter: &Arc<CompletionWaiter>,
    reads: impl CompletionRead + 'static,
) -> PipelineWaitHost {
    PipelineWaitHost::new(Arc::clone(waiter), Arc::new(reads))
}

/// A wait by a run that has no row.
pub(crate) fn request(completion_id: Uuid, limit: Option<Duration>) -> WaitRequest {
    WaitRequest {
        completion_id,
        timeout: limit,
        project_id: PROJECT,
        execution_id: Uuid::from_u128(0x7a31),
        session_id: None,
    }
}

pub(crate) fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        other => panic!("not an object: {other}"),
    }
}

fn settled(result: Value) -> Result<DurableCompletion, CompletionUnread> {
    Ok(DurableCompletion::Settled(result))
}

fn secs(seconds: u64) -> Duration {
    Duration::from_secs(seconds)
}

fn delivered() -> Value {
    json!({"status": "completed", "outputs": {"kept": [1, null, {"deep": "é"}]}})
}

/// Waits on [`DONE`] while its row stays pending, and delivers it after `after`.
async fn delivered_after(
    after: Duration,
    limit: Option<Duration>,
) -> (Result<Value, WaitFailure>, usize) {
    let waiter = Arc::default();
    let host = host(&waiter, Reads(Ok(DurableCompletion::Pending)));
    tokio::join!(host.wait(request(DONE, limit)), async {
        sleep(after).await;
        waiter.notify(DONE, &delivered())
    })
}

#[tokio::test(start_paused = true)]
async fn wait_returns_the_notified_result_unchanged() {
    assert_eq!(
        delivered_after(secs(1), Some(secs(60))).await,
        (Ok(delivered()), 1)
    );
}

#[tokio::test(start_paused = true)]
async fn wait_maps_a_missing_completion_to_not_registered() {
    let host = host(&Arc::default(), Reads(Ok(DurableCompletion::Missing)));
    assert_eq!(
        host.wait(request(DONE, Some(secs(60)))).await,
        Err(WaitFailure::NotRegistered)
    );
}

#[tokio::test(start_paused = true)]
async fn wait_maps_the_deadline_to_timed_out() {
    let host = host(&Arc::default(), Reads(Ok(DurableCompletion::Pending)));
    let started = Instant::now();
    assert_eq!(
        host.wait(request(DONE, Some(secs(7)))).await,
        Err(WaitFailure::TimedOut)
    );
    assert_eq!(started.elapsed(), secs(7));
}

#[tokio::test(start_paused = true)]
async fn wait_accepts_the_largest_duration() {
    assert_eq!(
        delivered_after(secs(3600), Some(Duration::MAX)).await,
        (Ok(delivered()), 1)
    );
}

/// The wait step's default limit is 600 seconds; no limit means none.
#[tokio::test(start_paused = true)]
async fn wait_without_a_limit_outlives_the_default_timeout() {
    assert_eq!(
        delivered_after(secs(3600), None).await,
        (Ok(delivered()), 1)
    );
}

#[tokio::test(start_paused = true)]
async fn dropping_the_wait_leaves_no_waiter() {
    let waiter = Arc::default();
    let host = host(&waiter, Reads(Ok(DurableCompletion::Pending)));
    let dropped = timeout(secs(1), host.wait(request(DONE, None))).await;
    assert!(dropped.is_err(), "the wait ended by itself: {dropped:?}");
    assert_eq!(waiter.notify(DONE, &delivered()), 0);
}

/// Ruling 50: a wait has no project, parent or ownership filter.
#[test]
fn wait_ignores_the_requesting_project_execution_and_session() {
    let Some(fx) = Fixture::new() else { return };
    let id = fx.execution_in(OTHER_PROJECT, "completed", Some(json!({"n": 1})), None);
    let host = host(
        &Arc::default(),
        fx.reads_with(Reads(Ok(DurableCompletion::Missing))),
    );
    let expected = json!({"status": "completed", "pipeline_name": NAME, "outputs": {"n": 1}});
    for session_id in [None, Some(FIRST), Some(Uuid::new_v4())] {
        let request = WaitRequest {
            session_id,
            ..request(id, Some(secs(5)))
        };
        assert_eq!(fx.run(host.wait(request)), Ok(expected.clone()));
    }
}

#[test]
fn a_settled_agent_run_answers_the_wait() {
    let Some(fx) = Fixture::new() else { return };
    let run = Uuid::new_v4();
    fx.sql(&format!(
        "INSERT INTO agent_runs (id, machine_id, parent_session_id, provider, prompt, status)
         VALUES ('{run}', '{MACHINE}', '{FIRST}', 'codex', 'fixture', 'success');"
    ));
    assert_eq!(
        fx.wait(run, Some(secs(5))),
        Ok(json!({"run_id": run, "status": "success"}))
    );
}

/// `_notify_completion` (`src/gobby/workflows/pipeline_executor_events.py:36-79`).
#[test]
fn a_completed_execution_reads_as_its_notified_result() {
    let Some(fx) = Fixture::new() else { return };
    let outputs = json!({"count": 2, "nested": {"list": [true, null]}});
    let id = fx.execution("completed", Some(outputs.clone()), None);
    assert_eq!(
        fx.read(id),
        settled(json!({"status": "completed", "pipeline_name": NAME, "outputs": outputs}))
    );
}

#[test]
fn a_failed_execution_reads_with_its_error() {
    let Some(fx) = Fixture::new() else { return };
    let id = fx.execution("failed", Some(json!({"error": "synthetic failure"})), None);
    // A step failure stores its row along with the run's error, which wins.
    fx.step(id, "broken", "failed");
    assert_eq!(
        fx.read(id),
        settled(json!({
            "status": "failed", "pipeline_name": NAME, "error": "synthetic failure",
        }))
    );
}

/// A run whose steps all ran but one failed keeps its outputs and stores no error
/// (`src/gobby/workflows/pipeline_executor.py:762-765`). Its wait must still fail.
#[test]
fn a_failed_steps_execution_rebuilds_its_error() {
    let Some(fx) = Fixture::new() else { return };
    for outputs in [
        json!({"partial": true}),
        json!({"error": "an output", "kept": 1}),
    ] {
        let id = fx.execution("failed", Some(outputs), None);
        fx.step(id, "fine", "completed");
        fx.step(id, "broken", "failed");
        assert_eq!(
            fx.read(id),
            settled(json!({
                "status": "failed",
                "pipeline_name": NAME,
                "error": "Pipeline has failed steps: broken",
            }))
        );
    }
}

/// A native writer's failure marker is the stored error. It wins over the outputs, even a
/// single string output named `error`, and over the failed steps. A NULL marker keeps the
/// reads above.
#[test]
fn a_stored_failure_marker_is_read_first() {
    let Some(fx) = Fixture::new() else { return };
    for (outputs, marker) in [
        (
            json!({"error": "an output"}),
            "Pipeline has failed steps: broken",
        ),
        (json!({"partial": true}), "synthetic marker"),
    ] {
        let id = fx.execution("failed", Some(outputs), None);
        fx.step(id, "broken", "failed");
        fx.query(
            "UPDATE pipeline_executions SET failure_error = $1 WHERE id = $2 RETURNING id",
            &[&marker, &id],
        );
        assert_eq!(
            fx.read(id),
            settled(json!({"status": "failed", "pipeline_name": NAME, "error": marker}))
        );
    }
}

#[test]
fn a_failed_execution_without_detail_reads_a_fixed_error() {
    let Some(fx) = Fixture::new() else { return };
    for outputs in [None, Some(json!({"error": 5}))] {
        let id = fx.execution("failed", outputs, None);
        assert_eq!(
            fx.read(id),
            settled(json!({
                "status": "failed",
                "pipeline_name": NAME,
                "error": "Pipeline execution failed",
            }))
        );
    }
}

#[test]
fn running_pending_and_waiting_approval_executions_are_pending() {
    let Some(fx) = Fixture::new() else { return };
    for status in ["running", "pending", "waiting_approval"] {
        let id = fx.execution(status, None, None);
        assert_eq!(fx.read(id), Ok(DurableCompletion::Pending), "{status}");
    }
}

/// Python leaves both waiting until the timeout.
#[test]
fn cancelled_and_interrupted_executions_settle() {
    let Some(fx) = Fixture::new() else { return };
    let id = fx.execution("cancelled", None, None);
    assert_eq!(
        fx.read(id),
        settled(json!({"status": "cancelled", "pipeline_name": NAME}))
    );
    let id = fx.execution("interrupted", None, None);
    assert_eq!(
        fx.read(id),
        settled(json!({
            "status": "interrupted",
            "pipeline_name": NAME,
            "error": "Daemon restarted while execution was in progress",
        }))
    );
}

#[test]
fn a_resumed_execution_is_pending_again() {
    let Some(fx) = Fixture::new() else { return };
    let id = fx.execution("failed", Some(json!({"error": "first"})), None);
    assert_eq!(
        fx.read(id),
        settled(json!({"status": "failed", "pipeline_name": NAME, "error": "first"}))
    );
    fx.run(fx.store().claim_failed_execution_for_resume(id))
        .expect("resume the run")
        .expect("the failed run");
    assert_eq!(fx.read(id), Ok(DurableCompletion::Pending));
}

#[test]
fn an_id_unknown_to_every_reader_is_missing() {
    let Some(fx) = Fixture::new() else { return };
    assert_eq!(fx.read(Uuid::new_v4()), Ok(DurableCompletion::Missing));
}

/// A database fault must not end a wait as an unknown completion.
#[test]
fn a_failed_read_is_not_missing() {
    let Some(fx) = Fixture::new() else { return };
    let unknown = Uuid::new_v4();
    for table in ["agent_runs", "pipeline_executions"] {
        fx.sql(&format!("ALTER TABLE {table} RENAME TO away"));
        assert_eq!(fx.read(unknown), Err(CompletionUnread), "{table}");
        // A reader after the broken one can still answer.
        let expansions = fx.reads_with(Knows(DONE, DurableCompletion::Pending));
        assert_eq!(
            fx.run(expansions.read(DONE)),
            Ok(DurableCompletion::Pending),
            "{table}"
        );
        fx.sql(&format!("ALTER TABLE away RENAME TO {table}"));
    }
    let expansions = fx.reads_with(Reads(Err(CompletionUnread)));
    assert_eq!(fx.run(expansions.read(unknown)), Err(CompletionUnread));
}

#[test]
fn the_expansion_reader_answers_for_its_own_ids() {
    let Some(fx) = Fixture::new() else { return };
    let result = json!({"status": "compiled", "run": {"id": DONE}});
    let reads = fx.reads_with(Knows(DONE, DurableCompletion::Settled(result.clone())));
    assert_eq!(fx.run(reads.read(DONE)), settled(result));
    assert_eq!(
        fx.run(reads.read(Uuid::new_v4())),
        Ok(DurableCompletion::Missing)
    );
}

/// Python's `wait_for` refuses a spent limit before it looks at the stored result.
#[test]
fn a_zero_limit_times_out_over_a_settled_row() {
    let Some(fx) = Fixture::new() else { return };
    let id = fx.execution("cancelled", None, None);
    let running = fx.execution("running", None, None);
    for id in [id, running] {
        assert_eq!(
            fx.wait(id, Some(Duration::ZERO)),
            Err(WaitFailure::TimedOut)
        );
    }
    assert_eq!(
        fx.wait(id, Some(secs(5))),
        Ok(json!({"status": "cancelled", "pipeline_name": NAME}))
    );
}

#[test]
fn a_zero_limit_on_an_unknown_id_is_not_registered() {
    let Some(fx) = Fixture::new() else { return };
    assert_eq!(
        fx.wait(Uuid::new_v4(), Some(Duration::ZERO)),
        Err(WaitFailure::NotRegistered)
    );
}
