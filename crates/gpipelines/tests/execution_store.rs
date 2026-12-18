use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_pipelines::executions::{
    CreateExecution, ExecutionFilter, ExecutionMetrics, ExecutionSearch, ExecutionStatus,
    ExecutionStore, PipelineExecution, pipeline_execution_definition_json,
};
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{DbUrlError, check_test_hub, database_url_for_tests};
use postgres::Client;
use serde_json::{Value, json};
use tokio::runtime::{Builder, Runtime};
use uuid::Uuid;

const PROJECT: Uuid = Uuid::from_u128(0x7720_0000_0000_4000_8000_0000_0000_0001);
const OTHER: Uuid = Uuid::from_u128(0x7720_0000_0000_4000_8000_0000_0000_0002);
const THIRD: Uuid = Uuid::from_u128(0x7720_0000_0000_4000_8000_0000_0000_0003);
const USER: Uuid = Uuid::from_u128(0x7720_0000_0000_4000_8000_0000_0000_0010);
const MACHINE: Uuid = Uuid::from_u128(0x7720_0000_0000_4000_8000_0000_0000_0011);
const SESSION_A: Uuid = Uuid::from_u128(0x7720_0000_0000_4000_8000_0000_0000_0021);
const SESSION_B: Uuid = Uuid::from_u128(0x7720_0000_0000_4000_8000_0000_0000_0022);

const RESTART_OUTPUT: &str = "Daemon restarted before or during pipeline execution";
const STALL_TRANSITION: &str = "Stalled executions can only remain running or transition to failed";
const STALL_MARKER: &str = "A stalled execution can only fail with a nonempty failure_error";

struct Fixture {
    pool: Arc<Pool>,
    runtime: Runtime,
    client: Client,
    _database: RunDatabase,
}

impl Fixture {
    fn new() -> Option<Self> {
        let url = match database_url_for_tests() {
            Ok(url) => url,
            Err(DbUrlError::Unset) => {
                eprintln!("skipped: DATABASE_URL is not set");
                return None;
            }
            Err(_) => panic!("invalid test database settings"),
        };
        let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
            .expect("test hub guard accepted the database settings");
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
        )
        .expect("start isolated migrated database");
        let mut client = connect_readwrite_without_grant(database.url())
            .expect("connect to isolated migrated database");
        client
            .batch_execute(&format!(
                "INSERT INTO users (id, email, name, password_hash) VALUES
                    ('{USER}', 'executions@example.test', 'Fixture', 'fixture');
                 INSERT INTO machines (id, hostname, owner_user_id) VALUES
                    ('{MACHINE}', 'executions-test', '{USER}');
                 INSERT INTO projects (id, name) VALUES
                    ('{PROJECT}', 'execution project'), ('{OTHER}', 'other project'),
                    ('{THIRD}', 'third project');
                 INSERT INTO sessions (id, external_id, machine_id, source, project_id) VALUES
                    ('{SESSION_A}', 'session-a', '{MACHINE}', 'codex', '{PROJECT}'),
                    ('{SESSION_B}', 'session-b', '{MACHINE}', 'codex', '{PROJECT}');"
            ))
            .expect("seed projects and sessions");
        let pool = Pool::build(
            database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-pipeline-execution-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .expect("build isolated test pool");
        Some(Self {
            pool: Arc::new(pool),
            runtime: Builder::new_current_thread().enable_all().build().unwrap(),
            client,
            _database: database,
        })
    }

    fn store(&self, project: Option<Uuid>) -> ExecutionStore {
        ExecutionStore::new(Arc::clone(&self.pool), project)
    }

    fn run<F: Future>(&self, future: F) -> F::Output {
        self.runtime.block_on(future)
    }

    /// Seed one execution whose timestamps are whole seconds before the statement time.
    fn seed_row(
        &mut self,
        id: Option<Uuid>,
        project: Uuid,
        name: &str,
        status: &str,
        created_age_secs: f64,
        updated_age_secs: f64,
    ) -> Uuid {
        self.client
            .query_one(
                "INSERT INTO pipeline_executions
                    (id, pipeline_name, project_id, status, created_at, updated_at)
                 VALUES (COALESCE($1::uuid, gen_random_uuid()), $2, $3, $4,
                         date_trunc('second', statement_timestamp())
                             - make_interval(secs => $5::float8),
                         date_trunc('second', statement_timestamp())
                             - make_interval(secs => $6::float8))
                 RETURNING id",
                &[
                    &id,
                    &name,
                    &project,
                    &status,
                    &created_age_secs,
                    &updated_age_secs,
                ],
            )
            .expect("seed execution")
            .get(0)
    }

    fn seed(&mut self, project: Uuid, name: &str, status: &str, age_secs: f64) -> Uuid {
        self.seed_row(None, project, name, status, age_secs, age_secs)
    }

    fn set(&mut self, id: Uuid, assignment: &str) {
        self.client
            .execute(
                &format!("UPDATE pipeline_executions SET {assignment} WHERE id = $1"),
                &[&id],
            )
            .expect("adjust seeded execution");
    }

    fn step(
        &mut self,
        execution: Uuid,
        step_id: &str,
        status: &str,
        error: Option<&str>,
        output: Option<&str>,
    ) {
        self.client
            .execute(
                "INSERT INTO step_executions (execution_id, step_id, status, error, output_json)
                 VALUES ($1, $2, $3, $4, $5::text::jsonb)",
                &[&execution, &step_id, &status, &error, &output],
            )
            .expect("seed step execution");
    }

    fn step_state(
        &mut self,
        execution: Uuid,
        step_id: &str,
    ) -> (String, Option<String>, Option<DateTime<Utc>>) {
        let row = self
            .client
            .query_one(
                "SELECT status, error, completed_at FROM step_executions
                 WHERE execution_id = $1 AND step_id = $2",
                &[&execution, &step_id],
            )
            .expect("read step execution");
        (row.get(0), row.get(1), row.get(2))
    }

    fn mutex(&mut self, task: u128, run: Uuid) {
        let task = Uuid::from_u128(0x7720_0000_0000_4000_8000_0000_0001_0000 + task);
        self.client
            .execute(
                "INSERT INTO tasks (id, project_id, title) VALUES ($1, $2, 'mutex holder')",
                &[&task, &PROJECT],
            )
            .expect("seed task");
        self.client
            .execute(
                "INSERT INTO task_dispatch_mutex (task_id, run_id) VALUES ($1, $2)",
                &[&task, &run],
            )
            .expect("seed dispatch mutex");
    }

    fn mutex_runs(&mut self) -> Vec<Uuid> {
        self.client
            .query(
                "SELECT run_id FROM task_dispatch_mutex ORDER BY run_id",
                &[],
            )
            .expect("read dispatch mutex")
            .iter()
            .map(|row| row.get(0))
            .collect()
    }

    fn status(&mut self, id: Uuid) -> String {
        self.client
            .query_one(
                "SELECT status FROM pipeline_executions WHERE id = $1",
                &[&id],
            )
            .expect("read status")
            .get(0)
    }

    fn updated_at(&mut self, id: Uuid) -> DateTime<Utc> {
        self.client
            .query_one(
                "SELECT updated_at FROM pipeline_executions WHERE id = $1",
                &[&id],
            )
            .expect("read updated_at")
            .get(0)
    }

    fn completed_at(&mut self, id: Uuid) -> Option<DateTime<Utc>> {
        self.client
            .query_one(
                "SELECT completed_at FROM pipeline_executions WHERE id = $1",
                &[&id],
            )
            .expect("read completed_at")
            .get(0)
    }

    fn json_column(&mut self, id: Uuid, column: &str) -> Option<Value> {
        self.client
            .query_one(
                &format!("SELECT {column} FROM pipeline_executions WHERE id = $1"),
                &[&id],
            )
            .expect("read json column")
            .get(0)
    }

    fn session_of(&mut self, id: Uuid) -> Option<Uuid> {
        self.client
            .query_one(
                "SELECT session_id FROM pipeline_executions WHERE id = $1",
                &[&id],
            )
            .expect("read session_id")
            .get(0)
    }

    fn execution_count(&mut self) -> i64 {
        self.client
            .query_one("SELECT count(*) FROM pipeline_executions", &[])
            .expect("count executions")
            .get(0)
    }

    fn db_time_ago(&mut self, secs: f64) -> DateTime<Utc> {
        self.client
            .query_one(
                "SELECT date_trunc('second', statement_timestamp())
                     - make_interval(secs => $1::float8)",
                &[&secs],
            )
            .expect("read database clock")
            .get(0)
    }
}

fn ids(rows: &[PipelineExecution]) -> Vec<Uuid> {
    rows.iter().map(|row| row.id).collect()
}

fn error_of<T>(result: Result<T, DomainError>) -> Option<(DomainErrorClass, String)> {
    result
        .err()
        .map(|error| (error.class(), error.message().to_owned()))
}

fn validation(message: impl Into<String>) -> Option<(DomainErrorClass, String)> {
    Some((DomainErrorClass::Validation, message.into()))
}

fn counts(pairs: &[(&str, i64)]) -> BTreeMap<String, i64> {
    pairs
        .iter()
        .map(|(status, count)| ((*status).to_owned(), *count))
        .collect()
}

fn alpha() -> ExecutionFilter<'static> {
    ExecutionFilter {
        pipeline_name: Some("alpha-pipeline"),
        ..ExecutionFilter::default()
    }
}

#[test]
fn definition_snapshot_reads_exact_run_across_projects() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let object = fixture.seed(OTHER, "alpha-pipeline", "running", 10.0);
    fixture.set(
        object,
        "definition_json = '{\"b\": 1, \"a\": [2, \"x\"]}'::jsonb",
    );
    let json_null = fixture.seed(PROJECT, "alpha-pipeline", "running", 10.0);
    fixture.set(json_null, "definition_json = 'null'::jsonb");
    let sql_null = fixture.seed(PROJECT, "alpha-pipeline", "running", 10.0);
    let scalar = fixture.seed(PROJECT, "alpha-pipeline", "running", 10.0);
    fixture.set(scalar, "definition_json = '\"plain\"'::jsonb");

    let read = |id| fixture.run(pipeline_execution_definition_json(&fixture.pool, id));
    assert_eq!(
        read(object),
        Ok(Some("{\"a\":[2,\"x\"],\"b\":1}".to_owned()))
    );
    assert_eq!(read(scalar), Ok(Some("plain".to_owned())));
    assert_eq!(read(json_null), Ok(None));
    assert_eq!(read(sql_null), Ok(None));
    assert_eq!(read(Uuid::from_u128(0xdead)), Ok(None));
}

#[test]
fn create_execution_inserts_pending_row_in_store_scope() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let parent = fixture.seed(PROJECT, "alpha-pipeline", "running", 10.0);
    let store = fixture.store(Some(PROJECT));
    let result = fixture.run(store.create_execution(CreateExecution {
        pipeline_name: "beta-pipeline".into(),
        inputs_json: Some("{\"k\": 1}".into()),
        session_id: Some(SESSION_A),
        parent_execution_id: Some(parent),
        continuation_prompt: Some("wake the caller".into()),
        definition_json: Some("{\"steps\": []}".into()),
        project_id: None,
    }));
    assert!(
        result.is_ok(),
        "create should insert a pending execution: {result:?}"
    );
    let row = result.unwrap();
    assert_eq!(row.pipeline_name, "beta-pipeline");
    assert_eq!(row.project_id, PROJECT);
    assert_eq!(row.status, ExecutionStatus::Pending);
    assert_eq!(row.inputs_json, Some(json!({"k": 1})));
    assert_eq!(row.outputs_json, None);
    assert_eq!(row.session_id, Some(SESSION_A));
    assert_eq!(row.parent_execution_id, Some(parent));
    assert_eq!(row.continuation_prompt.as_deref(), Some("wake the caller"));
    assert_eq!(row.definition_json, Some(json!({"steps": []})));
    assert_eq!(row.review_json, None);
    assert_eq!(row.resume_token, None);
    assert_eq!(row.completed_at, None);
    assert_eq!(row.created_at, row.updated_at);
    assert_eq!(fixture.status(row.id), "pending");
    assert_eq!(fixture.updated_at(row.id), row.updated_at);
    assert_eq!(
        fixture.json_column(row.id, "inputs_json"),
        Some(json!({"k": 1}))
    );
}

#[test]
fn create_execution_requires_project_scope_or_override() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let unscoped = fixture.store(None);
    let refused = fixture.run(unscoped.create_execution(CreateExecution {
        pipeline_name: "alpha-pipeline".into(),
        ..CreateExecution::default()
    }));
    assert_eq!(error_of(refused), validation("project_id is required"));
    assert_eq!(fixture.execution_count(), 0);

    let overridden = fixture.run(unscoped.create_execution(CreateExecution {
        pipeline_name: "alpha-pipeline".into(),
        project_id: Some(OTHER),
        ..CreateExecution::default()
    }));
    assert_eq!(overridden.map(|row| row.project_id), Ok(OTHER));

    let scoped = fixture.store(Some(PROJECT));
    let override_wins = fixture.run(scoped.create_execution(CreateExecution {
        pipeline_name: "alpha-pipeline".into(),
        project_id: Some(THIRD),
        ..CreateExecution::default()
    }));
    assert_eq!(override_wins.map(|row| row.project_id), Ok(THIRD));
    assert_eq!(fixture.execution_count(), 2);
}

#[test]
fn get_execution_maps_row_and_hides_other_projects_when_scoped() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let own = fixture.seed(PROJECT, "alpha-pipeline", "waiting_approval", 10.0);
    fixture.set(
        own,
        &format!(
            "resume_token = 'tok-get', session_id = '{SESSION_A}',
             outputs_json = '{{\"done\": false}}', review_json = '{{\"score\": 3}}',
             continuation_prompt = 'continue'"
        ),
    );
    let other = fixture.seed(OTHER, "alpha-pipeline", "running", 10.0);
    let scoped = fixture.store(Some(PROJECT));
    let found = fixture.run(scoped.get_execution(own)).unwrap();
    assert!(found.is_some(), "scoped get should return its own row");
    let row = found.unwrap();
    assert_eq!(row.id, own);
    assert_eq!(row.project_id, PROJECT);
    assert_eq!(row.status, ExecutionStatus::WaitingApproval);
    assert_eq!(row.resume_token.as_deref(), Some("tok-get"));
    assert_eq!(row.session_id, Some(SESSION_A));
    assert_eq!(row.outputs_json, Some(json!({"done": false})));
    assert_eq!(row.review_json, Some(json!({"score": 3})));
    assert_eq!(row.continuation_prompt.as_deref(), Some("continue"));
    assert_eq!(row.updated_at, fixture.updated_at(own));

    assert_eq!(fixture.run(scoped.get_execution(other)).unwrap(), None);
    let unscoped = fixture.store(None);
    let any = fixture.run(unscoped.get_execution(other)).unwrap();
    assert_eq!(any.map(|row| row.project_id), Some(OTHER));
}

#[test]
fn update_status_sets_completed_at_only_for_terminal_statuses() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let id = fixture.seed(PROJECT, "alpha-pipeline", "running", 300.0);
    let before = fixture.updated_at(id);
    let store = fixture.store(Some(PROJECT));

    let waiting = fixture
        .run(store.update_execution_status(
            id,
            ExecutionStatus::WaitingApproval,
            Some("tok-1"),
            None,
        ))
        .unwrap();
    assert!(
        waiting.is_some(),
        "a running execution should accept a status update"
    );
    let waiting = waiting.unwrap();
    assert_eq!(waiting.status, ExecutionStatus::WaitingApproval);
    assert_eq!(waiting.resume_token.as_deref(), Some("tok-1"));
    assert_eq!(waiting.completed_at, None);
    assert!(waiting.updated_at > before);

    let completed = fixture
        .run(store.update_execution_status(
            id,
            ExecutionStatus::Completed,
            None,
            Some("{\"ok\": true}"),
        ))
        .unwrap()
        .expect("completion update returns the row");
    assert_eq!(completed.status, ExecutionStatus::Completed);
    assert_eq!(completed.resume_token.as_deref(), Some("tok-1"));
    assert_eq!(completed.outputs_json, Some(json!({"ok": true})));
    assert!(completed.completed_at.is_some());
    assert_eq!(fixture.status(id), "completed");
}

#[test]
fn update_status_refuses_terminal_missing_and_out_of_scope_rows() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let id = fixture.seed(PROJECT, "alpha-pipeline", "running", 300.0);
    let cancelled = fixture.seed(PROJECT, "alpha-pipeline", "cancelled", 300.0);
    let foreign = fixture.seed(OTHER, "alpha-pipeline", "running", 300.0);
    let store = fixture.store(Some(PROJECT));

    let failed = fixture
        .run(store.update_execution_status(id, ExecutionStatus::Failed, None, None))
        .unwrap();
    assert_eq!(failed.map(|row| row.status), Some(ExecutionStatus::Failed));
    let failed_at = fixture.completed_at(id);
    assert!(failed_at.is_some());

    let reopened = fixture
        .run(store.update_execution_status(id, ExecutionStatus::Running, None, None))
        .unwrap();
    assert_eq!(reopened, None);
    assert_eq!(fixture.status(id), "failed");
    assert_eq!(fixture.completed_at(id), failed_at);
    let still_cancelled = fixture
        .run(store.update_execution_status(cancelled, ExecutionStatus::Completed, None, None))
        .unwrap();
    assert_eq!(still_cancelled, None);
    assert_eq!(fixture.status(cancelled), "cancelled");
    let hidden = fixture
        .run(store.update_execution_status(foreign, ExecutionStatus::Completed, None, None))
        .unwrap();
    assert_eq!(hidden, None);
    assert_eq!(fixture.status(foreign), "running");
    let missing = fixture
        .run(store.update_execution_status(
            Uuid::from_u128(0xdead),
            ExecutionStatus::Completed,
            None,
            None,
        ))
        .unwrap();
    assert_eq!(missing, None);
}

#[test]
fn update_stalled_pending_to_failed_completes_and_clears_dispatch_mutex() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let id = fixture.seed(PROJECT, "alpha-pipeline", "pending", 300.0);
    let bystander = fixture.seed(PROJECT, "alpha-pipeline", "pending", 300.0);
    fixture.mutex(1, id);
    fixture.mutex(2, bystander);
    let observed = fixture.updated_at(id);
    let store = fixture.store(Some(PROJECT));

    let result = fixture
        .run(store.update_stalled_execution_status(
            id,
            ExecutionStatus::Failed,
            ExecutionStatus::Pending,
            observed,
            Some("{\"error\": \"stalled\"}"),
            Some("stalled"),
        ))
        .unwrap();
    assert!(
        result.is_some(),
        "a current pending stall should fail the execution"
    );
    let row = result.unwrap();
    assert_eq!(row.status, ExecutionStatus::Failed);
    assert_eq!(row.failure_error.as_deref(), Some("stalled"));
    assert!(row.completed_at.is_some());
    assert!(row.updated_at > observed);
    assert_eq!(row.outputs_json, Some(json!({"error": "stalled"})));
    assert_eq!(fixture.mutex_runs(), vec![bystander]);
}

#[test]
fn update_stalled_status_is_a_compare_and_swap_on_observed_state() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let id = fixture.seed(PROJECT, "alpha-pipeline", "running", 300.0);
    fixture.set(id, "outputs_json = '{\"keep\": 1}'");
    fixture.mutex(1, id);
    let observed = fixture.updated_at(id);
    let stale = observed - chrono::Duration::seconds(1);
    let store = fixture.store(Some(PROJECT));

    let raced = fixture
        .run(store.update_stalled_execution_status(
            id,
            ExecutionStatus::Failed,
            ExecutionStatus::Running,
            stale,
            None,
            Some("stalled"),
        ))
        .unwrap();
    assert_eq!(raced, None);
    let wrong_status = fixture
        .run(store.update_stalled_execution_status(
            id,
            ExecutionStatus::Failed,
            ExecutionStatus::Pending,
            observed,
            None,
            Some("stalled"),
        ))
        .unwrap();
    assert_eq!(wrong_status, None);
    assert_eq!(fixture.status(id), "running");
    assert_eq!(fixture.updated_at(id), observed);

    let kept = fixture
        .run(store.update_stalled_execution_status(
            id,
            ExecutionStatus::Running,
            ExecutionStatus::Running,
            observed,
            None,
            None,
        ))
        .unwrap();
    assert!(kept.is_some(), "a current running stall may remain running");
    let row = kept.unwrap();
    assert_eq!(row.status, ExecutionStatus::Running);
    assert_eq!(row.completed_at, None);
    assert!(row.updated_at > observed);
    assert_eq!(row.outputs_json, Some(json!({"keep": 1})));
    assert_eq!(fixture.mutex_runs(), vec![id]);
}

#[test]
fn update_stalled_status_rejects_invalid_transitions_before_writing() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let id = fixture.seed(PROJECT, "alpha-pipeline", "running", 300.0);
    let observed = fixture.updated_at(id);
    let store = fixture.store(Some(PROJECT));
    for (status, observed_status) in [
        (ExecutionStatus::Completed, ExecutionStatus::Running),
        (ExecutionStatus::Running, ExecutionStatus::Pending),
        (ExecutionStatus::Pending, ExecutionStatus::Pending),
        (ExecutionStatus::Failed, ExecutionStatus::WaitingApproval),
    ] {
        let result = fixture.run(store.update_stalled_execution_status(
            id,
            status,
            observed_status,
            observed,
            None,
            None,
        ));
        assert_eq!(
            error_of(result),
            validation(STALL_TRANSITION),
            "{status:?} from {observed_status:?}"
        );
    }
    for (observed_status, marker) in [
        (ExecutionStatus::Running, None),
        (ExecutionStatus::Running, Some("")),
        (ExecutionStatus::Pending, None),
    ] {
        let result = fixture.run(store.update_stalled_execution_status(
            id,
            ExecutionStatus::Failed,
            observed_status,
            observed,
            Some("{\"error\": \"stalled\"}"),
            marker,
        ));
        assert_eq!(
            error_of(result),
            validation(STALL_MARKER),
            "failed from {observed_status:?} with {marker:?}"
        );
    }
    assert_eq!(fixture.status(id), "running");
    assert_eq!(fixture.updated_at(id), observed);
}

#[test]
fn claim_failed_execution_reopens_only_failed_rows_in_scope() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let id = fixture.seed(PROJECT, "alpha-pipeline", "failed", 300.0);
    fixture.set(id, "completed_at = updated_at");
    let foreign = fixture.seed(OTHER, "alpha-pipeline", "failed", 300.0);
    let before = fixture.updated_at(id);
    let store = fixture.store(Some(PROJECT));

    let claimed = fixture
        .run(store.claim_failed_execution_for_resume(id))
        .unwrap();
    assert!(
        claimed.is_some(),
        "the first resume caller claims the failed run"
    );
    let row = claimed.unwrap();
    assert_eq!(row.status, ExecutionStatus::Running);
    assert_eq!(row.completed_at, None);
    assert!(row.updated_at > before);

    assert_eq!(
        fixture
            .run(store.claim_failed_execution_for_resume(id))
            .unwrap(),
        None
    );
    assert_eq!(
        fixture
            .run(store.claim_failed_execution_for_resume(foreign))
            .unwrap(),
        None
    );
    assert_eq!(fixture.status(foreign), "failed");
}

#[test]
fn update_execution_session_writes_owner_or_reports_missing() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let id = fixture.seed(PROJECT, "alpha-pipeline", "running", 300.0);
    fixture.set(id, &format!("session_id = '{SESSION_A}'"));
    let foreign = fixture.seed(OTHER, "alpha-pipeline", "running", 300.0);
    let before = fixture.updated_at(id);
    let store = fixture.store(Some(PROJECT));

    assert_eq!(
        fixture.run(store.update_execution_session(id, SESSION_B)),
        Ok(())
    );
    assert_eq!(fixture.session_of(id), Some(SESSION_B));
    assert!(fixture.updated_at(id) > before);

    for missing in [foreign, Uuid::from_u128(0xdead)] {
        let result = fixture.run(store.update_execution_session(missing, SESSION_B));
        assert_eq!(
            error_of(result),
            Some((
                DomainErrorClass::Missing,
                format!("Pipeline execution {missing} was not found in current project scope"),
            ))
        );
    }
    assert_eq!(fixture.session_of(foreign), None);
}

struct ListSeeds {
    a: Uuid,
    b: Uuid,
    c: Uuid,
    d: Uuid,
}

fn seed_list_rows(fixture: &mut Fixture) -> ListSeeds {
    let a = fixture.seed(PROJECT, "alpha-pipeline", "running", 30.0);
    fixture.set(a, &format!("session_id = '{SESSION_A}'"));
    let b = fixture.seed(PROJECT, "alpha-pipeline", "completed", 20.0);
    fixture.set(b, &format!("parent_execution_id = '{a}'"));
    let c = fixture.seed(PROJECT, "beta-pipeline", "running", 10.0);
    let d = fixture.seed(OTHER, "alpha-pipeline", "running", 5.0);
    ListSeeds { a, b, c, d }
}

#[test]
fn list_executions_filters_orders_newest_first_and_pages() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let ListSeeds { a, b, c, d } = seed_list_rows(&mut fixture);
    let scoped = fixture.store(Some(PROJECT));
    let list = |store: &ExecutionStore, status, filter, limit, offset| {
        ids(&fixture
            .run(store.list_executions(status, filter, limit, offset))
            .unwrap())
    };
    let none = ExecutionFilter::default();
    assert_eq!(list(&scoped, None, none, 50, 0), vec![c, b, a]);
    assert_eq!(
        list(&scoped, Some(ExecutionStatus::Running), none, 50, 0),
        vec![c, a]
    );
    assert_eq!(list(&scoped, None, alpha(), 50, 0), vec![b, a]);
    let by_session = ExecutionFilter {
        session_id: Some(SESSION_A),
        ..none
    };
    assert_eq!(list(&scoped, None, by_session, 50, 0), vec![a]);
    let by_parent = ExecutionFilter {
        parent_execution_id: Some(a),
        ..none
    };
    assert_eq!(list(&scoped, None, by_parent, 50, 0), vec![b]);
    assert_eq!(list(&scoped, None, none, 1, 1), vec![b]);
    assert_eq!(list(&scoped, None, none, 50, 3), Vec::<Uuid>::new());
    let unscoped = fixture.store(None);
    assert_eq!(list(&unscoped, None, none, 50, 0), vec![d, c, b, a]);
}

#[test]
fn list_executions_rejects_non_positive_limit_and_negative_offset() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let store = fixture.store(Some(PROJECT));
    let none = ExecutionFilter::default();
    let zero = fixture.run(store.list_executions(None, none, 0, 0));
    assert_eq!(error_of(zero), validation("limit must be > 0, got 0"));
    let negative = fixture.run(store.list_executions(None, none, -3, 0));
    assert_eq!(error_of(negative), validation("limit must be > 0, got -3"));
    let offset = fixture.run(store.list_executions(None, none, 10, -1));
    assert_eq!(error_of(offset), validation("offset must be >= 0, got -1"));
}

#[test]
fn count_executions_applies_list_filters_without_paging() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let ListSeeds { a, .. } = seed_list_rows(&mut fixture);
    let scoped = fixture.store(Some(PROJECT));
    let none = ExecutionFilter::default();
    let count = |store: &ExecutionStore, status, filter| {
        fixture.run(store.count_executions(status, filter)).unwrap()
    };
    assert_eq!(count(&scoped, None, none), 3);
    assert_eq!(count(&scoped, Some(ExecutionStatus::Running), none), 2);
    assert_eq!(count(&scoped, None, alpha()), 2);
    let by_parent = ExecutionFilter {
        parent_execution_id: Some(a),
        ..none
    };
    assert_eq!(count(&scoped, None, by_parent), 1);
    assert_eq!(count(&fixture.store(None), None, alpha()), 3);
}

#[test]
fn recovery_project_ids_ignore_store_scope_and_page_by_uuid() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    fixture.seed(PROJECT, "alpha-pipeline", "running", 10.0);
    fixture.seed(PROJECT, "alpha-pipeline", "pending", 10.0);
    fixture.seed(OTHER, "alpha-pipeline", "interrupted", 10.0);
    fixture.seed(THIRD, "alpha-pipeline", "completed", 10.0);
    fixture.seed(THIRD, "alpha-pipeline", "waiting_approval", 10.0);
    let store = fixture.store(Some(PROJECT));

    let page = |limit, after| {
        fixture
            .run(store.list_recovery_project_ids(limit, after))
            .unwrap()
    };
    assert_eq!(page(10, None), vec![PROJECT, OTHER]);
    assert_eq!(page(1, None), vec![PROJECT]);
    assert_eq!(page(1, Some(PROJECT)), vec![OTHER]);
    assert_eq!(page(10, Some(OTHER)), Vec::<Uuid>::new());
    let refused = fixture.run(store.list_recovery_project_ids(0, None));
    assert_eq!(error_of(refused), validation("limit must be > 0, got 0"));
}

fn seed_summary_rows(fixture: &mut Fixture) {
    fixture.seed(PROJECT, "alpha-pipeline", "running", 40.0);
    fixture.seed(PROJECT, "alpha-pipeline", "running", 30.0);
    fixture.seed(PROJECT, "alpha-pipeline", "completed", 20.0);
    fixture.seed(PROJECT, "beta-pipeline", "failed", 10.0);
    fixture.seed(OTHER, "alpha-pipeline", "running", 5.0);
}

#[test]
fn execution_metrics_total_honours_status_but_summary_does_not() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    seed_summary_rows(&mut fixture);
    let store = fixture.store(Some(PROJECT));
    let running = fixture
        .run(store.execution_metrics(Some(ExecutionStatus::Running), alpha()))
        .unwrap();
    assert_eq!(
        running,
        ExecutionMetrics {
            total: 2,
            summary: counts(&[("completed", 1), ("running", 2)]),
        }
    );
    let all = fixture
        .run(store.execution_metrics(None, ExecutionFilter::default()))
        .unwrap();
    assert_eq!(
        all,
        ExecutionMetrics {
            total: 4,
            summary: counts(&[("completed", 1), ("failed", 1), ("running", 2)]),
        }
    );
    let unscoped = fixture
        .run(
            fixture
                .store(None)
                .execution_metrics(Some(ExecutionStatus::Running), ExecutionFilter::default()),
        )
        .unwrap();
    assert_eq!(unscoped.total, 3);
}

#[test]
fn status_summary_groups_the_filtered_scope() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    seed_summary_rows(&mut fixture);
    let store = fixture.store(Some(PROJECT));
    let summary = |filter| {
        fixture
            .run(store.status_summary_for_executions(filter))
            .unwrap()
    };
    assert_eq!(
        summary(ExecutionFilter::default()),
        counts(&[("completed", 1), ("failed", 1), ("running", 2)])
    );
    assert_eq!(
        summary(ExecutionFilter {
            pipeline_name: Some("beta-pipeline"),
            ..ExecutionFilter::default()
        }),
        counts(&[("failed", 1)])
    );
}

#[test]
fn count_by_status_groups_the_store_scope() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    seed_summary_rows(&mut fixture);
    let scoped = fixture
        .run(fixture.store(Some(PROJECT)).count_by_status())
        .unwrap();
    assert_eq!(
        scoped,
        counts(&[("completed", 1), ("failed", 1), ("running", 2)])
    );
    let unscoped = fixture.run(fixture.store(None).count_by_status()).unwrap();
    assert_eq!(
        unscoped,
        counts(&[("completed", 1), ("failed", 1), ("running", 3)])
    );
}

#[test]
fn unreviewed_completions_are_terminal_unreviewed_and_null_completion_first() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let completed = fixture.seed(PROJECT, "alpha-pipeline", "completed", 100.0);
    fixture.set(
        completed,
        "completed_at = statement_timestamp() - interval '30 seconds'",
    );
    let failed = fixture.seed(PROJECT, "alpha-pipeline", "failed", 100.0);
    fixture.set(
        failed,
        "completed_at = statement_timestamp() - interval '10 seconds'",
    );
    let cancelled = fixture.seed(PROJECT, "alpha-pipeline", "cancelled", 100.0);
    let reviewed = fixture.seed(PROJECT, "alpha-pipeline", "completed", 100.0);
    fixture.set(
        reviewed,
        "completed_at = statement_timestamp(), review_json = '{\"score\": 1}'",
    );
    fixture.seed(PROJECT, "alpha-pipeline", "running", 100.0);
    fixture.seed(PROJECT, "alpha-pipeline", "interrupted", 100.0);
    let foreign = fixture.seed(OTHER, "alpha-pipeline", "completed", 100.0);
    fixture.set(foreign, "completed_at = statement_timestamp()");
    let store = fixture.store(Some(PROJECT));

    let unreviewed = |limit| {
        ids(&fixture
            .run(store.get_unreviewed_completions(limit))
            .unwrap())
    };
    assert_eq!(unreviewed(10), vec![cancelled, failed, completed]);
    assert_eq!(unreviewed(1), vec![cancelled]);
}

#[test]
fn store_review_writes_scoped_row_and_silently_skips_others() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let id = fixture.seed(PROJECT, "alpha-pipeline", "completed", 300.0);
    let foreign = fixture.seed(OTHER, "alpha-pipeline", "completed", 300.0);
    let before = fixture.updated_at(id);
    let store = fixture.store(Some(PROJECT));

    assert_eq!(
        fixture.run(store.store_review(id, "{\"score\": 5}")),
        Ok(())
    );
    assert_eq!(
        fixture.json_column(id, "review_json"),
        Some(json!({"score": 5}))
    );
    assert!(fixture.updated_at(id) > before);

    assert_eq!(
        fixture.run(store.store_review(foreign, "{\"score\": 1}")),
        Ok(())
    );
    assert_eq!(fixture.json_column(foreign, "review_json"), None);
    assert_eq!(
        fixture.run(store.store_review(Uuid::from_u128(0xdead), "{}")),
        Ok(())
    );
}

#[test]
fn search_matches_names_step_errors_and_outputs_once_per_execution() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let named = fixture.seed(PROJECT, "alpha-deploy", "completed", 30.0);
    let errored = fixture.seed(PROJECT, "beta-pipeline", "failed", 20.0);
    fixture.step(
        errored,
        "first",
        "failed",
        Some("boom: deploy failed"),
        None,
    );
    fixture.step(errored, "second", "failed", Some("deploy again"), None);
    let output = fixture.seed(PROJECT, "gamma-pipeline", "completed", 10.0);
    fixture.step(
        output,
        "only",
        "completed",
        None,
        Some("{\"note\": \"deploy\"}"),
    );
    fixture.seed(PROJECT, "delta-pipeline", "completed", 5.0);
    let store = fixture.store(Some(PROJECT));

    let search = |search, limit, offset| {
        ids(&fixture
            .run(store.search_executions(search, limit, offset))
            .unwrap())
    };
    let count = |search| fixture.run(store.count_search_executions(search)).unwrap();
    let default = ExecutionSearch::new("deploy");
    assert_eq!(search(default, 20, 0), vec![errored, named]);
    assert_eq!(count(default), 2);
    let outputs = ExecutionSearch {
        search_outputs: true,
        ..default
    };
    assert_eq!(search(outputs, 20, 0), vec![output, errored, named]);
    assert_eq!(count(outputs), 3);
    let names_only = ExecutionSearch {
        search_errors: false,
        ..default
    };
    assert_eq!(search(names_only, 20, 0), vec![named]);
    assert_eq!(count(names_only), 1);
    assert_eq!(search(outputs, 1, 1), vec![errored]);
    assert_eq!(
        search(ExecutionSearch::new("DEPLOY"), 20, 0),
        Vec::<Uuid>::new()
    );
}

#[test]
fn search_rejects_non_positive_limit_and_negative_offset() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let store = fixture.store(Some(PROJECT));
    let search = ExecutionSearch::new("alpha");
    let zero = fixture.run(store.search_executions(search, 0, 0));
    assert_eq!(error_of(zero), validation("limit must be > 0, got 0"));
    let offset = fixture.run(store.search_executions(search, 20, -2));
    assert_eq!(error_of(offset), validation("offset must be >= 0, got -2"));
}

#[test]
fn search_treats_like_wildcards_and_backslash_literally() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let percent = fixture.seed(PROJECT, "rate-50%-pipeline", "completed", 60.0);
    fixture.seed(PROJECT, "rate-500-pipeline", "completed", 50.0);
    let underscore = fixture.seed(PROJECT, "under_score", "completed", 40.0);
    fixture.seed(PROJECT, "underXscore", "completed", 30.0);
    let backslash = fixture.seed(PROJECT, "back\\slash", "completed", 20.0);
    fixture.seed(PROJECT, "backslash", "completed", 10.0);
    let store = fixture.store(Some(PROJECT));

    let search = |query| {
        ids(&fixture
            .run(store.search_executions(ExecutionSearch::new(query), 20, 0))
            .unwrap())
    };
    assert_eq!(search("50%"), vec![percent]);
    assert_eq!(search("r_s"), vec![underscore]);
    assert_eq!(search("k\\s"), vec![backslash]);
    assert_eq!(search("%"), vec![percent]);
    assert_eq!(
        fixture
            .run(store.count_search_executions(ExecutionSearch::new("_")))
            .unwrap(),
        1
    );
}

#[test]
fn search_status_and_project_clauses_bind_every_or_branch() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    fixture.seed(PROJECT, "match-completed", "completed", 40.0);
    let step_match = fixture.seed(PROJECT, "zeta-pipeline", "running", 30.0);
    fixture.step(step_match, "only", "failed", Some("match in error"), None);
    let output_match = fixture.seed(PROJECT, "eta-pipeline", "running", 25.0);
    fixture.step(
        output_match,
        "only",
        "completed",
        None,
        Some("{\"v\": \"match\"}"),
    );
    let name_match = fixture.seed(PROJECT, "match-running", "running", 20.0);
    let foreign = fixture.seed(OTHER, "theta-pipeline", "running", 10.0);
    fixture.step(foreign, "only", "failed", Some("match in error"), None);
    fixture.step(
        foreign,
        "two",
        "completed",
        None,
        Some("{\"v\": \"match\"}"),
    );
    fixture.seed(OTHER, "match-foreign", "running", 5.0);
    let store = fixture.store(Some(PROJECT));

    let running = ExecutionSearch {
        search_outputs: true,
        status: Some(ExecutionStatus::Running),
        ..ExecutionSearch::new("match")
    };
    assert_eq!(
        ids(&fixture
            .run(store.search_executions(running, 20, 0))
            .unwrap()),
        vec![name_match, output_match, step_match]
    );
    assert_eq!(
        fixture.run(store.count_search_executions(running)).unwrap(),
        3
    );
}

#[test]
fn resume_token_lookup_is_scoped() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let own = fixture.seed(PROJECT, "alpha-pipeline", "waiting_approval", 10.0);
    fixture.set(own, "resume_token = 'tok-own'");
    let foreign = fixture.seed(OTHER, "alpha-pipeline", "waiting_approval", 10.0);
    fixture.set(foreign, "resume_token = 'tok-other'");
    let scoped = fixture.store(Some(PROJECT));
    let lookup = |store: &ExecutionStore, token| {
        fixture
            .run(store.get_execution_by_resume_token(token))
            .unwrap()
            .map(|row| row.id)
    };
    assert_eq!(lookup(&scoped, "tok-own"), Some(own));
    assert_eq!(lookup(&scoped, "tok-other"), None);
    assert_eq!(lookup(&scoped, "tok-missing"), None);
    assert_eq!(lookup(&fixture.store(None), "tok-other"), Some(foreign));
}

const REF_A: Uuid = Uuid::from_u128(0xaaaa_1111_0000_4000_8000_0000_0000_0001);
const REF_B: Uuid = Uuid::from_u128(0xaaaa_2222_0000_4000_8000_0000_0000_0002);
const REF_C: Uuid = Uuid::from_u128(0xbbbb_1111_0000_4000_8000_0000_0000_0003);

#[test]
fn resolve_reference_accepts_full_uuid_and_unique_prefix() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    fixture.seed_row(
        Some(REF_A),
        PROJECT,
        "alpha-pipeline",
        "running",
        10.0,
        10.0,
    );
    fixture.seed_row(
        Some(REF_C),
        PROJECT,
        "alpha-pipeline",
        "running",
        10.0,
        10.0,
    );
    let store = fixture.store(Some(PROJECT));
    let resolve = |reference: &str| fixture.run(store.resolve_execution_reference(reference));
    assert_eq!(resolve(&REF_A.to_string()), Ok(REF_A));
    assert_eq!(resolve(&REF_A.to_string().to_uppercase()), Ok(REF_A));
    assert_eq!(resolve("bbbb"), Ok(REF_C));
    assert_eq!(resolve("aaaa1111-0000"), Ok(REF_A));
}

#[test]
fn resolve_reference_reports_ambiguous_and_missing_within_scope() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    fixture.seed_row(
        Some(REF_A),
        PROJECT,
        "alpha-pipeline",
        "running",
        10.0,
        10.0,
    );
    fixture.seed_row(Some(REF_B), OTHER, "alpha-pipeline", "running", 10.0, 10.0);
    let unscoped = fixture.store(None);
    let scoped = fixture.store(Some(PROJECT));
    let ambiguous = fixture.run(unscoped.resolve_execution_reference("aaaa"));
    assert_eq!(
        error_of(ambiguous),
        validation("Execution reference is ambiguous: aaaa")
    );
    assert_eq!(
        fixture.run(scoped.resolve_execution_reference("aaaa")),
        Ok(REF_A)
    );
    let missing = fixture.run(scoped.resolve_execution_reference("cccc"));
    assert_eq!(
        error_of(missing),
        validation("Cannot resolve execution reference: cccc")
    );
    let hidden = REF_B.to_string();
    let out_of_scope = fixture.run(scoped.resolve_execution_reference(&hidden));
    assert_eq!(
        error_of(out_of_scope),
        validation(format!("Cannot resolve execution reference: {hidden}"))
    );
}

#[test]
fn resolve_reference_treats_like_wildcards_literally() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    fixture.seed_row(
        Some(REF_A),
        PROJECT,
        "alpha-pipeline",
        "running",
        10.0,
        10.0,
    );
    let store = fixture.store(Some(PROJECT));
    assert_eq!(
        fixture.run(store.resolve_execution_reference("aaaa")),
        Ok(REF_A)
    );
    for reference in ["%", "_", "aaaa%", "____1111", "\\"] {
        let result = fixture.run(store.resolve_execution_reference(reference));
        assert_eq!(
            error_of(result),
            validation(format!("Cannot resolve execution reference: {reference}"))
        );
    }
}

#[test]
fn interrupt_stale_recovers_running_and_stale_pending_rows() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let running = fixture.seed(PROJECT, "alpha-pipeline", "running", 600.0);
    fixture.step(running, "live", "running", None, None);
    fixture.step(running, "done", "completed", None, None);
    let stale_pending = fixture.seed(PROJECT, "alpha-pipeline", "pending", 300.0);
    fixture.step(stale_pending, "queued", "running", None, None);
    let fresh_pending = fixture.seed(PROJECT, "alpha-pipeline", "pending", 10.0);
    let waiting = fixture.seed(PROJECT, "alpha-pipeline", "waiting_approval", 600.0);
    let interrupted = fixture.seed(PROJECT, "alpha-pipeline", "interrupted", 600.0);
    let foreign = fixture.seed(OTHER, "alpha-pipeline", "running", 600.0);
    fixture.step(foreign, "live", "running", None, None);
    fixture.mutex(1, running);
    fixture.mutex(2, stale_pending);
    fixture.mutex(3, fresh_pending);
    let running_before = fixture.updated_at(running);
    let store = fixture.store(Some(PROJECT));

    let recovered = fixture
        .run(store.interrupt_stale_running_executions(&[], 120, None))
        .unwrap();
    assert_eq!(recovered, 2);
    for id in [running, stale_pending] {
        assert_eq!(fixture.status(id), "interrupted");
        assert_eq!(
            fixture.json_column(id, "outputs_json"),
            Some(json!({"error": RESTART_OUTPUT}))
        );
        assert_eq!(fixture.completed_at(id), None);
    }
    assert!(fixture.updated_at(running) > running_before);
    let (status, error, completed_at) = fixture.step_state(running, "live");
    assert_eq!(
        (status.as_str(), error.as_deref()),
        ("failed", Some("Daemon restarted"))
    );
    assert!(completed_at.is_some());
    assert_eq!(fixture.step_state(running, "done").0, "completed");
    assert_eq!(fixture.step_state(stale_pending, "queued").0, "running");
    assert_eq!(fixture.status(fresh_pending), "pending");
    assert_eq!(fixture.status(waiting), "waiting_approval");
    assert_eq!(fixture.status(interrupted), "interrupted");
    assert_eq!(fixture.status(foreign), "running");
    assert_eq!(fixture.step_state(foreign, "live").0, "running");
    assert_eq!(fixture.mutex_runs(), vec![fresh_pending]);
}

#[test]
fn interrupt_stale_honours_exclusions_and_creation_cutoff() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let old = fixture.seed(PROJECT, "alpha-pipeline", "running", 300.0);
    fixture.step(old, "live", "running", None, None);
    let excluded = fixture.seed(PROJECT, "alpha-pipeline", "running", 300.0);
    fixture.step(excluded, "live", "running", None, None);
    let admitted_after = fixture.seed_row(None, PROJECT, "alpha-pipeline", "running", 0.0, 0.0);
    fixture.step(admitted_after, "live", "running", None, None);
    let cutoff = fixture.db_time_ago(60.0);
    let store = fixture.store(Some(PROJECT));

    let recovered = fixture
        .run(store.interrupt_stale_running_executions(&[excluded], 120, Some(cutoff)))
        .unwrap();
    assert_eq!(recovered, 1);
    assert_eq!(fixture.status(old), "interrupted");
    assert_eq!(fixture.step_state(old, "live").0, "failed");
    for untouched in [excluded, admitted_after] {
        assert_eq!(fixture.status(untouched), "running");
        assert_eq!(fixture.step_state(untouched, "live").0, "running");
    }
}

#[test]
fn fail_stale_marks_failed_without_completed_at_across_unscoped_projects() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let own = fixture.seed(PROJECT, "alpha-pipeline", "running", 600.0);
    fixture.set(own, "outputs_json = '{\"keep\": 1}'");
    let foreign = fixture.seed(OTHER, "alpha-pipeline", "running", 600.0);
    let excluded = fixture.seed(OTHER, "alpha-pipeline", "running", 600.0);
    let fresh_pending = fixture.seed(PROJECT, "alpha-pipeline", "pending", 10.0);
    let store = fixture.store(None);

    let failed = fixture
        .run(store.fail_stale_running_executions(&[excluded], 120))
        .unwrap();
    assert_eq!(failed, 2);
    for id in [own, foreign] {
        assert_eq!(fixture.status(id), "failed");
        assert_eq!(fixture.completed_at(id), None);
        assert_eq!(
            fixture.json_column(id, "outputs_json"),
            Some(json!({"error": RESTART_OUTPUT}))
        );
    }
    assert_eq!(fixture.status(excluded), "running");
    assert_eq!(fixture.status(fresh_pending), "pending");
}

#[test]
fn stalled_executions_are_active_rows_idle_past_threshold_oldest_first() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let pending = fixture.seed_row(None, PROJECT, "alpha-pipeline", "pending", 900.0, 400.0);
    let running = fixture.seed_row(None, PROJECT, "alpha-pipeline", "running", 900.0, 200.0);
    fixture.seed_row(None, PROJECT, "alpha-pipeline", "running", 900.0, 10.0);
    fixture.seed_row(
        None,
        PROJECT,
        "alpha-pipeline",
        "waiting_approval",
        900.0,
        500.0,
    );
    fixture.seed_row(None, PROJECT, "alpha-pipeline", "interrupted", 900.0, 500.0);
    fixture.seed_row(None, OTHER, "alpha-pipeline", "running", 900.0, 300.0);
    let store = fixture.store(Some(PROJECT));
    let stalled = fixture.run(store.get_stalled_executions(60)).unwrap();
    assert_eq!(ids(&stalled), vec![pending, running]);
}
