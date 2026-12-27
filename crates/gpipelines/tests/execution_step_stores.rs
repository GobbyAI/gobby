use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_pipelines::executions::{
    CompletionSubscriberStore, ExecutionStatus, ExecutionStore, HistoryBlocker, HistoryStatus,
    HistorySummary, StepExecution, StepStatus, StepUpdate,
};
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{DbUrlError, check_test_hub, database_url_for_tests};
use postgres::Client;
use serde_json::json;
use tokio::runtime::{Builder, Runtime};
use uuid::Uuid;

const PROJECT: Uuid = Uuid::from_u128(0x7730_0000_0000_4000_8000_0000_0000_0001);
const OTHER: Uuid = Uuid::from_u128(0x7730_0000_0000_4000_8000_0000_0000_0002);
/// A project id with no `projects` row.
const ABSENT: Uuid = Uuid::from_u128(0x7730_0000_0000_4000_8000_0000_0000_0009);
const USER: Uuid = Uuid::from_u128(0x7730_0000_0000_4000_8000_0000_0000_0010);
const MACHINE: Uuid = Uuid::from_u128(0x7730_0000_0000_4000_8000_0000_0000_0011);
const PARENT_SESSION: Uuid = Uuid::from_u128(0x7730_0000_0000_4000_8000_0000_0000_0021);
const S1: Uuid = Uuid::from_u128(0x7730_0000_0000_4000_8000_0000_0000_0031);
const S2: Uuid = Uuid::from_u128(0x7730_0000_0000_4000_8000_0000_0000_0032);
const S3: Uuid = Uuid::from_u128(0x7730_0000_0000_4000_8000_0000_0000_0033);

const DECISION_ONLY: &str = "Approval decisions must reset or fail the step";
const NAME_REQUIRED: &str = "pipeline_name must not be empty";
const SCOPE_REQUIRED: &str = "Pipeline execution history cleanup requires a project scope";

struct Fixture {
    pool: Arc<Pool>,
    runtime: Runtime,
    client: Client,
    next_session: u128,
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
                    ('{USER}', 'steps@example.test', 'Fixture', 'fixture');
                 INSERT INTO machines (id, hostname, owner_user_id) VALUES
                    ('{MACHINE}', 'steps-test', '{USER}');
                 INSERT INTO projects (id, name) VALUES
                    ('{PROJECT}', 'step project'), ('{OTHER}', 'other project');
                 INSERT INTO sessions (id, external_id, machine_id, source, project_id) VALUES
                    ('{PARENT_SESSION}', 'parent-session', '{MACHINE}', 'codex', '{PROJECT}');"
            ))
            .expect("seed projects and sessions");
        let pool = Pool::build(
            database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-pipeline-step-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .expect("build isolated test pool");
        Some(Self {
            pool: Arc::new(pool),
            runtime: Builder::new_current_thread().enable_all().build().unwrap(),
            client,
            next_session: 0,
            _database: database,
        })
    }

    fn store(&self, project: Option<Uuid>) -> ExecutionStore {
        ExecutionStore::new(Arc::clone(&self.pool), project)
    }

    fn subscribers(&self) -> CompletionSubscriberStore {
        CompletionSubscriberStore::new(Arc::clone(&self.pool))
    }

    fn run<F: Future>(&self, future: F) -> F::Output {
        self.runtime.block_on(future)
    }

    /// A fresh waiting-session id; subscriber rows carry no session foreign key.
    fn waiter(&mut self) -> Uuid {
        self.next_session += 1;
        Uuid::from_u128(0x7730_0000_0000_4000_8000_0000_0001_0000 + self.next_session)
    }

    /// Seed one execution created `age_secs` before the statement time.
    fn execution(
        &mut self,
        project: Uuid,
        name: &str,
        status: &str,
        parent: Option<Uuid>,
        age_secs: f64,
    ) -> Uuid {
        self.client
            .query_one(
                "INSERT INTO pipeline_executions
                    (id, pipeline_name, project_id, status, parent_execution_id,
                     created_at, updated_at)
                 VALUES (gen_random_uuid(), $1, $2, $3, $4,
                         statement_timestamp() - make_interval(secs => $5::float8),
                         statement_timestamp() - make_interval(secs => $5::float8))
                 RETURNING id",
                &[&name, &project, &status, &parent, &age_secs],
            )
            .expect("seed execution")
            .get(0)
    }

    fn execution_exists(&mut self, id: Uuid) -> bool {
        self.client
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM pipeline_executions WHERE id = $1)",
                &[&id],
            )
            .expect("read execution existence")
            .get(0)
    }

    fn step(&mut self, execution: Uuid, step_id: &str, status: &str) -> i32 {
        self.client
            .query_one(
                "INSERT INTO step_executions (execution_id, step_id, status)
                 VALUES ($1, $2, $3) RETURNING id",
                &[&execution, &step_id, &status],
            )
            .expect("seed step execution")
            .get(0)
    }

    fn set_step(&mut self, id: i32, assignment: &str) {
        self.client
            .execute(
                &format!("UPDATE step_executions SET {assignment} WHERE id = $1"),
                &[&id],
            )
            .expect("adjust seeded step");
    }

    /// A waiting step holding `token`, started `started_age_secs` ago with a timeout.
    fn waiting_step(
        &mut self,
        execution: Uuid,
        step_id: &str,
        token: &str,
        started_age_secs: f64,
        timeout_secs: i32,
    ) -> i32 {
        let id = self.step(execution, step_id, "waiting_approval");
        self.client
            .execute(
                "UPDATE step_executions
                 SET approval_token = $2,
                     started_at = statement_timestamp() - make_interval(secs => $3::float8),
                     approval_timeout_seconds = $4
                 WHERE id = $1",
                &[&id, &token, &started_age_secs, &timeout_secs],
            )
            .expect("arm waiting step");
        id
    }

    fn step_row(&mut self, id: i32) -> Option<StepExecution> {
        self.client
            .query_opt(
                "SELECT id, execution_id, step_id, status, started_at, completed_at,
                        input_json, output_json, error, approval_token, approved_by,
                        approved_at, approval_timeout_seconds
                 FROM step_executions WHERE id = $1",
                &[&id],
            )
            .expect("read step execution")
            .map(|row| StepExecution {
                id: row.get(0),
                execution_id: row.get(1),
                step_id: row.get(2),
                status: step_status(row.get(3)),
                started_at: row.get(4),
                completed_at: row.get(5),
                input_json: row.get(6),
                output_json: row.get(7),
                error: row.get(8),
                approval_token: row.get(9),
                approved_by: row.get(10),
                approved_at: row.get(11),
                approval_timeout_seconds: row.get(12),
            })
    }

    fn step_count(&mut self, execution: Uuid) -> i64 {
        self.client
            .query_one(
                "SELECT count(*) FROM step_executions WHERE execution_id = $1",
                &[&execution],
            )
            .expect("count steps")
            .get(0)
    }

    fn agent_run(&mut self, status: &str) -> Uuid {
        self.client
            .query_one(
                "INSERT INTO agent_runs
                    (id, machine_id, parent_session_id, provider, prompt, status)
                 VALUES (gen_random_uuid(), $1, $2, 'fixture', '', $3)
                 RETURNING id",
                &[&MACHINE, &PARENT_SESSION, &status],
            )
            .expect("seed agent run")
            .get(0)
    }

    fn set_run(&mut self, id: Uuid, assignment: &str) {
        self.client
            .execute(
                &format!("UPDATE agent_runs SET {assignment} WHERE id = $1"),
                &[&id],
            )
            .expect("adjust seeded agent run");
    }

    fn subscribe(&mut self, completion: Uuid, session: Uuid) {
        self.client
            .execute(
                "INSERT INTO completion_subscribers (completion_id, session_id) VALUES ($1, $2)",
                &[&completion, &session],
            )
            .expect("seed completion subscriber");
    }

    fn subscriber_rows(&mut self) -> Vec<(Uuid, Uuid)> {
        self.client
            .query(
                "SELECT completion_id, session_id FROM completion_subscribers
                 ORDER BY completion_id, session_id",
                &[],
            )
            .expect("read completion subscribers")
            .iter()
            .map(|row| (row.get(0), row.get(1)))
            .collect()
    }
}

fn step_status(stored: &str) -> StepStatus {
    match stored {
        "pending" => StepStatus::Pending,
        "running" => StepStatus::Running,
        "waiting_approval" => StepStatus::WaitingApproval,
        "completed" => StepStatus::Completed,
        "failed" => StepStatus::Failed,
        "skipped" => StepStatus::Skipped,
        "cancelled" => StepStatus::Cancelled,
        other => panic!("unexpected stored step status {other}"),
    }
}

fn error_of<T>(result: Result<T, DomainError>) -> Option<(DomainErrorClass, String)> {
    result
        .err()
        .map(|error| (error.class(), error.message().to_owned()))
}

fn validation(message: impl Into<String>) -> Option<(DomainErrorClass, String)> {
    Some((DomainErrorClass::Validation, message.into()))
}

fn step_ids(rows: &[StepExecution]) -> Vec<i32> {
    rows.iter().map(|row| row.id).collect()
}

fn sorted(mut ids: Vec<Uuid>) -> Vec<Uuid> {
    ids.sort();
    ids
}

fn counts(pairs: &[(&str, i64)]) -> BTreeMap<String, i64> {
    pairs
        .iter()
        .map(|(status, count)| ((*status).to_owned(), *count))
        .collect()
}

fn status_update(status: StepStatus) -> StepUpdate<'static> {
    StepUpdate {
        status: Some(status),
        ..StepUpdate::default()
    }
}

/// Approve `token` through `store`, returning the consumed step's id and status.
fn approve(
    fixture: &Fixture,
    store: &ExecutionStore,
    token: &str,
) -> Result<Option<(i32, StepStatus)>, DomainError> {
    fixture
        .run(store.consume_step_approval(token, StepStatus::Pending, None, None))
        .map(|row| row.map(|row| (row.id, row.status)))
}

/// Python's summary for a name with no executions in the project.
fn empty_summary(name: &str, project: Uuid) -> HistorySummary {
    HistorySummary {
        pipeline_name: name.to_owned(),
        project_id: project,
        matching_count: 0,
        terminal_count: 0,
        selected_count: 0,
        descendant_count: 0,
        status_counts: BTreeMap::new(),
        selected_status_counts: BTreeMap::new(),
        blocking_count: 0,
        blockers: Vec::new(),
        can_clear: false,
        status: HistoryStatus::Empty,
        deleted_count: 0,
        deleted_descendant_count: 0,
    }
}

// ---------------------------------------------------------------- steps

#[test]
fn create_step_execution_inserts_pending_row_without_project_scope() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let own = fixture.execution(PROJECT, "alpha-pipeline", "running", None, 10.0);
    let foreign = fixture.execution(OTHER, "alpha-pipeline", "running", None, 10.0);
    let store = fixture.store(Some(PROJECT));

    let created = fixture.run(store.create_step_execution(own, "step-one", Some("{\"k\": 1}")));
    assert!(
        created.is_ok(),
        "create should insert a pending step: {created:?}"
    );
    let row = created.unwrap();
    assert!(row.id > 0);
    assert_eq!(row.execution_id, own);
    assert_eq!(row.step_id, "step-one");
    assert_eq!(row.status, StepStatus::Pending);
    assert_eq!(row.input_json, Some(json!({"k": 1})));
    assert_eq!(row.output_json, None);
    assert_eq!(row.started_at, None);
    assert_eq!(row.completed_at, None);
    assert_eq!(row.approval_token, None);
    assert_eq!(row.approval_timeout_seconds, None);
    assert_eq!(fixture.step_row(row.id), Some(row));

    // Python's insert carries no project predicate, so a scoped store writes a foreign step.
    let foreign_step = fixture.run(store.create_step_execution(foreign, "step-one", None));
    assert_eq!(
        foreign_step.map(|row| (row.execution_id, row.input_json)),
        Ok((foreign, None))
    );

    let duplicate = fixture.run(store.create_step_execution(own, "step-one", None));
    assert_eq!(
        duplicate.err().map(|error| error.class()),
        Some(DomainErrorClass::Internal)
    );
    assert_eq!(fixture.step_count(own), 1);
}

#[test]
fn update_step_running_stamps_started_at_once() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let execution = fixture.execution(PROJECT, "alpha-pipeline", "running", None, 10.0);
    let id = fixture.step(execution, "step-one", "pending");
    let store = fixture.store(Some(PROJECT));
    let running = status_update(StepStatus::Running);

    let first = fixture
        .run(store.update_step_execution(id, running))
        .unwrap();
    let stored = fixture.step_row(id);
    assert!(
        first.as_ref().is_some_and(|row| row.started_at.is_some()),
        "running should stamp started_at: {first:?}"
    );
    assert_eq!(first, stored);
    assert_eq!(
        first.as_ref().map(|row| (row.status, row.completed_at)),
        Some((StepStatus::Running, None))
    );

    fixture.set_step(id, "started_at = started_at - interval '1 hour'");
    let earlier = fixture.step_row(id).and_then(|row| row.started_at);
    let second = fixture
        .run(store.update_step_execution(id, running))
        .unwrap();
    assert_eq!(second.and_then(|row| row.started_at), earlier);
}

#[test]
fn update_step_stamps_completed_at_only_for_completed_failed_skipped() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let execution = fixture.execution(PROJECT, "alpha-pipeline", "running", None, 10.0);
    let store = fixture.store(None);
    let cases = [
        ("step-completed", StepStatus::Completed, true),
        ("step-failed", StepStatus::Failed, true),
        ("step-skipped", StepStatus::Skipped, true),
        ("step-waiting", StepStatus::WaitingApproval, false),
        ("step-cancelled", StepStatus::Cancelled, false),
        ("step-pending", StepStatus::Pending, false),
    ];
    for (step_id, status, stamps) in cases {
        let id = fixture.step(execution, step_id, "running");
        let updated = fixture
            .run(store.update_step_execution(id, status_update(status)))
            .unwrap();
        assert_eq!(
            updated
                .as_ref()
                .map(|row| (row.status, row.completed_at.is_some(), row.started_at)),
            Some((status, stamps, None)),
            "{step_id}"
        );
    }

    // An existing completed_at wins over a later terminal update.
    let id = fixture.step(execution, "step-restamped", "running");
    fixture.set_step(
        id,
        "completed_at = statement_timestamp() - interval '1 hour'",
    );
    let earlier = fixture.step_row(id).and_then(|row| row.completed_at);
    let updated = fixture
        .run(store.update_step_execution(id, status_update(StepStatus::Failed)))
        .unwrap();
    assert_eq!(
        updated.map(|row| (row.status, row.completed_at)),
        Some((StepStatus::Failed, earlier))
    );
}

#[test]
fn update_step_writes_given_fields_and_stamps_approved_at_with_approved_by() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let execution = fixture.execution(PROJECT, "alpha-pipeline", "running", None, 10.0);
    let id = fixture.step(execution, "step-one", "waiting_approval");
    fixture.set_step(id, "approval_token = 'token-kept'");
    let store = fixture.store(Some(PROJECT));

    let updated = fixture
        .run(store.update_step_execution(
            id,
            StepUpdate {
                output_json: Some("{\"out\": [1, 2]}"),
                error: Some("step error text"),
                approval_timeout_seconds: Some(45),
                ..StepUpdate::default()
            },
        ))
        .unwrap();
    let expected = fixture.step_row(id);
    assert!(updated.is_some(), "a field update should return the row");
    assert_eq!(updated, expected);
    let row = updated.unwrap();
    assert_eq!(row.status, StepStatus::WaitingApproval);
    assert_eq!(row.output_json, Some(json!({"out": [1, 2]})));
    assert_eq!(row.error.as_deref(), Some("step error text"));
    assert_eq!(row.approval_timeout_seconds, Some(45));
    assert_eq!(row.approval_token.as_deref(), Some("token-kept"));
    assert_eq!(row.approved_by, None);
    assert_eq!(row.approved_at, None);

    let approved = fixture
        .run(store.update_step_execution(
            id,
            StepUpdate {
                status: Some(StepStatus::Completed),
                approved_by: Some("operator-one"),
                approval_token: Some("token-replaced"),
                ..StepUpdate::default()
            },
        ))
        .unwrap();
    let row = approved.expect("approved row");
    assert_eq!(row.approved_by.as_deref(), Some("operator-one"));
    assert!(row.approved_at.is_some());
    assert!(row.completed_at.is_some());
    assert_eq!(row.approval_token.as_deref(), Some("token-replaced"));
    assert_eq!(row.error.as_deref(), Some("step error text"));
}

#[test]
fn update_step_empty_update_reads_row_and_missing_row_is_none() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let execution = fixture.execution(OTHER, "alpha-pipeline", "running", None, 10.0);
    let id = fixture.step(execution, "step-one", "running");
    let store = fixture.store(Some(PROJECT));

    let read = fixture
        .run(store.update_step_execution(id, StepUpdate::default()))
        .unwrap();
    let expected = fixture.step_row(id);
    assert!(read.is_some(), "an empty update reads the row back");
    assert_eq!(read, expected);

    assert_eq!(
        fixture.run(store.update_step_execution(id + 1000, StepUpdate::default())),
        Ok(None)
    );
    assert_eq!(
        fixture.run(store.update_step_execution(id + 1000, status_update(StepStatus::Failed))),
        Ok(None)
    );
}

/// Replays `store.json` `.steps` (recorder `_step_transitions`).
#[test]
fn step_transitions_replay_python_oracle() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let execution = fixture.execution(PROJECT, "synthetic-store-steps", "pending", None, 10.0);
    let store = fixture.store(Some(PROJECT));
    let created = fixture.run(store.create_step_execution(
        execution,
        "synthetic-step",
        Some("{\"value\":1}"),
    ));
    assert!(created.is_ok(), "oracle step creation: {created:?}");
    let created = created.unwrap();
    assert_eq!(
        (
            created.status,
            created.input_json.clone(),
            created.started_at,
            created.completed_at
        ),
        (StepStatus::Pending, Some(json!({"value": 1})), None, None)
    );
    let id = created.id;

    let running = fixture
        .run(store.update_step_execution(id, status_update(StepStatus::Running)))
        .unwrap()
        .expect("running row");
    assert_eq!(running.status, StepStatus::Running);
    assert!(running.started_at.is_some());
    assert_eq!(running.completed_at, None);

    let waiting = fixture
        .run(store.update_step_execution(
            id,
            StepUpdate {
                status: Some(StepStatus::WaitingApproval),
                approval_token: Some("synthetic-step-token"),
                approval_timeout_seconds: Some(30),
                ..StepUpdate::default()
            },
        ))
        .unwrap()
        .expect("waiting row");
    assert_eq!(waiting.status, StepStatus::WaitingApproval);
    assert_eq!(
        waiting.approval_token.as_deref(),
        Some("synthetic-step-token")
    );
    assert_eq!(waiting.approval_timeout_seconds, Some(30));
    assert_eq!(waiting.started_at, running.started_at);
    assert_eq!(waiting.completed_at, None);

    let completed = fixture
        .run(store.update_step_execution(
            id,
            StepUpdate {
                status: Some(StepStatus::Completed),
                output_json: Some("{\"value\":2}"),
                ..StepUpdate::default()
            },
        ))
        .unwrap()
        .expect("completed row");
    assert_eq!(completed.status, StepStatus::Completed);
    assert_eq!(completed.output_json, Some(json!({"value": 2})));
    assert!(completed.completed_at.is_some());
    assert_eq!(
        completed.approval_token.as_deref(),
        Some("synthetic-step-token")
    );
    assert_eq!(completed.approval_timeout_seconds, Some(30));
    assert_eq!(
        (
            &completed.approved_at,
            &completed.approved_by,
            &completed.error
        ),
        (&None, &None, &None)
    );

    let readback = fixture
        .run(store.get_steps_for_execution(execution))
        .unwrap();
    assert_eq!(readback, vec![completed]);
}

#[test]
fn get_step_by_approval_token_reads_across_projects() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let foreign = fixture.execution(OTHER, "alpha-pipeline", "waiting_approval", None, 10.0);
    let id = fixture.waiting_step(foreign, "step-gate", "token-foreign", 5.0, 60);
    let expected = fixture.step_row(id);
    let store = fixture.store(Some(PROJECT));

    assert_eq!(
        fixture.run(store.get_step_by_approval_token("token-foreign")),
        Ok(expected)
    );
    assert_eq!(
        fixture.run(store.get_step_by_approval_token("token-unknown")),
        Ok(None)
    );
}

#[test]
fn consume_step_approval_approves_once_and_clears_token() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let execution = fixture.execution(PROJECT, "alpha-pipeline", "waiting_approval", None, 10.0);
    let id = fixture.waiting_step(execution, "step-gate", "token-approve", 300.0, 600);
    fixture.set_step(
        id,
        "error = 'stale error', output_json = '{\"kept\": true}'",
    );
    let started = fixture.step_row(id).and_then(|row| row.started_at);
    let store = fixture.store(Some(PROJECT));

    let consumed = fixture
        .run(store.consume_step_approval(
            "token-approve",
            StepStatus::Pending,
            Some("operator-one"),
            None,
        ))
        .unwrap();
    let stored = fixture.step_row(id);
    assert!(consumed.is_some(), "a waiting token is consumed once");
    assert_eq!(consumed, stored);
    let row = consumed.unwrap();
    assert_eq!(row.status, StepStatus::Pending);
    assert_eq!(row.approval_token, None);
    assert_eq!(row.approved_by.as_deref(), Some("operator-one"));
    assert!(row.approved_at.is_some());
    assert_eq!(row.completed_at, None);
    assert_eq!(row.error, None);
    assert_eq!(row.started_at, started);
    assert_eq!(row.output_json, Some(json!({"kept": true})));

    // Single use: the token is gone, so a replay matches nothing and changes nothing.
    assert_eq!(
        fixture.run(store.consume_step_approval(
            "token-approve",
            StepStatus::Failed,
            Some("operator-two"),
            Some("late rejection"),
        )),
        Ok(None)
    );
    assert_eq!(fixture.step_row(id), stored);
    assert_eq!(
        fixture.run(store.get_step_by_approval_token("token-approve")),
        Ok(None)
    );
}

#[test]
fn consume_step_approval_refuses_overdue_decisions_without_changing_the_step() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let execution = fixture.execution(PROJECT, "alpha-pipeline", "waiting_approval", None, 10.0);
    let id = fixture.waiting_step(execution, "step-gate", "token-overdue", 300.0, 10);
    let before = fixture.step_row(id).expect("overdue step exists");
    let store = fixture.store(Some(PROJECT));

    assert_eq!(
        fixture.run(store.consume_step_approval(
            "token-overdue",
            StepStatus::Pending,
            Some("operator-one"),
            None,
        )),
        Ok(None)
    );
    assert_eq!(fixture.step_row(id).as_ref(), Some(&before));

    assert_eq!(
        fixture.run(store.consume_step_approval(
            "token-overdue",
            StepStatus::Failed,
            Some("operator-two"),
            Some("late rejection"),
        )),
        Ok(None)
    );
    assert_eq!(fixture.step_row(id).as_ref(), Some(&before));
}

#[test]
fn consume_step_approval_rejection_fails_step_and_stamps_completed_at() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let execution = fixture.execution(PROJECT, "alpha-pipeline", "waiting_approval", None, 10.0);
    let id = fixture.waiting_step(execution, "step-gate", "token-reject", 5.0, 60);
    fixture.set_step(
        id,
        "approved_by = 'earlier approver', approved_at = statement_timestamp()",
    );
    let store = fixture.store(Some(PROJECT));

    let consumed = fixture
        .run(store.consume_step_approval(
            "token-reject",
            StepStatus::Failed,
            None,
            Some("rejected by operator"),
        ))
        .unwrap();
    let stored = fixture.step_row(id);
    assert!(consumed.is_some(), "a waiting token can be rejected");
    assert_eq!(consumed, stored);
    let row = consumed.unwrap();
    assert_eq!(row.status, StepStatus::Failed);
    assert_eq!(row.approval_token, None);
    assert_eq!(row.approved_by, None);
    assert_eq!(row.approved_at, None);
    assert!(row.completed_at.is_some());
    assert_eq!(row.error.as_deref(), Some("rejected by operator"));
}

#[test]
fn consume_step_approval_refuses_wrong_token_status_and_scope() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let execution = fixture.execution(PROJECT, "alpha-pipeline", "waiting_approval", None, 10.0);
    let waiting = fixture.waiting_step(execution, "step-gate", "token-own", 5.0, 60);
    let running = fixture.step(execution, "step-running", "running");
    fixture.set_step(running, "approval_token = 'token-running'");
    let foreign_execution =
        fixture.execution(OTHER, "alpha-pipeline", "waiting_approval", None, 10.0);
    let foreign = fixture.waiting_step(foreign_execution, "step-gate", "token-foreign", 5.0, 60);
    let before = (
        fixture.step_row(waiting),
        fixture.step_row(running),
        fixture.step_row(foreign),
    );
    let scoped = fixture.store(Some(PROJECT));
    let other = fixture.store(Some(OTHER));
    let unscoped = fixture.store(None);

    assert_eq!(approve(&fixture, &scoped, "token-unknown"), Ok(None));
    assert_eq!(approve(&fixture, &scoped, "token-running"), Ok(None));
    assert_eq!(approve(&fixture, &scoped, "token-foreign"), Ok(None));
    assert_eq!(approve(&fixture, &other, "token-own"), Ok(None));
    // Python's unscoped clause is `project_id IS NULL`, which no execution satisfies.
    assert_eq!(approve(&fixture, &unscoped, "token-own"), Ok(None));
    assert_eq!(approve(&fixture, &unscoped, "token-foreign"), Ok(None));
    let after = (
        fixture.step_row(waiting),
        fixture.step_row(running),
        fixture.step_row(foreign),
    );
    assert_eq!(after, before);

    assert_eq!(
        approve(&fixture, &scoped, "token-own"),
        Ok(Some((waiting, StepStatus::Pending)))
    );
    assert_eq!(
        approve(&fixture, &other, "token-foreign"),
        Ok(Some((foreign, StepStatus::Pending)))
    );
}

#[test]
fn consume_step_approval_rejects_non_decision_statuses_before_writing() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let execution = fixture.execution(PROJECT, "alpha-pipeline", "waiting_approval", None, 10.0);
    let id = fixture.waiting_step(execution, "step-gate", "token-held", 5.0, 60);
    let before = fixture.step_row(id);
    let store = fixture.store(Some(PROJECT));
    for status in [
        StepStatus::Running,
        StepStatus::WaitingApproval,
        StepStatus::Completed,
        StepStatus::Skipped,
        StepStatus::Cancelled,
    ] {
        let refused = fixture.run(store.consume_step_approval(
            "token-held",
            status,
            Some("operator-one"),
            None,
        ));
        assert_eq!(error_of(refused), validation(DECISION_ONLY), "{status:?}");
    }
    assert_eq!(fixture.step_row(id), before);
}

#[test]
fn expired_approval_steps_are_timed_out_waiting_steps_in_scope_oldest_first() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let own = fixture.execution(PROJECT, "alpha-pipeline", "waiting_approval", None, 900.0);
    let foreign = fixture.execution(OTHER, "alpha-pipeline", "waiting_approval", None, 900.0);
    let recent = fixture.waiting_step(own, "step-recent", "token-recent", 100.0, 10);
    let oldest = fixture.waiting_step(own, "step-oldest", "token-oldest", 300.0, 10);
    let _within = fixture.waiting_step(own, "step-within", "token-within", 5.0, 600);
    let untimed = fixture.waiting_step(own, "step-untimed", "token-untimed", 300.0, 10);
    fixture.set_step(untimed, "approval_timeout_seconds = NULL");
    let unstarted = fixture.waiting_step(own, "step-unstarted", "token-unstarted", 300.0, 10);
    fixture.set_step(unstarted, "started_at = NULL");
    let decided = fixture.waiting_step(own, "step-decided", "token-decided", 300.0, 10);
    fixture.set_step(decided, "status = 'running'");
    let theirs = fixture.waiting_step(foreign, "step-foreign", "token-foreign", 200.0, 10);
    let oldest_row = fixture.step_row(oldest);

    let scoped = fixture.store(Some(PROJECT));
    let expired = fixture.run(scoped.get_expired_approval_steps(100)).unwrap();
    assert_eq!(step_ids(&expired), vec![oldest, recent]);
    assert_eq!(expired.first().cloned(), oldest_row);
    let first = fixture.run(scoped.get_expired_approval_steps(1)).unwrap();
    assert_eq!(step_ids(&first), vec![oldest]);

    let unscoped = fixture.store(None);
    let every = fixture
        .run(unscoped.get_expired_approval_steps(100))
        .unwrap();
    assert_eq!(step_ids(&every), vec![oldest, theirs, recent]);
    let other = fixture.store(Some(OTHER));
    let foreign_only = fixture.run(other.get_expired_approval_steps(100)).unwrap();
    assert_eq!(step_ids(&foreign_only), vec![theirs]);
}

/// Diverges from Python by coordinator ruling fe695a08. `storage/pipeline_steps.py:205-240`
/// lists a waiting step whatever its execution's status, but expiring one whose execution is
/// terminal always rolls back (`storage/pipelines.py:69-74`), so it returns on every pass and
/// can fill the batch. Here such a step is not listed; every other status still is.
#[test]
fn expired_approval_steps_exclude_terminal_executions() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let mut listed = Vec::new();
    for (status, age, terminal) in [
        ("cancelled", 900.0, true),
        ("completed", 800.0, true),
        ("failed", 700.0, true),
        ("waiting_approval", 600.0, false),
        ("running", 500.0, false),
        ("pending", 400.0, false),
        ("interrupted", 300.0, false),
    ] {
        let execution = fixture.execution(PROJECT, "alpha-pipeline", status, None, 900.0);
        let step = fixture.waiting_step(execution, "step-gate", &format!("token-{status}"), age, 1);
        if !terminal {
            listed.push(step);
        }
    }

    let unscoped = fixture.store(None);
    let every = fixture
        .run(unscoped.get_expired_approval_steps(100))
        .unwrap();
    assert_eq!(step_ids(&every), listed);
    let scoped = fixture.store(Some(PROJECT));
    let first = fixture.run(scoped.get_expired_approval_steps(1)).unwrap();
    assert_eq!(step_ids(&first), listed[..1]);
}

#[test]
fn reset_steps_from_resets_named_and_later_steps_only() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let execution = fixture.execution(PROJECT, "alpha-pipeline", "failed", None, 10.0);
    let mut ids = Vec::new();
    for step_id in ["step-one", "step-two", "step-three"] {
        let id = fixture.step(execution, step_id, "pending");
        fixture.set_step(
            id,
            &format!(
                "status = 'completed', input_json = '{{\"in\": 1}}',
                 output_json = '{{\"out\": 1}}', error = 'boom',
                 started_at = statement_timestamp(), completed_at = statement_timestamp(),
                 approval_token = 'token-{step_id}', approved_by = 'operator-one',
                 approved_at = statement_timestamp(), approval_timeout_seconds = 30"
            ),
        );
        ids.push(id);
    }
    let untouched = fixture.step_row(ids[0]);
    let store = fixture.store(Some(PROJECT));

    assert_eq!(
        fixture.run(store.reset_steps_from(execution, "step-two")),
        Ok(2)
    );
    assert_eq!(fixture.step_row(ids[0]), untouched);
    for id in &ids[1..] {
        let row = fixture.step_row(*id).expect("reset row");
        assert_eq!(row.status, StepStatus::Pending);
        assert_eq!(
            (
                row.output_json,
                row.error,
                row.started_at,
                row.completed_at,
                row.approval_token,
                row.approved_by,
                row.approved_at,
            ),
            (None, None, None, None, None, None, None)
        );
        assert_eq!(row.input_json, Some(json!({"in": 1})));
        assert_eq!(row.approval_timeout_seconds, Some(30));
    }
}

#[test]
fn reset_steps_from_unknown_step_is_refused_and_changes_nothing() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let execution = fixture.execution(PROJECT, "alpha-pipeline", "failed", None, 10.0);
    let id = fixture.step(execution, "step-one", "failed");
    let before = fixture.step_row(id);
    let store = fixture.store(Some(PROJECT));

    let refused = fixture.run(store.reset_steps_from(execution, "step-missing"));
    assert_eq!(
        error_of(refused),
        validation(format!(
            "Step 'step-missing' not found in execution '{execution}'"
        ))
    );
    assert_eq!(fixture.step_row(id), before);
}

#[test]
fn failed_steps_are_only_failed_rows_of_the_execution() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let execution = fixture.execution(PROJECT, "alpha-pipeline", "failed", None, 10.0);
    let sibling = fixture.execution(PROJECT, "alpha-pipeline", "failed", None, 10.0);
    let first = fixture.step(execution, "step-one", "failed");
    let _done = fixture.step(execution, "step-two", "completed");
    let second = fixture.step(execution, "step-three", "failed");
    let _elsewhere = fixture.step(sibling, "step-one", "failed");
    let expected = vec![
        fixture.step_row(first).unwrap(),
        fixture.step_row(second).unwrap(),
    ];
    let store = fixture.store(Some(PROJECT));

    let mut failed = fixture.run(store.get_failed_steps(execution)).unwrap();
    failed.sort_by_key(|row| row.id);
    assert_eq!(failed, expected);
}

#[test]
fn steps_for_execution_are_in_id_order_and_not_project_scoped() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let foreign = fixture.execution(OTHER, "alpha-pipeline", "running", None, 10.0);
    let a = fixture.step(foreign, "step-b", "completed");
    let b = fixture.step(foreign, "step-a", "running");
    let c = fixture.step(foreign, "step-c", "pending");
    let middle = fixture.step_row(b);
    let store = fixture.store(Some(PROJECT));

    let steps = fixture.run(store.get_steps_for_execution(foreign)).unwrap();
    assert_eq!(step_ids(&steps), vec![a, b, c]);
    assert_eq!(steps.get(1).cloned(), middle);
    assert_eq!(
        fixture.run(store.get_steps_for_execution(Uuid::nil())),
        Ok(Vec::new())
    );
}

#[test]
fn steps_for_executions_key_every_requested_id_in_request_order() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let first = fixture.execution(PROJECT, "alpha-pipeline", "running", None, 10.0);
    let empty = fixture.execution(PROJECT, "alpha-pipeline", "running", None, 10.0);
    let foreign = fixture.execution(OTHER, "alpha-pipeline", "running", None, 10.0);
    let f1 = fixture.step(first, "step-one", "completed");
    let g1 = fixture.step(foreign, "step-one", "completed");
    let f2 = fixture.step(first, "step-two", "running");
    let store = fixture.store(Some(PROJECT));

    let grouped = fixture
        .run(store.get_steps_for_executions(&[foreign, first, empty, first]))
        .unwrap();
    let shape: Vec<(Uuid, Vec<i32>)> = grouped
        .iter()
        .map(|(id, steps)| (*id, step_ids(steps)))
        .collect();
    assert_eq!(
        shape,
        vec![
            (foreign, vec![g1]),
            (first, vec![f1, f2]),
            (empty, Vec::new())
        ]
    );
    assert_eq!(
        fixture.run(store.get_steps_for_executions(&[])),
        Ok(Vec::new())
    );
}

// ---------------------------------------------------------------- history

/// Replays `store.json` `.history` (recorder `_history`).
#[test]
fn history_replay_python_oracle() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let name = "synthetic-store-history";
    let execution = fixture.execution(PROJECT, name, "pending", None, 10.0);
    fixture.step(execution, "synthetic-step", "pending");
    let store = fixture.store(Some(PROJECT));
    let blocked = HistorySummary {
        matching_count: 1,
        selected_count: 1,
        status_counts: counts(&[("pending", 1)]),
        selected_status_counts: counts(&[("pending", 1)]),
        blocking_count: 1,
        blockers: vec![HistoryBlocker {
            id: execution,
            pipeline_name: name.to_owned(),
            status: "pending".to_owned(),
        }],
        status: HistoryStatus::Blocked,
        ..empty_summary(name, PROJECT)
    };

    assert_eq!(
        fixture.run(store.preview_pipeline_execution_history(name)),
        Ok(blocked.clone())
    );
    assert_eq!(
        fixture.run(store.clear_pipeline_execution_history(name)),
        Ok(blocked)
    );
    assert!(fixture.execution_exists(execution));

    fixture
        .run(store.update_execution_status(execution, ExecutionStatus::Completed, None, None))
        .unwrap();
    let terminal = HistorySummary {
        matching_count: 1,
        terminal_count: 1,
        selected_count: 1,
        status_counts: counts(&[("completed", 1)]),
        selected_status_counts: counts(&[("completed", 1)]),
        can_clear: true,
        status: HistoryStatus::Preview,
        ..empty_summary(name, PROJECT)
    };
    assert_eq!(
        fixture.run(store.preview_pipeline_execution_history(name)),
        Ok(terminal.clone())
    );
    assert_eq!(
        fixture.run(store.clear_pipeline_execution_history(name)),
        Ok(HistorySummary {
            can_clear: false,
            status: HistoryStatus::Cleared,
            deleted_count: 1,
            deleted_descendant_count: 0,
            ..terminal
        })
    );
    assert_eq!(fixture.run(store.get_execution(execution)), Ok(None));
    assert_eq!(fixture.step_count(execution), 0);
}

#[test]
fn history_checks_name_before_project_scope() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let unscoped = fixture.store(None);
    let scoped = fixture.store(Some(PROJECT));
    for store in [&unscoped, &scoped] {
        assert_eq!(
            error_of(fixture.run(store.preview_pipeline_execution_history(" \t "))),
            validation(NAME_REQUIRED)
        );
        assert_eq!(
            error_of(fixture.run(store.clear_pipeline_execution_history(""))),
            validation(NAME_REQUIRED)
        );
    }
    assert_eq!(
        error_of(fixture.run(unscoped.preview_pipeline_execution_history("alpha-pipeline"))),
        validation(SCOPE_REQUIRED)
    );
    assert_eq!(
        error_of(fixture.run(unscoped.clear_pipeline_execution_history("alpha-pipeline"))),
        validation(SCOPE_REQUIRED)
    );
}

#[test]
fn history_preview_counts_in_project_descendants_and_strips_the_name() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let root = fixture.execution(PROJECT, "alpha-pipeline", "completed", None, 50.0);
    let child = fixture.execution(PROJECT, "beta-pipeline", "failed", Some(root), 40.0);
    let _grandchild = fixture.execution(PROJECT, "gamma-pipeline", "cancelled", Some(child), 30.0);
    let _again = fixture.execution(PROJECT, "alpha-pipeline", "failed", None, 20.0);
    let _unrelated = fixture.execution(PROJECT, "beta-pipeline", "running", None, 10.0);
    let _foreign = fixture.execution(OTHER, "alpha-pipeline", "running", None, 10.0);
    let store = fixture.store(Some(PROJECT));

    assert_eq!(
        fixture.run(store.preview_pipeline_execution_history("  alpha-pipeline\n")),
        Ok(HistorySummary {
            matching_count: 2,
            terminal_count: 2,
            selected_count: 4,
            descendant_count: 2,
            status_counts: counts(&[("completed", 1), ("failed", 1)]),
            selected_status_counts: counts(&[("cancelled", 1), ("completed", 1), ("failed", 2)]),
            can_clear: true,
            status: HistoryStatus::Preview,
            ..empty_summary("alpha-pipeline", PROJECT)
        })
    );
}

#[test]
fn history_clear_is_blocked_by_active_rows_listed_in_created_order() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let root = fixture.execution(PROJECT, "alpha-pipeline", "completed", None, 50.0);
    let interrupted = fixture.execution(PROJECT, "beta-pipeline", "interrupted", Some(root), 40.0);
    let waiting = fixture.execution(PROJECT, "alpha-pipeline", "waiting_approval", None, 30.0);
    let store = fixture.store(Some(PROJECT));
    let expected = HistorySummary {
        matching_count: 2,
        terminal_count: 1,
        selected_count: 3,
        descendant_count: 1,
        status_counts: counts(&[("completed", 1), ("waiting_approval", 1)]),
        selected_status_counts: counts(&[
            ("completed", 1),
            ("interrupted", 1),
            ("waiting_approval", 1),
        ]),
        blocking_count: 2,
        blockers: vec![
            HistoryBlocker {
                id: interrupted,
                pipeline_name: "beta-pipeline".to_owned(),
                status: "interrupted".to_owned(),
            },
            HistoryBlocker {
                id: waiting,
                pipeline_name: "alpha-pipeline".to_owned(),
                status: "waiting_approval".to_owned(),
            },
        ],
        can_clear: false,
        status: HistoryStatus::Blocked,
        ..empty_summary("alpha-pipeline", PROJECT)
    };

    assert_eq!(
        fixture.run(store.clear_pipeline_execution_history("alpha-pipeline")),
        Ok(expected)
    );
    for id in [root, interrupted, waiting] {
        assert!(fixture.execution_exists(id), "{id} should survive");
    }
}

#[test]
fn history_clear_deletes_only_the_named_terminal_executions_in_scope() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let root = fixture.execution(PROJECT, "alpha-pipeline", "completed", None, 50.0);
    let child = fixture.execution(PROJECT, "beta-pipeline", "completed", Some(root), 40.0);
    let second = fixture.execution(PROJECT, "alpha-pipeline", "cancelled", None, 30.0);
    fixture.step(second, "step-one", "completed");
    let unrelated = fixture.execution(PROJECT, "beta-pipeline", "completed", None, 20.0);
    let foreign = fixture.execution(OTHER, "alpha-pipeline", "completed", None, 10.0);
    let store = fixture.store(Some(PROJECT));

    assert_eq!(
        fixture.run(store.clear_pipeline_execution_history("alpha-pipeline")),
        Ok(HistorySummary {
            matching_count: 2,
            terminal_count: 2,
            selected_count: 3,
            descendant_count: 1,
            status_counts: counts(&[("cancelled", 1), ("completed", 1)]),
            selected_status_counts: counts(&[("cancelled", 1), ("completed", 2)]),
            can_clear: false,
            status: HistoryStatus::Cleared,
            deleted_count: 2,
            deleted_descendant_count: 1,
            ..empty_summary("alpha-pipeline", PROJECT)
        })
    );
    for id in [root, child, second] {
        assert!(!fixture.execution_exists(id), "{id} should be cleared");
    }
    assert_eq!(fixture.step_count(second), 0);
    assert!(fixture.execution_exists(unrelated));
    assert!(fixture.execution_exists(foreign));
}

#[test]
fn history_without_matches_is_empty_and_clear_needs_the_project_row() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    fixture.execution(OTHER, "alpha-pipeline", "completed", None, 10.0);
    let store = fixture.store(Some(PROJECT));
    assert_eq!(
        fixture.run(store.preview_pipeline_execution_history("alpha-pipeline")),
        Ok(empty_summary("alpha-pipeline", PROJECT))
    );
    assert_eq!(
        fixture.run(store.clear_pipeline_execution_history("alpha-pipeline")),
        Ok(empty_summary("alpha-pipeline", PROJECT))
    );

    let absent = fixture.store(Some(ABSENT));
    assert_eq!(
        fixture.run(absent.preview_pipeline_execution_history("alpha-pipeline")),
        Ok(empty_summary("alpha-pipeline", ABSENT))
    );
    assert_eq!(
        error_of(fixture.run(absent.clear_pipeline_execution_history("alpha-pipeline"))),
        validation(format!("Project {ABSENT} not found"))
    );
}

// ---------------------------------------------------------------- subscribers

/// Replays `store.json` `.subscribers` (recorder `_subscribers`).
#[test]
fn subscribers_replay_python_oracle() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let execution = fixture.execution(
        PROJECT,
        "synthetic-store-subscribers",
        "pending",
        None,
        10.0,
    );
    let store = fixture.subscribers();
    let read = |fixture: &Fixture| {
        fixture
            .run(store.get_completion_subscribers(execution))
            .map(sorted)
    };

    assert_eq!(read(&fixture), Ok(Vec::new()));
    for session in [S1, S1] {
        fixture
            .run(store.add_completion_subscriber(execution, session))
            .unwrap();
    }
    assert_eq!(read(&fixture), Ok(vec![S1]));
    fixture
        .run(store.add_completion_subscriber(execution, S2))
        .unwrap();
    assert_eq!(read(&fixture), Ok(vec![S1, S2]));
    fixture
        .run(store.remove_completion_subscribers(execution, Some(&[S1])))
        .unwrap();
    assert_eq!(read(&fixture), Ok(vec![S2]));
    fixture
        .run(store.remove_completion_subscribers(execution, None))
        .unwrap();
    assert_eq!(read(&fixture), Ok(Vec::new()));
}

#[test]
fn bulk_add_dedups_and_returns_new_sessions_in_request_order() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let completion = Uuid::from_u128(0x7730_0000_0000_4000_8000_0000_0000_0101);
    fixture.subscribe(completion, S2);
    let store = fixture.subscribers();

    assert_eq!(
        fixture.run(store.add_completion_subscribers(completion, &[S3, S2, S1, S3])),
        Ok(vec![S3, S1])
    );
    assert_eq!(
        fixture
            .run(store.get_completion_subscribers(completion))
            .map(sorted),
        Ok(vec![S1, S2, S3])
    );
    assert_eq!(
        fixture.run(store.add_completion_subscribers(completion, &[S1, S2])),
        Ok(Vec::new())
    );
    assert_eq!(
        fixture.run(store.add_completion_subscribers(completion, &[])),
        Ok(Vec::new())
    );
    assert_eq!(fixture.subscriber_rows().len(), 3);
}

#[test]
fn completion_ids_are_distinct_and_ascending() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let low = Uuid::from_u128(0x7730_0000_0000_4000_8000_0000_0000_0201);
    let high = Uuid::from_u128(0x7730_0000_0000_4000_8000_0000_0000_0299);
    fixture.subscribe(high, S1);
    fixture.subscribe(low, S1);
    fixture.subscribe(high, S2);
    let store = fixture.subscribers();
    assert_eq!(
        fixture.run(store.list_completion_ids()),
        Ok(vec![low, high])
    );
}

#[test]
fn removing_subscribers_touches_only_the_named_rows() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let first = Uuid::from_u128(0x7730_0000_0000_4000_8000_0000_0000_0301);
    let second = Uuid::from_u128(0x7730_0000_0000_4000_8000_0000_0000_0302);
    for (completion, session) in [(first, S1), (first, S2), (first, S3), (second, S1)] {
        fixture.subscribe(completion, session);
    }
    let store = fixture.subscribers();
    let read = |fixture: &Fixture, completion| {
        fixture
            .run(store.get_completion_subscribers(completion))
            .map(sorted)
    };
    assert_eq!(read(&fixture, first), Ok(vec![S1, S2, S3]));

    // An empty selection removes nothing, unlike `None`.
    fixture
        .run(store.remove_completion_subscribers(first, Some(&[])))
        .unwrap();
    assert_eq!(read(&fixture, first), Ok(vec![S1, S2, S3]));

    fixture
        .run(store.remove_completion_subscribers(first, Some(&[S1, S3])))
        .unwrap();
    assert_eq!(read(&fixture, first), Ok(vec![S2]));
    assert_eq!(read(&fixture, second), Ok(vec![S1]));

    fixture
        .run(store.remove_completion_subscribers(first, None))
        .unwrap();
    assert_eq!(read(&fixture, first), Ok(Vec::new()));
    assert_eq!(fixture.subscriber_rows(), vec![(second, S1)]);
}

#[test]
fn active_agent_wait_counts_only_runs_that_can_still_end() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let store = fixture.subscribers();
    for status in ["queued", "pending", "running"] {
        let run = fixture.agent_run(status);
        let waiter = fixture.waiter();
        let bystander = fixture.waiter();
        fixture.subscribe(run, waiter);
        assert_eq!(
            fixture.run(store.has_active_agent_wait(waiter)),
            Ok(true),
            "{status}"
        );
        assert_eq!(
            fixture.run(store.has_active_agent_wait(bystander)),
            Ok(false),
            "an unsubscribed session does not wait on a {status} run"
        );
    }
    for (status, reason) in [
        ("success", Some("daemon_stop")),
        ("error", Some("daemon_stop")),
        ("timeout", Some("daemon_stop")),
        ("cancelled", None),
        ("cancelled", Some("operator_cancel")),
    ] {
        let run = fixture.agent_run(status);
        if let Some(reason) = reason {
            fixture.set_run(run, &format!("terminal_reason = '{reason}'"));
        }
        let waiter = fixture.waiter();
        fixture.subscribe(run, waiter);
        assert_eq!(
            fixture.run(store.has_active_agent_wait(waiter)),
            Ok(false),
            "{status} {reason:?}"
        );
    }
    // A completion id that is not an agent run never counts as a wait.
    let execution = fixture.execution(PROJECT, "alpha-pipeline", "running", None, 10.0);
    let waiter = fixture.waiter();
    fixture.subscribe(execution, waiter);
    assert_eq!(fixture.run(store.has_active_agent_wait(waiter)), Ok(false));
}

#[test]
fn active_agent_wait_honours_daemon_stop_resume_metadata() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let store = fixture.subscribers();
    let mut cases: Vec<(String, bool)> = vec![
        ("NULL".to_owned(), true),
        ("'{}'".to_owned(), true),
        ("'{\"unrelated\": \"x\"}'".to_owned(), true),
    ];
    for key in [
        "daemon_stop_resume_consumed_at",
        "daemon_stop_orphan_reap_requested_at",
        "daemon_stop_orphan_reap_started_at",
        "daemon_stop_orphan_reaped_at",
    ] {
        cases.push((format!("'{{\"{key}\": \"\"}}'"), true));
        cases.push((format!("'{{\"{key}\": null}}'"), true));
        cases.push((format!("'{{\"{key}\": \"2026-12-01T00:00:00Z\"}}'"), false));
    }
    for (metadata, waits) in cases {
        let run = fixture.agent_run("cancelled");
        fixture.set_run(
            run,
            &format!("terminal_reason = 'daemon_stop', resume_metadata_json = {metadata}"),
        );
        let waiter = fixture.waiter();
        fixture.subscribe(run, waiter);
        assert_eq!(
            fixture.run(store.has_active_agent_wait(waiter)),
            Ok(waits),
            "{metadata}"
        );
    }
}

#[test]
fn active_agent_wait_read_failure_is_unavailable_with_python_message() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let waiter = fixture.waiter();
    fixture
        .client
        .batch_execute("ALTER TABLE completion_subscribers RENAME TO completion_subscribers_gone")
        .expect("hide the subscriber table");
    let store = fixture.subscribers();
    assert_eq!(
        error_of(fixture.run(store.has_active_agent_wait(waiter))),
        Some((
            DomainErrorClass::Unavailable,
            format!("Failed to query active agent wait for session {waiter}")
        ))
    );
}

#[test]
fn terminal_agent_run_cleanup_removes_only_terminal_run_subscriptions() {
    let Some(mut fixture) = Fixture::new() else {
        return;
    };
    let running = fixture.agent_run("running");
    let queued = fixture.agent_run("queued");
    let success = fixture.agent_run("success");
    let error = fixture.agent_run("error");
    let timeout = fixture.agent_run("timeout");
    // Still awaited by has_active_agent_wait, yet terminal for this cleanup.
    let parked = fixture.agent_run("cancelled");
    fixture.set_run(parked, "terminal_reason = 'daemon_stop'");
    let execution = fixture.execution(PROJECT, "alpha-pipeline", "completed", None, 10.0);
    for completion in [running, queued, success, error, timeout, parked, execution] {
        fixture.subscribe(completion, S1);
    }
    fixture.subscribe(success, S2);
    let store = fixture.subscribers();

    assert_eq!(
        fixture.run(store.remove_completion_subscribers_for_terminal_agent_runs()),
        Ok(5)
    );
    let mut survivors = vec![(running, S1), (queued, S1), (execution, S1)];
    survivors.sort();
    assert_eq!(fixture.subscriber_rows(), survivors);
    assert_eq!(
        fixture.run(store.remove_completion_subscribers_for_terminal_agent_runs()),
        Ok(0)
    );
}
