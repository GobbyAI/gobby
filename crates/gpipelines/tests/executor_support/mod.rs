//! Shared fixture and fakes for the `executor_*` integration tests.
//!
//! DB-backed tests run against an isolated migrated database on the test hub. Every collaborator
//! is an in-memory fake; no test spawns a process or reads the real environment.

#![allow(dead_code)]

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_pipelines::executions::{
    CreateExecution, ExecutionStatus, ExecutionStore, PipelineExecution, StepExecution, StepStatus,
    StepUpdate,
};
use gobby_pipelines::executor::{
    ApprovalGate, ApprovalManager, ApprovalRequired, BoxFuture, CommandRunner, CompletionDelivery,
    ExecError, ExecOutcome, ExecRequest, Executor, PipelineEvents, PipelineLoader,
    PipelineSessions, ProjectContext, PromptFailure, PromptRunner, RegisterSession, SessionRecord,
};
use gobby_pipelines::model;
use gobby_pipelines::render::StepRenderer;
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use gobby_workflows::templates::Templates;
use postgres::Client;
use serde_json::{Map, Value};
use tokio::runtime::{Builder, Runtime};
use tokio::task::JoinHandle;
use uuid::Uuid;

pub const PROJECT: Uuid = Uuid::from_u128(0x7731_0000_0000_4000_8000_0000_0000_0001);
pub const USER: Uuid = Uuid::from_u128(0x7731_0000_0000_4000_8000_0000_0000_0010);
pub const MACHINE: Uuid = Uuid::from_u128(0x7731_0000_0000_4000_8000_0000_0000_0011);
/// The session that triggers a run.
pub const CALLER: Uuid = Uuid::from_u128(0x7731_0000_0000_4000_8000_0000_0000_0021);
/// The child session the fake session manager registers.
pub const CHILD: Uuid = Uuid::from_u128(0x7731_0000_0000_4000_8000_0000_0000_0022);
/// The machine's system session, used when no caller session is given.
pub const SYSTEM: Uuid = Uuid::from_u128(0x7731_0000_0000_4000_8000_0000_0000_0023);
/// The session a resumed child session was originally launched under.
pub const ORIGIN: Uuid = Uuid::from_u128(0x7731_0000_0000_4000_8000_0000_0000_0024);
pub const TODAY: &str = "2026-03-04";

pub fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

/// A renderer with the template engine, an empty environment and a fixed day.
pub fn renderer() -> StepRenderer {
    StepRenderer::new(Some(Arc::new(Templates::new())))
        .with_env(Vec::new())
        .with_today(TODAY)
}

/// A normalized synthetic pipeline definition.
pub fn pipeline(value: Value) -> Value {
    model::normalize(value).expect("synthetic pipeline normalizes")
}

/// `ok:<status>` or `err:<kind>:<text>`, so a test's first assertion compares one string.
pub fn outcome(result: &Result<PipelineExecution, ExecError>) -> String {
    match result {
        Ok(execution) => format!("ok:{}", execution.status.as_str()),
        Err(error) => {
            let kind = match error {
                ExecError::Invalid(_) => "Invalid",
                ExecError::Runtime(_) => "Runtime",
                ExecError::StepFailed(_) => "StepFailed",
                ExecError::StepRefusal(_) => "StepRefusal",
                ExecError::ApprovalRequired(_) => "ApprovalRequired",
                ExecError::Store(_) => "Store",
                ExecError::Host(_) => "Host",
            };
            format!("err:{kind}:{error}")
        }
    }
}

/// The refusal of an unknown or used approval token, as [`outcome_without`] shows it.
pub const TOKEN_REFUSED: &str = "err:Invalid:Invalid or already used approval token: <token>";

/// [`outcome`] with every occurrence of `token` masked, so a failing assertion never prints it.
pub fn outcome_without(result: &Result<PipelineExecution, ExecError>, token: &str) -> String {
    outcome(result).replace(token, "<token>")
}

/// `(step_id, status, error)` of each step row, in row order.
pub fn summary(steps: &[StepExecution]) -> Vec<(String, &'static str, Option<String>)> {
    steps
        .iter()
        .map(|step| {
            (
                step.step_id.clone(),
                step.status.as_str(),
                step.error.clone(),
            )
        })
        .collect()
}

pub fn row(
    step: &str,
    status: &'static str,
    error: Option<&str>,
) -> (String, &'static str, Option<String>) {
    (step.to_owned(), status, error.map(str::to_owned))
}

pub struct Fixture {
    pool: Arc<Pool>,
    runtime: Runtime,
    client: Mutex<Client>,
    database: RunDatabase,
}

impl Fixture {
    #[allow(
        clippy::print_stderr,
        reason = "isolated database fixtures report when DATABASE_URL is unset"
    )]
    pub fn new() -> Option<Self> {
        let url = database_url_for_tests().expect("valid test database settings");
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
                    ('{USER}', 'executor@example.test', 'Fixture', 'fixture');
                 INSERT INTO machines (id, hostname, owner_user_id) VALUES
                    ('{MACHINE}', 'executor-test', '{USER}');
                 INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'executor project');
                 INSERT INTO sessions (id, external_id, machine_id, source, project_id) VALUES
                    ('{CALLER}', 'synthetic-caller', '{MACHINE}', 'codex', '{PROJECT}'),
                    ('{CHILD}', 'synthetic-child-session', '{MACHINE}', 'pipeline', '{PROJECT}'),
                    ('{SYSTEM}', 'synthetic-system', '{MACHINE}', 'system', '{PROJECT}'),
                    ('{ORIGIN}', 'synthetic-origin', '{MACHINE}', 'codex', '{PROJECT}');"
            ))
            .expect("seed project and sessions");
        let pool = Pool::build(
            database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-pipeline-executor-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .expect("build isolated test pool");
        Some(Self {
            pool: Arc::new(pool),
            runtime: Builder::new_current_thread().enable_all().build().unwrap(),
            client: Mutex::new(client),
            database,
        })
    }

    /// The same fixture on several threads, for a run that blocks one of them.
    pub fn parallel() -> Option<Self> {
        let mut fixture = Self::new()?;
        fixture.runtime = Builder::new_multi_thread()
            .worker_threads(3)
            .enable_all()
            .build()
            .unwrap();
        Some(fixture)
    }

    /// The database address, for another engine that writes to the same rows.
    pub fn url(&self) -> &str {
        self.database.url()
    }

    pub fn store(&self) -> ExecutionStore {
        self.store_for(Some(PROJECT))
    }

    pub fn store_for(&self, project: Option<Uuid>) -> ExecutionStore {
        ExecutionStore::new(Arc::clone(&self.pool), project)
    }

    /// The store-backed approval gate with no events and no webhook delivery.
    pub fn manager(&self) -> ApprovalManager {
        ApprovalManager::new(self.store())
    }

    /// Run raw SQL statements for states no store method writes.
    pub fn sql(&self, statements: &str) {
        self.client
            .lock()
            .unwrap()
            .batch_execute(statements)
            .expect("run fixture SQL");
    }

    pub fn query_one(
        &self,
        query: &str,
        params: &[&(dyn postgres::types::ToSql + Sync)],
    ) -> postgres::Row {
        self.client
            .lock()
            .unwrap()
            .query_one(query, params)
            .expect("query fixture row")
    }

    pub fn pool(&self) -> Arc<Pool> {
        Arc::clone(&self.pool)
    }

    pub fn run<F: Future>(&self, future: F) -> F::Output {
        self.runtime.block_on(future)
    }

    /// Starts `future` as its own task. It advances while the runtime is driven.
    pub fn spawn<F>(&self, future: F) -> JoinHandle<F::Output>
    where
        F: Future<Output: Send> + Send + 'static,
    {
        self.runtime.spawn(future)
    }

    /// An executor with a strict template engine, an empty environment and a fixed day.
    pub fn executor(&self, runner: Arc<Runner>, gate: Arc<dyn ApprovalGate>) -> Executor {
        Executor::new(self.store(), renderer(), gate, runner, SYSTEM)
    }

    pub fn execution(&self, id: Uuid) -> Option<PipelineExecution> {
        self.run(self.store().get_execution(id))
            .expect("read execution")
    }

    pub fn steps(&self, id: Uuid) -> Vec<StepExecution> {
        self.run(self.store().get_steps_for_execution(id))
            .expect("read steps")
    }

    pub fn execution_count(&self) -> i64 {
        self.client
            .lock()
            .unwrap()
            .query_one("SELECT count(*) FROM pipeline_executions", &[])
            .expect("count executions")
            .get(0)
    }

    /// Every execution row, oldest first.
    pub fn executions(&self) -> Vec<PipelineExecution> {
        let ids: Vec<Uuid> = self
            .client
            .lock()
            .unwrap()
            .query(
                "SELECT id FROM pipeline_executions ORDER BY created_at, id",
                &[],
            )
            .expect("list executions")
            .iter()
            .map(|row| row.get(0))
            .collect();
        ids.into_iter()
            .filter_map(|id| self.execution(id))
            .collect()
    }

    /// Seed an execution of `name` with `status` through the real store.
    pub fn seed_execution(&self, name: &str, status: ExecutionStatus) -> Uuid {
        let store = self.store();
        let created = self
            .run(store.create_execution(CreateExecution {
                pipeline_name: name.to_owned(),
                inputs_json: Some("{}".to_owned()),
                session_id: Some(CALLER),
                parent_execution_id: None,
                continuation_prompt: None,
                definition_json: None,
                project_id: Some(PROJECT),
            }))
            .expect("seed execution");
        self.client
            .lock()
            .unwrap()
            .execute(
                "UPDATE pipeline_executions SET status = $1 WHERE id = $2",
                &[&status.as_str(), &created.id],
            )
            .expect("seed execution status");
        created.id
    }

    /// Seed a step row with `status` and `output_json` through the real store.
    pub fn seed_step(
        &self,
        execution_id: Uuid,
        step_id: &str,
        status: StepStatus,
        output_json: Option<&str>,
        error: Option<&str>,
    ) -> i32 {
        let store = self.store();
        let step = self
            .run(store.create_step_execution(execution_id, step_id, Some("{}")))
            .expect("seed step");
        self.run(store.update_step_execution(
            step.id,
            StepUpdate {
                status: Some(status),
                output_json,
                error,
                ..StepUpdate::default()
            },
        ))
        .expect("seed step status");
        step.id
    }

    /// Seed a pending execution of `name` in `project`, launched under [`CHILD`] with
    /// `definition` as its snapshot, through the real store.
    pub fn seed_run(
        &self,
        project: Uuid,
        name: &str,
        definition: Option<&Value>,
        inputs: &Value,
    ) -> Uuid {
        let store = self.store_for(Some(project));
        self.run(store.create_execution(CreateExecution {
            pipeline_name: name.to_owned(),
            inputs_json: Some(inputs.to_string()),
            session_id: Some(CHILD),
            definition_json: definition.map(Value::to_string),
            project_id: Some(project),
            ..CreateExecution::default()
        }))
        .expect("seed run")
        .id
    }

    /// Seed the running step `step_id` and [`Self::hold`] the run at it.
    pub fn wait_at(&self, execution_id: Uuid, step_id: &str, token: &str) -> i32 {
        let step = self.seed_step(execution_id, step_id, StepStatus::Running, None, None);
        self.hold(execution_id, step, token);
        step
    }

    /// Leave a started step and its run waiting under `token`, as the gate's two writes do.
    pub fn hold(&self, execution_id: Uuid, step: i32, token: &str) {
        let store = self.store_for(None);
        self.run(store.update_step_execution(
            step,
            StepUpdate {
                status: Some(StepStatus::WaitingApproval),
                approval_token: Some(token),
                ..StepUpdate::default()
            },
        ))
        .expect("hold step")
        .expect("held step row");
        self.run(store.update_execution_status(
            execution_id,
            ExecutionStatus::WaitingApproval,
            Some(token),
            None,
        ))
        .expect("hold run")
        .expect("held run row");
    }
}

/// One scripted process result.
#[derive(Debug, Clone)]
pub enum Reply {
    Exit {
        code: i32,
        stdout: &'static [u8],
        stderr: &'static [u8],
    },
    Signal(i32),
    TimedOut,
    SpawnErrno(i32),
}

pub fn exit(code: i32, stdout: &'static str, stderr: &'static str) -> Reply {
    Reply::Exit {
        code,
        stdout: stdout.as_bytes(),
        stderr: stderr.as_bytes(),
    }
}

/// A [`CommandRunner`] that answers by the space-joined argv and records every request.
#[derive(Default)]
pub struct Runner {
    replies: HashMap<String, Reply>,
    pub requests: Mutex<Vec<ExecRequest>>,
}

impl Runner {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn with(replies: &[(&str, Reply)]) -> Arc<Self> {
        Arc::new(Self {
            replies: replies
                .iter()
                .map(|(argv, reply)| ((*argv).to_owned(), reply.clone()))
                .collect(),
            requests: Mutex::new(Vec::new()),
        })
    }

    /// The space-joined argv of each request, in order.
    pub fn commands(&self) -> Vec<String> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .map(|request| request.argv.join(" "))
            .collect()
    }

    pub fn timeouts(&self) -> Vec<f64> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .map(|request| request.timeout_seconds)
            .collect()
    }
}

impl CommandRunner for Runner {
    fn run(&self, request: ExecRequest) -> BoxFuture<'_, ExecOutcome> {
        let reply = self
            .replies
            .get(&request.argv.join(" "))
            .cloned()
            .unwrap_or(Reply::Exit {
                code: 0,
                stdout: b"",
                stderr: b"",
            });
        self.requests.lock().unwrap().push(request);
        Box::pin(async move {
            match reply {
                Reply::Exit {
                    code,
                    stdout,
                    stderr,
                } => ExecOutcome::Exited {
                    code,
                    stdout: stdout.to_vec(),
                    stderr: stderr.to_vec(),
                },
                Reply::Signal(signal) => ExecOutcome::Signaled {
                    signal,
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                },
                Reply::TimedOut => ExecOutcome::TimedOut,
                Reply::SpawnErrno(errno) => {
                    ExecOutcome::SpawnFailed(io::Error::from_raw_os_error(errno))
                }
            }
        })
    }
}

/// An [`ApprovalGate`] that passes every step except the configured ones.
#[derive(Default)]
pub struct Gate {
    approval_for: Option<String>,
    refusal_for: Option<String>,
    pub checked: Mutex<Vec<String>>,
}

impl Gate {
    pub fn open() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn requiring_approval(step_id: &str) -> Arc<Self> {
        Arc::new(Self {
            approval_for: Some(step_id.to_owned()),
            ..Self::default()
        })
    }

    pub fn refusing(step_id: &str) -> Arc<Self> {
        Arc::new(Self {
            refusal_for: Some(step_id.to_owned()),
            ..Self::default()
        })
    }

    pub fn checked(&self) -> Vec<String> {
        self.checked.lock().unwrap().clone()
    }
}

impl ApprovalGate for Gate {
    fn check<'a>(
        &'a self,
        step: &'a Value,
        execution: &'a PipelineExecution,
        _step_execution: &'a StepExecution,
        _pipeline: &'a Value,
    ) -> BoxFuture<'a, Result<(), ExecError>> {
        let step_id = step["id"].as_str().unwrap_or_default().to_owned();
        self.checked.lock().unwrap().push(step_id.clone());
        let result = if self.approval_for.as_deref() == Some(step_id.as_str()) {
            Err(ExecError::ApprovalRequired(ApprovalRequired {
                execution_id: execution.id,
                step_id,
                token: "synthetic-token".to_owned(),
                message: "needs a human".to_owned(),
            }))
        } else if self.refusal_for.as_deref() == Some(step_id.as_str()) {
            Err(ExecError::StepRefusal("guard said no".to_owned()))
        } else {
            Ok(())
        };
        Box::pin(async move { result })
    }
}

/// An action run when a named event is emitted, with that event's execution id.
pub type Hook = Arc<dyn Fn(Uuid) -> BoxFuture<'static, ()> + Send + Sync>;

/// A hook that marks the execution cancelled through the real store.
pub fn cancel_hook(pool: Arc<Pool>) -> Hook {
    Arc::new(move |execution_id| {
        let store = ExecutionStore::new(Arc::clone(&pool), Some(PROJECT));
        Box::pin(async move {
            store
                .update_execution_status(execution_id, ExecutionStatus::Cancelled, None, None)
                .await
                .expect("persist cancellation");
        })
    })
}

/// A shared ordered log of collaborator calls.
#[derive(Default)]
pub struct Log(pub Mutex<Vec<String>>);

impl Log {
    pub fn push(&self, entry: impl Into<String>) {
        self.0.lock().unwrap().push(entry.into());
    }

    pub fn entries(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }
}

/// A [`PipelineEvents`] that records `(event, execution_id, payload)`.
#[derive(Default)]
pub struct Events {
    pub seen: Mutex<Vec<(String, Uuid, Value)>>,
    hooks: Vec<(String, Hook)>,
    failing: bool,
    log: Option<Arc<Log>>,
}

impl Events {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn failing() -> Arc<Self> {
        Arc::new(Self {
            failing: true,
            ..Self::default()
        })
    }

    pub fn hooked(event: &str, hook: Hook) -> Arc<Self> {
        Arc::new(Self {
            hooks: vec![(event.to_owned(), hook)],
            ..Self::default()
        })
    }

    pub fn logging(log: Arc<Log>) -> Arc<Self> {
        Arc::new(Self {
            log: Some(log),
            ..Self::default()
        })
    }

    pub fn names(&self) -> Vec<String> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .map(|(name, _, _)| name.clone())
            .collect()
    }

    /// `(event, payload)` pairs in emission order.
    pub fn payloads(&self) -> Vec<(String, Value)> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .map(|(name, _, payload)| (name.clone(), payload.clone()))
            .collect()
    }

    pub fn execution_ids(&self) -> Vec<Uuid> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .map(|(_, id, _)| *id)
            .collect()
    }
}

impl PipelineEvents for Events {
    fn emit<'a>(
        &'a self,
        event: &'a str,
        execution_id: Uuid,
        payload: Map<String, Value>,
    ) -> BoxFuture<'a, Result<(), String>> {
        self.seen
            .lock()
            .unwrap()
            .push((event.to_owned(), execution_id, Value::Object(payload)));
        if let Some(log) = &self.log {
            log.push(format!("event:{event}"));
        }
        let hook = self
            .hooks
            .iter()
            .find(|(name, _)| name == event)
            .map(|(_, hook)| Arc::clone(hook));
        let failing = self.failing;
        Box::pin(async move {
            if let Some(hook) = hook {
                hook(execution_id).await;
            }
            if failing {
                Err("synthetic sink failure".to_owned())
            } else {
                Ok(())
            }
        })
    }
}

/// A [`PipelineLoader`] over a fixed set of definitions.
#[derive(Default)]
pub struct Loader {
    definitions: HashMap<String, Value>,
    pub requested: Mutex<Vec<(String, Uuid)>>,
}

impl Loader {
    pub fn with(definitions: &[Value]) -> Arc<Self> {
        Arc::new(Self {
            definitions: definitions
                .iter()
                .map(|definition| {
                    (
                        definition["name"].as_str().unwrap_or_default().to_owned(),
                        definition.clone(),
                    )
                })
                .collect(),
            requested: Mutex::new(Vec::new()),
        })
    }

    pub fn requested(&self) -> Vec<(String, Uuid)> {
        self.requested.lock().unwrap().clone()
    }
}

impl PipelineLoader for Loader {
    fn load_pipeline<'a>(
        &'a self,
        name: &'a str,
        project_id: Uuid,
    ) -> BoxFuture<'a, Result<Option<Value>, String>> {
        self.requested
            .lock()
            .unwrap()
            .push((name.to_owned(), project_id));
        let found = self.definitions.get(name).cloned();
        Box::pin(async move { Ok(found) })
    }
}

/// The run's child session while it is live.
pub const LIVE_CHILD: SessionRecord = SessionRecord {
    id: CHILD,
    parent_session_id: Some(CALLER),
};

/// The live-session lookup that closing `execution_id`'s child session makes.
pub fn child_lookup(execution_id: Uuid) -> (String, String) {
    (format!("pipeline-{execution_id}"), "pipeline".to_owned())
}

/// A [`PipelineSessions`] that registers [`CHILD`] and records every call.
#[derive(Default)]
pub struct Sessions {
    pub found: Option<SessionRecord>,
    /// The live session `find_active_by_external_id` returns.
    pub active: Option<SessionRecord>,
    /// While set, that session is not registered yet.
    pub hidden: AtomicBool,
    /// Model successful closure in subsequent active-session lookups.
    pub closed_is_inactive: AtomicBool,
    pub fail_find_active: bool,
    pub active_lookups: Mutex<Vec<(String, String)>>,
    pub fail_register: bool,
    pub fail_close: bool,
    pub lookups: Mutex<Vec<(String, Uuid, String)>>,
    pub registered: Mutex<Vec<RegisterSession>>,
    pub marked: Mutex<Vec<Uuid>>,
    pub closed: Mutex<Vec<Uuid>>,
    pub log: Option<Arc<Log>>,
}

impl Sessions {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// A session manager whose live child session is [`CHILD`].
    pub fn with_live_child() -> Arc<Self> {
        Arc::new(Self {
            active: Some(LIVE_CHILD),
            ..Self::default()
        })
    }

    pub fn active_lookups(&self) -> Vec<(String, String)> {
        self.active_lookups.lock().unwrap().clone()
    }

    pub fn registered(&self) -> Vec<RegisterSession> {
        self.registered.lock().unwrap().clone()
    }

    pub fn closed(&self) -> Vec<Uuid> {
        self.closed.lock().unwrap().clone()
    }

    pub fn marked(&self) -> Vec<Uuid> {
        self.marked.lock().unwrap().clone()
    }

    pub fn lookups(&self) -> Vec<(String, Uuid, String)> {
        self.lookups.lock().unwrap().clone()
    }
}

impl PipelineSessions for Sessions {
    fn find_by_external_id<'a>(
        &'a self,
        external_id: &'a str,
        project_id: Uuid,
        source: &'a str,
    ) -> BoxFuture<'a, Result<Option<SessionRecord>, String>> {
        self.lookups
            .lock()
            .unwrap()
            .push((external_id.to_owned(), project_id, source.to_owned()));
        let found = self.found;
        Box::pin(async move { Ok(found) })
    }

    fn find_active_by_external_id<'a>(
        &'a self,
        external_id: &'a str,
        source: &'a str,
    ) -> BoxFuture<'a, Result<Option<SessionRecord>, String>> {
        self.active_lookups
            .lock()
            .unwrap()
            .push((external_id.to_owned(), source.to_owned()));
        let result = if self.fail_find_active {
            Err("synthetic lookup failure".to_owned())
        } else {
            Ok(self.active.filter(|session| {
                !self.hidden.load(Ordering::SeqCst)
                    && (!self.closed_is_inactive.load(Ordering::SeqCst)
                        || self.fail_close
                        || !self.closed.lock().unwrap().contains(&session.id))
            }))
        };
        Box::pin(async move { result })
    }

    fn register(&self, request: RegisterSession) -> BoxFuture<'_, Result<SessionRecord, String>> {
        let parent = request.parent_session_id;
        self.registered.lock().unwrap().push(request);
        let fail = self.fail_register;
        Box::pin(async move {
            if fail {
                Err("synthetic register failure".to_owned())
            } else {
                Ok(SessionRecord {
                    id: CHILD,
                    parent_session_id: Some(parent),
                })
            }
        })
    }

    fn mark_pipeline_agent_type(&self, session_id: Uuid) -> BoxFuture<'_, Result<(), String>> {
        self.marked.lock().unwrap().push(session_id);
        Box::pin(async { Ok(()) })
    }

    fn close(&self, session_id: Uuid) -> BoxFuture<'_, Result<(), String>> {
        self.closed.lock().unwrap().push(session_id);
        if let Some(log) = &self.log {
            log.push("close");
        }
        let fail = self.fail_close;
        Box::pin(async move {
            if fail {
                Err("synthetic close failure".to_owned())
            } else {
                Ok(())
            }
        })
    }
}

/// A [`PromptRunner`] with one scripted reply.
pub struct Prompt {
    reply: Result<String, PromptFailure>,
    pub calls: Mutex<Vec<(Value, String, String)>>,
}

impl Prompt {
    pub fn replying(reply: Result<String, PromptFailure>) -> Arc<Self> {
        Arc::new(Self {
            reply,
            calls: Mutex::new(Vec::new()),
        })
    }

    pub fn calls(&self) -> Vec<(Value, String, String)> {
        self.calls.lock().unwrap().clone()
    }
}

impl PromptRunner for Prompt {
    fn call_feature<'a>(
        &'a self,
        feature_config: &'a Value,
        prompt: &'a str,
        caller: &'a str,
    ) -> BoxFuture<'a, Result<String, PromptFailure>> {
        self.calls.lock().unwrap().push((
            feature_config.clone(),
            prompt.to_owned(),
            caller.to_owned(),
        ));
        let reply = self.reply.clone();
        Box::pin(async move { reply })
    }
}

/// A [`ProjectContext`] with a fixed checkout and branch.
pub struct Project {
    pub path: Option<String>,
    pub branch: Option<String>,
    pub branch_queries: Mutex<Vec<String>>,
}

impl Project {
    pub fn new(path: Option<&str>, branch: Option<&str>) -> Arc<Self> {
        Arc::new(Self {
            path: path.map(str::to_owned),
            branch: branch.map(str::to_owned),
            branch_queries: Mutex::new(Vec::new()),
        })
    }
}

impl ProjectContext for Project {
    fn project_path(&self, _: Uuid) -> BoxFuture<'_, Option<String>> {
        Box::pin(async { self.path.clone() })
    }

    fn current_branch<'a>(&'a self, project_path: &'a str) -> BoxFuture<'a, Option<String>> {
        self.branch_queries
            .lock()
            .unwrap()
            .push(project_path.to_owned());
        let branch = self.branch.clone();
        Box::pin(async move { branch })
    }
}

/// A [`CompletionDelivery`] that writes each call to a shared [`Log`].
pub struct Delivery {
    pub log: Arc<Log>,
}

impl CompletionDelivery for Delivery {
    fn webhook_approval_pending<'a>(
        &'a self,
        _execution: &'a PipelineExecution,
        _pipeline: &'a Value,
        step_id: &'a str,
        _token: &'a str,
        message: &'a str,
    ) -> BoxFuture<'a, ()> {
        self.log
            .push(format!("webhook_approval_pending:{step_id}:{message}"));
        Box::pin(async {})
    }

    fn webhook_completed<'a>(
        &'a self,
        _execution: &'a PipelineExecution,
        _pipeline: &'a Value,
    ) -> BoxFuture<'a, ()> {
        self.log.push("webhook_completed");
        Box::pin(async {})
    }

    fn webhook_failed<'a>(
        &'a self,
        _execution: &'a PipelineExecution,
        _pipeline: &'a Value,
        error: &'a str,
    ) -> BoxFuture<'a, ()> {
        self.log.push(format!("webhook_failed:{error}"));
        Box::pin(async {})
    }

    fn notify_completion<'a>(
        &'a self,
        _execution_id: Uuid,
        status: &'a str,
        _pipeline_name: &'a str,
        outputs: Option<&'a Map<String, Value>>,
        error: Option<&'a str>,
    ) -> BoxFuture<'a, ()> {
        let detail = match (outputs, error) {
            (Some(outputs), _) => Value::Object(outputs.clone()).to_string(),
            (None, Some(error)) => error.to_owned(),
            (None, None) => String::new(),
        };
        self.log.push(format!("notify:{status}:{detail}"));
        Box::pin(async {})
    }
}
