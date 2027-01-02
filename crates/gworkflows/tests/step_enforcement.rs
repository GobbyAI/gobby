//! The step check, then the agent check, over the hub's stored state
//! (`src/gobby/workflows/engine/enforcement_checks.py:378-897`).

#[path = "support/driver_cases.rs"]
pub mod driver_cases;
#[path = "support/step_state_fixtures.rs"]
pub mod step_state_fixtures;
mod support;

use std::future::ready;
use std::pin::pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use driver_cases::event;
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_sessions::variables::StepInstanceMutation;
use gobby_workflows::condition::helpers::sessions::HelperQueries;
use gobby_workflows::condition::rule_queries::{
    AgentDefinitions, AgentRunRecord, DefinitionRecord, InvalidDefinition, MessageRecord,
    QueryFuture, SessionQueries, SessionRecord, SessionRole, TaskQueries, TaskRecord,
};
use gobby_workflows::condition::value::Value as ConditionValue;
use gobby_workflows::condition::{Args, HelperError, HelperFuture};
use gobby_workflows::engine::driver::{DriverError, PassProject};
use gobby_workflows::engine::hub_enforcement::{
    HubToolEnforcement, RunTermination, ToolRegistrations,
};
use gobby_workflows::engine::lifecycle::{
    EnforcementDenial, EnforcementInput, StepVerdict, ToolEnforcement,
};
use gobby_workflows::engine::pass::{HelperContext, HelperHost};
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::event::{HookEventType, SessionSource};
use gobby_workflows::seams::memory::ScriptedCheckout;
use gobby_workflows::seams::{CheckoutReads, LocalCheckout};
use serde_json::{Map, Value, json};
use step_state_fixtures::seed_step_fixture;
use support::{fixture_pool, fixture_runtime, migrated_database};
use uuid::Uuid;

const SESSION: Uuid = Uuid::from_u128(42);
const OTHER_SESSION: Uuid = Uuid::from_u128(48);
const PROJECT: Uuid = Uuid::from_u128(45);
const TASK: Uuid = Uuid::from_u128(50);
const RUN: Uuid = Uuid::from_u128(101);
/// The other session's own agent run.
const OTHER_RUN: Uuid = Uuid::from_u128(102);
/// The other session's step instance.
const OTHER_INSTANCE: Uuid = Uuid::from_u128(103);
/// The agent name `seed_step_fixture` stores.
const AGENT: &str = "synthetic-fixture";
const COUNTS: &str = "_enforcement_denial_counts";
/// The agent definition a session variable can assign.
const ROLE: &str = "quartz";

type Answer = Result<StepVerdict, DriverError>;

/// The seeded session on the isolated hub. Its pool has one free connection, so a read outside the
/// check's own transaction would time out.
struct Hub {
    pool: Arc<Pool>,
    registry: Arc<Registry>,
    definitions: Definitions,
    enforcement: HubToolEnforcement,
    /// The session variables every check is given.
    session_variables: Map<String, Value>,
    /// The verified project every check is given.
    project: PassProject,
}

fn with_hub(test: impl AsyncFnOnce(Hub)) {
    let Some(db) = migrated_database() else {
        return;
    };
    seed_step_fixture(db.url(), SESSION);
    fixture_runtime().block_on(async {
        // A pool has at least two connections; the test holds one throughout.
        let pool = Arc::new(fixture_pool(db.url()));
        let _held = pool.get().await.expect("hold one connection");
        let registry = Arc::new(Registry {
            observer: fixture_pool(db.url()),
            answer: Mutex::new(Ok(false)),
            locks: Mutex::default(),
            ending: Mutex::new(Ok(())),
            endings: Mutex::default(),
        });
        let definitions = Definitions(Arc::new(Mutex::new(Ok(None))));
        let reads = definitions.clone();
        test(Hub {
            enforcement: HubToolEnforcement::new(
                pool.clone(),
                Arc::new(Helpers),
                registry.clone(),
                Arc::new(move || Box::new(reads.clone())),
                registry.clone(),
            ),
            pool,
            registry,
            definitions,
            session_variables: Map::new(),
            project: PassProject::Project(PROJECT),
        })
        .await;
    });
}

/// The one agent definition, for the session and for its name.
#[derive(Clone)]
struct Definitions(Arc<Mutex<Result<Option<DefinitionRecord>, HelperError>>>);

impl Definitions {
    fn set(&self, answer: Result<Option<&[&str]>, HelperError>) {
        *self.0.lock().expect("definition") = answer.map(|held| {
            held.map(|held| DefinitionRecord {
                name: ROLE.to_owned(),
                enabled: true,
                capabilities: held.iter().map(ToString::to_string).collect(),
                ..DefinitionRecord::default()
            })
        });
    }

    fn get(&self) -> Result<Option<DefinitionRecord>, HelperError> {
        self.0.lock().expect("definition").clone()
    }
}

impl AgentDefinitions for Definitions {
    fn session_definition<'a>(
        &'a mut self,
        session_id: &'a str,
    ) -> QueryFuture<'a, Option<DefinitionRecord>> {
        assert_eq!(session_id, SESSION.to_string());
        Box::pin(ready(self.get()))
    }

    fn named_definition<'a>(
        &'a mut self,
        name: &'a str,
        project_id: Option<&'a str>,
    ) -> QueryFuture<'a, Option<Result<DefinitionRecord, InvalidDefinition>>> {
        assert_eq!((name, project_id), (ROLE, Some(&*PROJECT.to_string())));
        Box::pin(ready(self.get().map(|found| found.map(Ok))))
    }
}

/// The registered tools' one answer, and the locks the database held at each question. Also the one
/// answer to ending a run, and each ending asked for.
struct Registry {
    observer: Pool,
    answer: Mutex<Result<bool, HelperError>>,
    locks: Mutex<Vec<Vec<String>>>,
    ending: Mutex<Result<(), DriverError>>,
    endings: Mutex<Vec<Ending>>,
}

/// A run's ending as it was asked for, with what another connection saw at that moment.
#[derive(Clone, Debug, PartialEq)]
struct Ending {
    run_id: String,
    error: String,
    /// The highest stored denial count.
    count: Option<i64>,
    locks: Vec<String>,
}

impl RunTermination for Registry {
    fn fail<'a>(&'a self, run_id: &'a str, error: &'a str) -> BoxFut<'a, Result<(), DriverError>> {
        Box::pin(async move {
            let seen: Result<_, TransactionError> = self
                .observer
                .transaction(None, async |txn| {
                    let highest = format!(
                        "SELECT max(value::bigint) FROM agent_step_instances,
                             jsonb_each_text(variables -> '{COUNTS}' -> 'counts')"
                    );
                    let count = txn.query_one(&highest, &[]).await?.get(0);
                    Ok((count, advisory_locks(txn).await?))
                })
                .await;
            let (count, locks) = seen.expect("read the stored count and the held locks");
            self.endings.lock().expect("endings").push(Ending {
                run_id: run_id.to_owned(),
                error: error.to_owned(),
                count,
                locks,
            });
            self.ending.lock().expect("ending").clone()
        })
    }
}

/// The ending of the seeded run on the `polish` step, asked for with no lock held.
fn ending(rule: &str, count: i64) -> Ending {
    Ending {
        run_id: RUN.to_string(),
        error: format!(
            "Agent run blocked after 3 identical enforcement denials: workflow={AGENT}, \
             step=polish, rule={rule}, target=tool:write"
        ),
        count: Some(count),
        locks: vec![],
    }
}

impl ToolRegistrations for Registry {
    fn is_read_only<'a>(&'a self, _: &'a str, _: &'a str) -> QueryFuture<'a, bool> {
        Box::pin(async move {
            let held: Result<_, TransactionError> = self
                .observer
                .transaction(None, async |txn| advisory_locks(txn).await)
                .await;
            let held = held.expect("read the held locks");
            self.locks.lock().expect("locks").push(held);
            *self.answer.lock().expect("answer")
        })
    }
}

async fn advisory_locks(txn: &Transaction<'_>) -> Result<Vec<String>, TransactionError> {
    let rows = txn
        .query(
            "SELECT classid::text || ':' || objid::text FROM pg_locks
             WHERE locktype = 'advisory' AND granted
               AND database = (SELECT oid FROM pg_database WHERE datname = current_database())
             ORDER BY 1",
            &[],
        )
        .await?;
    Ok(rows.iter().map(|row| row.get(0)).collect())
}

/// `operator_session(name)` is whether the variables hold `name`.
struct Helpers;

impl HelperHost for Helpers {
    fn rule_now(&self) -> Result<chrono::DateTime<chrono::Utc>, HelperError> {
        Err(HelperError::UnavailableReader)
    }

    fn has_function(&self, name: &str) -> bool {
        name == "operator_session"
    }

    fn call<'a>(&'a self, context: HelperContext<'a>, _: &'a str, args: Args) -> HelperFuture<'a> {
        let held = match args.positional.as_slice() {
            [ConditionValue::Str(name)] => Ok(context.variables.contains_key(&**name)),
            _ => Err(HelperError::Exception),
        };
        Box::pin(async move { held.map(ConditionValue::Bool) })
    }
}

/// Session reads for handler conditions, made in the check's own transaction: a session the hub
/// stores has a pending stop signal. Every other read is unavailable.
struct StopReads<'t, 'c> {
    txn: &'t Transaction<'c>,
}

impl SessionQueries for StopReads<'_, '_> {
    fn session<'a>(
        &'a mut self,
        _: &'a str,
        _: Option<&'a str>,
    ) -> QueryFuture<'a, Option<SessionRecord>> {
        unread()
    }

    fn has_pending_messages<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, bool> {
        unread()
    }

    fn has_pending_stop_signal<'a>(&'a mut self, session_id: &'a str) -> QueryFuture<'a, bool> {
        Box::pin(async move {
            let stored = "SELECT EXISTS (SELECT 1 FROM sessions WHERE id::text = $1)";
            let row = self.txn.query_one(stored, &[&session_id]).await;
            row.map(|row| row.get(0)).map_err(|_| HelperError::Seam)
        })
    }

    fn pending_message_count<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, u64> {
        unread()
    }

    fn role<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, SessionRole> {
        unread()
    }

    fn live_terminal<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, Option<String>> {
        unread()
    }

    fn composer<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, String> {
        unread()
    }

    fn agent_run<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, Option<AgentRunRecord>> {
        unread()
    }

    fn message<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, Option<MessageRecord>> {
        unread()
    }

    fn project_context<'a>(
        &'a mut self,
        _: &'a str,
    ) -> QueryFuture<'a, Option<Map<String, Value>>> {
        unread()
    }

    fn assigned_run_checkout<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, Option<String>> {
        unread()
    }

    fn predecessor_folder_readable<'a>(
        &'a mut self,
        _: &'a str,
        _: &'a str,
    ) -> QueryFuture<'a, bool> {
        unread()
    }
}

impl AgentDefinitions for StopReads<'_, '_> {
    fn session_definition<'a>(
        &'a mut self,
        _: &'a str,
    ) -> QueryFuture<'a, Option<DefinitionRecord>> {
        unread()
    }

    fn named_definition<'a>(
        &'a mut self,
        _: &'a str,
        _: Option<&'a str>,
    ) -> QueryFuture<'a, Option<Result<DefinitionRecord, InvalidDefinition>>> {
        unread()
    }
}

/// Task reads for handler conditions: `#40` has no linked commit, and any other task has one.
struct CommitReads;

impl TaskQueries for CommitReads {
    fn task<'a>(&'a mut self, reference: &'a str) -> QueryFuture<'a, Option<TaskRecord>> {
        Box::pin(ready(Ok(Some(TaskRecord {
            has_linked_commits: reference != "#40",
            projected_state: "open".to_owned(),
            task_type: None,
            labels: vec![],
        }))))
    }

    fn task_id<'a>(&'a mut self, _: &'a str) -> QueryFuture<'a, Option<String>> {
        unread()
    }
}

fn unread<'a, T: Send + 'a>() -> QueryFuture<'a, T> {
    Box::pin(ready(Err(HelperError::UnavailableReader)))
}

/// Gives a closure the signature of a session-read source: it builds the reads for a project in
/// the check's transaction.
fn session_reads<F>(source: F) -> F
where
    F: for<'t> Fn(&'t Transaction<'_>, Uuid) -> Box<dyn HelperQueries + Send + 't> + Send + Sync,
{
    source
}

/// Gives a closure the signature of a task-read source.
fn task_reads<F>(source: F) -> F
where
    F: for<'t> Fn(&'t Transaction<'_>, Uuid) -> Box<dyn TaskQueries + Send + 't> + Send + Sync,
{
    source
}

impl Hub {
    /// Rebuild the enforcement with session and task reads for handler conditions. Each read
    /// records the project it was built for in `scopes`.
    fn with_helper_reads(&mut self, scopes: &Arc<Mutex<Vec<Uuid>>>) {
        let reads = self.definitions.clone();
        let (sessions, tasks) = (scopes.clone(), scopes.clone());
        self.enforcement = HubToolEnforcement::new(
            self.pool.clone(),
            Arc::new(Helpers),
            self.registry.clone(),
            Arc::new(move || Box::new(reads.clone())),
            self.registry.clone(),
        )
        .with_helper_reads(
            Arc::new(session_reads(move |txn, project| {
                sessions.lock().expect("scopes").push(project);
                Box::new(StopReads { txn })
            })),
            Arc::new(task_reads(move |_, project| {
                tasks.lock().expect("scopes").push(project);
                Box::new(CommitReads)
            })),
        );
    }

    async fn change(&self, statement: &str) {
        self.pool
            .get()
            .await
            .expect("fixture client")
            .batch_execute(statement)
            .await
            .expect("change the stored state");
    }

    /// Put the session's instance on `step` of a workflow that is not installed.
    async fn on_step(&self, step: &str, variables: Value, steps: Value) {
        self.change(&format!(
            "UPDATE agent_step_instances SET current_step = '{step}', variables = '{variables}'"
        ))
        .await;
        self.rules(steps).await;
    }

    async fn rules(&self, steps: Value) {
        self.pool
            .get()
            .await
            .expect("fixture client")
            .execute(
                "UPDATE agent_step_instances SET snapshot_json = $1::text::jsonb",
                &[&json!({"steps": steps}).to_string()],
            )
            .await
            .expect("store the snapshot");
    }

    async fn add_other_session(&self) {
        self.change(&format!(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num)
             SELECT '{OTHER_SESSION}', 'other-fixture', machine_id, source, project_id, 2
             FROM sessions WHERE id = '{SESSION}'"
        ))
        .await;
    }

    async fn add_task(&self) {
        self.change(&format!(
            "INSERT INTO tasks (id, project_id, title, seq_num)
             VALUES ('{TASK}', '{PROJECT}', 'fixture', 40)"
        ))
        .await;
    }

    /// A running, autonomous agent run of the session, bound to `task`.
    async fn add_run(&self, task: Option<Uuid>) {
        self.add_other_session().await;
        let task = task.map_or("NULL".to_owned(), |task| format!("'{task}'"));
        self.change(&format!(
            "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id, provider,
                                     prompt, status, task_id)
             SELECT '{RUN}', machine_id, '{OTHER_SESSION}', id, 'codex', 'synthetic', 'running',
                    {task}
             FROM sessions WHERE id = '{SESSION}'"
        ))
        .await;
    }

    /// A copy of the seeded step instance for the other session, and a running, autonomous agent
    /// run of its own. Call after `add_run`, which adds the other session.
    async fn add_other_run(&self) {
        self.change(&format!(
            "INSERT INTO agent_step_instances (id, session_id, agent_name, agent_step_workflow_id,
                                               current_step, snapshot_json, variables)
             SELECT '{OTHER_INSTANCE}', '{OTHER_SESSION}', agent_name, agent_step_workflow_id,
                    current_step, snapshot_json, variables
             FROM agent_step_instances WHERE session_id = '{SESSION}';
             INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id, provider,
                                     prompt, status)
             SELECT '{OTHER_RUN}', machine_id, '{SESSION}', id, 'codex', 'synthetic', 'running'
             FROM sessions WHERE id = '{OTHER_SESSION}'"
        ))
        .await;
    }

    async fn check(&self, (tool, input): (&str, Value)) -> Answer {
        self.check_as(Some(SESSION), (tool, input)).await
    }

    async fn check_as(&self, session_id: Option<Uuid>, call: (&str, Value)) -> Answer {
        self.judge(session_id, call, async |input| {
            self.enforcement.step(input, None).await
        })
        .await
    }

    async fn judge<T>(
        &self,
        session_id: Option<Uuid>,
        (tool, input): (&str, Value),
        check: impl AsyncFnOnce(EnforcementInput<'_>) -> T,
    ) -> T {
        let classes = ToolClassPolicy::new([""; 0]);
        let mut hook = event(SessionSource::Claude);
        hook.event_type = HookEventType::BeforeTool;
        check(EnforcementInput {
            event: &hook,
            session_id,
            project: self.project,
            tool_classes: &classes,
            data: &object(json!({"tool_name": tool, "tool_input": input})),
            variables: &self.session_variables,
        })
        .await
    }

    /// The agent check's answer.
    async fn agent_as(
        &self,
        session_id: Option<Uuid>,
        call: (&str, Value),
    ) -> Result<Option<EnforcementDenial>, DriverError> {
        self.judge(session_id, call, async |input| {
            self.enforcement.agent(input, false).await
        })
        .await
    }

    /// The reason the agent check refuses a call with, and `None` for an admitted one.
    async fn agent_refusal(&self, call: (&str, Value)) -> Option<String> {
        let denial = self.agent_as(Some(SESSION), call).await;
        denial
            .expect("the agent check answers")
            .map(|denial| denial.reason)
    }

    /// The reason a call is refused with, and `None` for an admitted one.
    async fn refusal(&self, call: (&str, Value)) -> Option<String> {
        let verdict = self.check(call).await.expect("the check answers");
        verdict.denial.map(|denial| denial.reason)
    }

    /// The whole stored instance.
    async fn instance(&self) -> Value {
        let text: String = self
            .pool
            .get()
            .await
            .expect("fixture client")
            .query_one(
                "SELECT to_jsonb(i)::text FROM agent_step_instances i WHERE session_id = $1::text::uuid",
                &[&SESSION.to_string()],
            )
            .await
            .expect("read the instance")
            .get(0);
        serde_json::from_str(&text).expect("decode the instance")
    }

    /// The instance's variables without the denial counts, and the count of each target.
    async fn variables(&self) -> (Value, Vec<(String, i64)>) {
        let mut variables = object(self.instance().await["variables"].clone());
        let state = variables.remove(COUNTS);
        let counts = state.map_or_else(Map::new, |state| object(state["counts"].clone()));
        let counts = counts
            .iter()
            .map(|(key, count)| {
                let key: Value = serde_json::from_str(key).expect("decode a count's key");
                let target = key["target"].as_str().expect("a target").to_owned();
                (target, count.as_i64().expect("a count"))
            })
            .collect();
        (Value::Object(variables), counts)
    }

    /// Every ending of a run that was asked for.
    fn endings(&self) -> Vec<Ending> {
        self.registry.endings.lock().expect("endings").clone()
    }

    /// The result, the named tool and the reason of every audit row.
    async fn audit(&self) -> Vec<(String, Option<String>, String)> {
        self.pool
            .get()
            .await
            .expect("fixture client")
            .query(
                "SELECT result, tool_name, reason FROM workflow_audit_log ORDER BY id",
                &[],
            )
            .await
            .expect("read the audit rows")
            .iter()
            .map(|row| (row.get(0), row.get(1), row.get(2)))
            .collect()
    }
}

fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        other => panic!("expected an object: {other}"),
    }
}

fn proxied(target: &str, arguments: Value) -> (&'static str, Value) {
    let (server, tool) = target.split_once(':').expect("server:tool");
    (
        "mcp__gobby__call_tool",
        json!({"server_name": server, "tool_name": tool, "arguments": arguments}),
    )
}

fn write_file() -> (&'static str, Value) {
    ("Write", json!({"file_path": "notes.txt"}))
}

fn admitted(changes: Value) -> Answer {
    Ok(StepVerdict {
        denial: None,
        changes: object(changes),
    })
}

fn counted(target: &str, count: i64) -> (String, i64) {
    (target.to_owned(), count)
}

fn audited(result: &str, tool: &str, reason: &str) -> (String, Option<String>, String) {
    (result.to_owned(), Some(tool.to_owned()), reason.to_owned())
}

/// The audit row of a handler's write.
fn written(name: &str) -> (String, Option<String>, String) {
    let reason = format!("Set workflow variable '{name}'");
    ("set".to_owned(), None, reason)
}

/// A first step that binds its task and refuses `Write`, then one that refuses nothing.
fn binding_steps() -> Value {
    json!([
        {
            "name": "mend",
            "blocked_tools": ["Write"],
            "on_mcp_success": [
                {"server": "gobby-tasks", "tool": "claim_task", "variable": "assigned_task_id"},
            ],
        },
        {"name": "polish"},
    ])
}

/// :224-283, :682-696, :748-752: a refusal is stored, not only answered. The audit keeps the
/// counted reason, and a count is saved with the installed defaults under the stored variables
/// (step_instances.py:230-233). Without a run nothing is counted.
#[test]
fn refusals_are_counted_for_a_run_and_always_audited() {
    with_hub(async |hub| {
        let steps = json!([{"name": "polish", "blocked_tools": ["Write"]}]);
        hub.on_step("polish", json!({"hue": "blue"}), steps.clone())
            .await;
        let definition =
            json!({"prompts": {"agent": "fixture"}, "workflows": {"rule_selectors": {}}});
        hub.change(&format!(
            "INSERT INTO agent_definitions (id, name, definition_json)
             VALUES ('{PROJECT}', '{AGENT}', '{definition}');
             INSERT INTO agent_step_workflows (id, agent_definition_id, variables_json, steps_json)
             VALUES ('{PROJECT}', '{PROJECT}', '{{\"hue\": \"red\", \"size\": 1}}', '{steps}')"
        ))
        .await;

        let plain = hub.refusal(write_file()).await.expect("a refusal");
        assert!(
            plain.starts_with(&format!(
                "Rule enforced by Gobby: [step-enforcement:{AGENT}/polish]\n\
                 Tool 'Write' is blocked in the 'polish' step."
            )),
            "{plain}"
        );
        assert_eq!(hub.variables().await, (json!({"hue": "blue"}), vec![]));

        hub.add_run(None).await;
        let mut reasons = Vec::new();
        for _ in 0..3 {
            reasons.push(hub.refusal(write_file()).await.expect("a refusal"));
        }
        let third = format!(
            "{plain}\nThe third identical denial transitioned agent run {RUN} to a terminal \
             blocked state. The guarded step was not advanced."
        );
        assert_eq!(reasons, [plain.clone(), plain.clone(), third.clone()]);
        assert_eq!(
            hub.variables().await,
            (
                json!({"hue": "blue", "size": 1}),
                vec![counted("tool:write", 3)]
            )
        );
        assert_eq!(
            hub.audit().await,
            [&plain, &plain, &plain, &third].map(|reason| audited("block", "Write", reason))
        );
    });
}

/// A count that cannot be read keeps the call refused (coordinator ruling 8e9e9987).
#[test]
fn unreadable_count_keeps_the_refusal() {
    with_hub(async |hub| {
        let steps = json!([{"name": "polish", "blocked_tools": ["Write"]}]);
        hub.on_step("polish", json!({}), steps).await;
        hub.add_run(None).await;
        let plain = hub.refusal(write_file()).await.expect("a refusal");

        let mut variables = hub.instance().await["variables"].clone();
        for count in variables[COUNTS]["counts"]
            .as_object_mut()
            .expect("the counts")
            .values_mut()
        {
            *count = json!("many");
        }
        hub.pool
            .get()
            .await
            .expect("fixture client")
            .execute(
                "UPDATE agent_step_instances SET variables = $1::text::jsonb",
                &[&variables.to_string()],
            )
            .await
            .expect("store an unreadable count");
        let before = hub.instance().await;
        assert_eq!(hub.refusal(write_file()).await, Some(plain.clone()));
        assert_eq!(hub.instance().await, before);
        assert_eq!(
            hub.audit().await,
            [&plain, &plain].map(|reason| audited("block", "Write", reason))
        );
    });
}

/// :320-358, :888-896: an admitted call ends the count of its own target, and leaves the instance
/// alone when there is none.
#[test]
fn admitted_call_clears_its_targets_count() {
    with_hub(async |hub| {
        let blocking =
            |tools: &[&str]| json!([{"name": "polish", "blocked_tools": tools, "idle": false}]);
        hub.on_step(
            "polish",
            json!({"hue": "blue"}),
            blocking(&["Edit", "Write"]),
        )
        .await;
        hub.add_run(None).await;
        let edit = || ("Edit", json!({"file_path": "notes.txt"}));
        assert!(hub.refusal(write_file()).await.is_some());
        assert!(hub.refusal(edit()).await.is_some());

        hub.rules(blocking(&["Edit"])).await;
        assert_eq!(hub.check(write_file()).await, admitted(json!({})));
        assert_eq!(
            hub.variables().await,
            (json!({"hue": "blue"}), vec![counted("tool:edit", 1)])
        );

        hub.rules(blocking(&[])).await;
        assert_eq!(hub.check(edit()).await, admitted(json!({})));
        let cleared = hub.instance().await;
        assert_eq!(cleared["variables"], json!({"hue": "blue"}));
        assert_eq!(hub.check(edit()).await, admitted(json!({})));
        assert_eq!(hub.instance().await, cleared);
        assert_eq!(hub.audit().await.len(), 2);
    });
}

/// :763-794: the run's claim of its own task is admitted outside the step's list, ends its count
/// and is the one audited admission.
#[test]
fn own_claim_clears_its_count_and_is_audited() {
    const CLAIM: &str = "gobby-tasks:claim_task";
    with_hub(async |hub| {
        let blocked = json!([{"name": "polish", "blocked_mcp_tools": [CLAIM]}]);
        hub.on_step("polish", json!({}), blocked).await;
        hub.add_task().await;
        hub.add_run(Some(TASK)).await;
        let claim = || proxied(CLAIM, json!({"task_id": "#40"}));
        let refused = hub.refusal(claim()).await.expect("a refusal");
        assert_eq!(
            hub.variables().await,
            (json!({}), vec![counted("mcp:gobby-tasks:claim_task", 1)])
        );

        hub.rules(json!([{"name": "polish", "allowed_mcp_tools": ["relay:look"]}]))
            .await;
        assert_eq!(hub.check(claim()).await, admitted(json!({})));
        assert_eq!(hub.variables().await, (json!({}), vec![]));
        assert_eq!(
            hub.audit().await,
            [
                audited("block", CLAIM, &refused),
                audited("allow", CLAIM, "claim_task targets this run's own task"),
            ]
        );
    });
}

/// enforcement_handlers.py:118-198: a handler's writes are stored for the instance and answered
/// for the session, with or without a run. They stand on the handler's refusal, which is audited
/// and not counted. An admitted call also ends its target's count.
#[test]
fn handler_writes_are_stored_and_answered() {
    with_hub(async |hub| {
        let handlers = json!([{"name": "polish", "on_mcp_before": [
            {"server": "gobby-tasks", "tool": "look", "action": "set_variable",
             "variable": "seen", "value": "tool_input.get('task_id')"},
            {"server": "relay", "tool": "keep", "action": "set_variable",
             "variable": "hue", "value": "red", "when": "operator_session('hue')"},
            {"server": "relay", "tool": "keep", "action": "block", "reason": "Not now."},
        ]}]);
        hub.on_step("polish", json!({"hue": "blue"}), handlers.clone())
            .await;
        hub.add_task().await;
        let keep = || proxied("relay:keep", json!({}));
        let look = || proxied("gobby-tasks:look", json!({"task_id": "#40"}));

        let verdict = hub.check(keep()).await.expect("the check answers");
        assert_eq!(verdict.changes, object(json!({"hue": "red"})));
        let refused = verdict.denial.expect("the handler's refusal").reason;
        assert_eq!(
            refused,
            format!("Rule enforced by Gobby: [step-enforcement:{AGENT}/polish]\nNot now.")
        );
        assert_eq!(hub.variables().await, (json!({"hue": "red"}), vec![]));

        hub.add_run(None).await;
        assert_eq!(hub.refusal(keep()).await.as_ref(), Some(&refused));
        assert_eq!(hub.variables().await, (json!({"hue": "red"}), vec![]));

        hub.rules(json!([{"name": "polish", "blocked_mcp_tools": ["gobby-tasks:look"]}]))
            .await;
        let blocked = hub.refusal(look()).await.expect("a refusal");
        assert_eq!(
            hub.variables().await.1,
            [counted("mcp:gobby-tasks:look", 1)]
        );
        hub.rules(handlers).await;
        assert_eq!(hub.check(look()).await, admitted(json!({"seen": TASK})));
        assert_eq!(
            hub.variables().await,
            (json!({"hue": "red", "seen": TASK}), vec![])
        );
        assert_eq!(
            hub.audit().await,
            [
                written("hue"),
                audited("block", "relay:keep", &refused),
                written("hue"),
                audited("block", "relay:keep", &refused),
                audited("block", "gobby-tasks:look", &blocked),
                written("seen"),
            ]
        );
    });
}

/// The step check hands a handler's condition the checkout helpers it was lent.
#[test]
fn handler_condition_reads_the_lent_checkout() {
    with_hub(async |hub| {
        let handlers = json!([{"name": "polish", "on_mcp_before": [
            {"server": "relay", "tool": "keep", "variable": "hue", "value": "red",
             "when": "write_paths_match({}, {'file_path': 'docs/a.md'}, '/synthetic/work/docs/.*')"},
        ]}]);
        hub.on_step("polish", json!({}), handlers).await;
        let local = LocalCheckout::default();
        let mut node = ScriptedCheckout::default();
        let mut reads = CheckoutReads::new(EpochScope::Local, "/synthetic/work", &local, &mut node);
        let call = proxied("relay:keep", json!({}));
        let answer = hub
            .judge(Some(SESSION), call, async |input| {
                hub.enforcement.step(input, Some(&mut reads)).await
            })
            .await;
        assert_eq!(answer, admitted(json!({"hue": "red"})));
    });
}

/// enforcement_handlers.py `_process_step_before_mcp_tool` evaluates a handler's `when` with
/// `_evaluate_condition`, whose helpers `_build_allowed_funcs` builds with the task and session
/// managers (safe_evaluator.py:579, :612). So a session helper and a task helper answer through
/// the caller's reads for the verified project, made in the check's own transaction (coordinator
/// ruling e6d8a31f). The pool has no other free connection. A block whose condition does not hold
/// refuses nothing, and a write whose condition holds is kept.
#[test]
fn handler_condition_reads_session_and_task_helpers() {
    with_hub(async |mut hub| {
        let scopes = Arc::new(Mutex::new(Vec::new()));
        hub.with_helper_reads(&scopes);
        let handlers = json!([{"name": "polish", "on_mcp_before": [
            {"server": "relay", "tool": "keep", "variable": "stopped", "value": "yes",
             "when": "has_stop_signal(session_id)"},
            {"server": "relay", "tool": "keep", "variable": "fresh", "value": "yes",
             "when": "task_has_no_commits('#40')"},
            {"server": "relay", "tool": "keep", "action": "block", "reason": "Halted.",
             "when": "has_stop_signal('ghost') or not task_has_no_commits('#40')"},
        ]}]);
        hub.on_step("polish", json!({}), handlers).await;
        let answer = hub.check(proxied("relay:keep", json!({}))).await;
        assert_eq!(answer, admitted(json!({"stopped": "yes", "fresh": "yes"})));
        let seen = scopes.lock().expect("scopes").clone();
        assert!(!seen.is_empty(), "no read was built");
        assert!(seen.iter().all(|project| *project == PROJECT), "{seen:?}");
    });
}

/// A check with no verified project builds no reads, so a session or task helper is unavailable:
/// the block holds and the write is skipped (security conditions cfbde71f).
#[test]
fn handler_condition_without_a_project_builds_no_reads() {
    with_hub(async |mut hub| {
        let scopes = Arc::new(Mutex::new(Vec::new()));
        hub.with_helper_reads(&scopes);
        hub.project = PassProject::GlobalOnly;
        let handlers = json!([{"name": "polish", "on_mcp_before": [
            {"server": "relay", "tool": "keep", "variable": "stopped", "value": "yes",
             "when": "has_stop_signal(session_id)"},
            {"server": "relay", "tool": "keep", "action": "block", "reason": "Unscoped.",
             "when": "task_has_no_commits('#40')"},
        ]}]);
        hub.on_step("polish", json!({}), handlers).await;
        let verdict = hub
            .check(proxied("relay:keep", json!({})))
            .await
            .expect("the check answers");
        assert_eq!(verdict.changes, Map::new());
        assert_eq!(
            verdict.denial.map(|denial| denial.reason),
            Some(format!(
                "Rule enforced by Gobby: [step-enforcement:{AGENT}/polish]\nUnscoped."
            ))
        );
        let seen = scopes.lock().expect("scopes").clone();
        assert!(seen.is_empty(), "{seen:?}");
    });
}

/// `_evaluate_condition` fails closed for a block and open for a write. A name that no reader
/// binds still cannot be evaluated when the reads are supplied, so the block holds and the write
/// is skipped.
#[test]
fn handler_condition_with_an_unbound_helper_still_refuses() {
    with_hub(async |mut hub| {
        hub.with_helper_reads(&Arc::default());
        let handlers = json!([{"name": "polish", "on_mcp_before": [
            {"server": "relay", "tool": "keep", "variable": "lost", "value": "yes",
             "when": "unbound_reader()"},
            {"server": "relay", "tool": "keep", "action": "block", "reason": "Unread.",
             "when": "unbound_reader()"},
        ]}]);
        hub.on_step("polish", json!({}), handlers).await;
        let verdict = hub
            .check(proxied("relay:keep", json!({})))
            .await
            .expect("the check answers");
        assert_eq!(verdict.changes, Map::new());
        assert_eq!(
            verdict.denial.map(|denial| denial.reason),
            Some(format!(
                "Rule enforced by Gobby: [step-enforcement:{AGENT}/polish]\nUnread."
            ))
        );
    });
}

/// :596-632: an admitted exit answers the step it left early, or null, for the session alone.
#[test]
fn early_exit_is_answered_and_not_stored() {
    with_hub(async |hub| {
        let listing = |allowed: &str| json!([{"name": "polish", "allowed_mcp_tools": [allowed]}]);
        hub.on_step("polish", json!({}), listing("relay:look"))
            .await;
        hub.add_run(None).await;
        let before = hub.instance().await;
        let exit = |arguments| proxied("gobby-agents:end_agent_run", arguments);
        let early = hub.check(exit(json!({"blockers": ["stuck"]}))).await;
        assert_eq!(early, admitted(json!({"_agent_early_exit_step": "polish"})));
        assert_eq!(hub.instance().await, before);

        hub.rules(listing("gobby-agents:end_agent_run")).await;
        let before = hub.instance().await;
        let granted = hub.check(exit(json!({}))).await;
        assert_eq!(granted, admitted(json!({"_agent_early_exit_step": null})));
        assert_eq!(hub.instance().await, before);
        assert_eq!(hub.audit().await, []);
    });
}

/// :537-540, step_binding.py:55-123: a lost task binding sends the instance back first, so the call
/// is judged on the step that binds. The session variables name the binding, and their stale claim
/// of it is not trusted. A check that cannot answer keeps nothing, the rewind included.
#[test]
fn lost_binding_is_rewound_before_the_check() {
    with_hub(async |mut hub| {
        hub.on_step("polish", json!({}), binding_steps()).await;
        hub.session_variables = object(json!({
            "assigned_task_id": TASK,
            "claimed_tasks": {(TASK.to_string()): "#40"},
        }));
        let before = hub.instance().await;
        let mut answers = Vec::new();
        for error in [HelperError::UnavailableReader, HelperError::Deadline] {
            *hub.registry.answer.lock().expect("answer") = Err(error);
            answers.push(hub.check(proxied("relay:look", json!({}))).await);
            assert_eq!(hub.instance().await, before);
        }
        assert_eq!(
            answers,
            [
                Err(DriverError::SeamUnavailable),
                Err(DriverError::DeadlineExceeded)
            ]
        );

        let reason = hub.refusal(write_file()).await.expect("a refusal");
        assert!(reason.contains("in the 'mend' step"), "{reason}");
        assert_eq!(hub.instance().await["current_step"], "mend");
    });
}

/// A refusal that cannot be audited is an error: neither its count nor the rewind before it stays.
#[test]
fn failed_audit_write_keeps_nothing() {
    with_hub(async |hub| {
        let bound = json!({"assigned_task_id": TASK});
        hub.on_step("polish", bound, binding_steps()).await;
        hub.add_run(None).await;
        // Only the login role owns the table.
        hub.change(
            "RESET ROLE;
             ALTER TABLE workflow_audit_log ADD CHECK (result <> 'block');
             SET ROLE gobby_daemon_runtime",
        )
        .await;
        let before = hub.instance().await;
        let answer = hub.check(write_file()).await;
        assert_eq!(answer, Err(DriverError::SeamUnavailable));
        assert_eq!(hub.instance().await, before);
    });
}

/// :535-539, :802-803, :951-956: the whole check holds the session's step-instance lock. A tool
/// registered as read-only passes the step's list.
#[test]
fn check_holds_the_step_instance_lock() {
    with_hub(async |hub| {
        let steps = json!([{"name": "polish", "allowed_mcp_tools": ["relay:keep"]}]);
        hub.on_step("polish", json!({}), steps).await;
        let look = || proxied("relay:look", json!({}));
        assert!(hub.refusal(look()).await.is_some());
        *hub.registry.answer.lock().expect("answer") = Ok(true);
        assert_eq!(hub.check(look()).await, admitted(json!({})));

        let lock = StepInstanceMutation::new(SESSION);
        let held: Result<_, TransactionError> = hub
            .pool
            .transaction(Some(&lock), async |txn| advisory_locks(txn).await)
            .await;
        let held = held.expect("read the lock");
        assert_eq!(held.len(), 1);
        let seen = hub.registry.locks.lock().expect("locks").clone();
        assert_eq!(seen, [held.clone(), held]);
    });
}

/// idle_declaration.py:145-170: an idle step admits the declaration for the caller's own session,
/// which a reference names within the caller's project.
#[test]
fn idle_declaration_names_the_callers_own_session() {
    with_hub(async |hub| {
        let steps = json!([{"name": "polish", "idle": true, "allowed_tools": ["Read"]}]);
        hub.on_step("polish", json!({}), steps).await;
        hub.add_other_session().await;
        let mut admitted = Vec::new();
        for target in ["#1", &SESSION.to_string(), "#2", "#3", "step-fixture#1"] {
            let input = json!({"name": "seat_idle", "value": true, "session_id": target});
            let refusal = hub.refusal(("mcp__gobby__set_variable", input)).await;
            admitted.push(refusal.is_none());
        }
        assert_eq!(admitted, [true, true, false, false, true]);
    });
}

/// :360-376: a call is free without a session or an active step. A stored snapshot that does not
/// validate keeps it refused (coordinator ruling 56595353).
#[test]
fn only_an_active_step_restricts_a_call() {
    with_hub(async |hub| {
        let steps = json!([{"name": "polish", "blocked_tools": ["Write"]}]);
        hub.on_step("polish", json!({}), steps).await;
        let mut answers = vec![hub.check_as(None, write_file()).await];
        answers.push(hub.check_as(Some(OTHER_SESSION), write_file()).await);
        hub.change("UPDATE agent_step_instances SET enabled = false")
            .await;
        answers.push(hub.check(write_file()).await);
        hub.change("UPDATE agent_step_instances SET enabled = true, snapshot_json = '{}'")
            .await;
        answers.push(hub.check(write_file()).await);
        let free = || admitted(json!({}));
        assert_eq!(
            answers,
            [free(), free(), free(), Err(DriverError::InputUnavailable)]
        );
    });
}

/// :224-283, :451-470, definition_binding.py:16-44: for a run, the agent check's refusals count on
/// the active step, the missing definition's too. They leave no row of the step check's audit. An
/// admitted base-merge write is not counted.
#[test]
fn agent_refusals_are_counted_on_the_active_step() {
    with_hub(async |mut hub| {
        hub.on_step(
            "polish",
            json!({"hue": "blue"}),
            json!([{"name": "polish"}]),
        )
        .await;
        hub.session_variables = object(json!({
            "_agent_type": ROLE,
            "_agent_blocked_tools": ["Write"],
            "_agent_blocked_mcp_tools": [],
        }));
        hub.definitions.set(Ok(Some(&[])));
        let plain = hub.agent_refusal(write_file()).await.expect("a refusal");
        assert_eq!(hub.variables().await, (json!({"hue": "blue"}), vec![]));

        hub.add_run(None).await;
        let mut reasons = Vec::new();
        for _ in 0..3 {
            reasons.push(hub.agent_refusal(write_file()).await.expect("a refusal"));
        }
        let third = format!(
            "{plain}\nThe third identical denial transitioned agent run {RUN} to a terminal \
             blocked state. The guarded step was not advanced."
        );
        assert_eq!(reasons, [plain.clone(), plain, third]);
        let merge = hub.judge(Some(SESSION), write_file(), async |input| {
            hub.enforcement.agent(input, true).await
        });
        assert_eq!(merge.await, Ok(None));

        hub.definitions.set(Ok(None));
        let missing = hub.agent_refusal(write_file()).await.expect("a refusal");
        assert!(missing.contains("is missing or disabled"), "{missing}");
        let (variables, mut counts) = hub.variables().await;
        counts.sort();
        assert_eq!(variables, json!({"hue": "blue"}));
        assert_eq!(
            counts,
            [counted("definition:quartz", 1), counted("tool:write", 3)]
        );
        assert_eq!(hub.audit().await, []);
    });
}

/// :233-243: a refusal that cannot be counted stands as it is. That is one without a session, on a
/// count that cannot be read, on a snapshot that does not validate, or without an active step.
#[test]
fn uncounted_agent_refusal_stands() {
    with_hub(async |mut hub| {
        hub.on_step("polish", json!({}), json!([{"name": "polish"}]))
            .await;
        hub.add_run(None).await;
        hub.session_variables = object(json!({"_agent_blocked_tools": ["Write"]}));
        let plain = hub.agent_refusal(write_file()).await;
        assert!(plain.is_some());
        assert_eq!(hub.variables().await.1, [counted("tool:write", 1)]);

        let sessionless = hub.agent_as(None, write_file()).await;
        let sessionless = sessionless.expect("the agent check answers");
        assert_eq!(sessionless.map(|denial| denial.reason), plain);
        assert_eq!(hub.variables().await.1, [counted("tool:write", 1)]);
        for change in [
            "snapshot_json = '{}'",
            r#"snapshot_json = '{"steps": [{"name": "polish"}]}', enabled = false"#,
            r#"variables = replace(variables::text, ': 1}', ': "many"}')::jsonb, enabled = true"#,
        ] {
            hub.change(&format!("UPDATE agent_step_instances SET {change}"))
                .await;
            let before = hub.instance().await;
            assert_eq!(hub.agent_refusal(write_file()).await, plain, "{change}");
            assert_eq!(hub.instance().await, before, "{change}");
        }
    });
}

/// The count is read and saved under the session's step-instance lock, so a step check that runs
/// at the same time loses neither its own count nor this one.
#[test]
fn agent_refusal_is_counted_under_the_step_instance_lock() {
    with_hub(async |mut hub| {
        hub.on_step("polish", json!({}), json!([{"name": "polish"}]))
            .await;
        hub.add_run(None).await;
        hub.session_variables = object(json!({"_agent_blocked_tools": ["Write"]}));
        let mut refusal = pin!(hub.agent_refusal(write_file()));
        let lock = StepInstanceMutation::new(SESSION);
        let waited: Result<bool, TransactionError> = hub
            .registry
            .observer
            .transaction(Some(&lock), async |txn| {
                loop {
                    let pause = Duration::from_millis(20);
                    if tokio::time::timeout(pause, &mut refusal).await.is_ok() {
                        return Ok(false);
                    }
                    let waiting = "SELECT EXISTS (SELECT 1 FROM pg_locks
                         WHERE locktype = 'advisory' AND NOT granted AND database =
                             (SELECT oid FROM pg_database WHERE datname = current_database()))";
                    if txn.query_one(waiting, &[]).await?.get(0) {
                        return Ok(true);
                    }
                }
            })
            .await;
        assert!(
            waited.expect("hold the lock"),
            "the refusal waits for the lock"
        );
        assert!(refusal.await.is_some());
        assert_eq!(hub.variables().await.1, [counted("tool:write", 1)]);
    });
}

/// :269-318, core.py:585: the step check's third identical refusal ends the run once its count and
/// its audit row are stored. One that cannot be stored is an error and ends nothing.
#[test]
fn third_step_refusal_ends_the_run_once_stored() {
    with_hub(async |hub| {
        let steps = json!([{"name": "polish", "blocked_tools": ["Write"]}]);
        hub.on_step("polish", json!({}), steps).await;
        hub.add_run(None).await;
        for _ in 0..2 {
            assert!(hub.refusal(write_file()).await.is_some());
        }
        // Only the login role owns the table.
        hub.change(
            "RESET ROLE;
             ALTER TABLE workflow_audit_log
                 ADD CONSTRAINT unaudited CHECK (result <> 'block') NOT VALID;
             SET ROLE gobby_daemon_runtime",
        )
        .await;
        let answer = hub.check(write_file()).await;
        assert_eq!(answer, Err(DriverError::SeamUnavailable));
        assert_eq!(hub.endings(), []);

        hub.change(
            "RESET ROLE;
             ALTER TABLE workflow_audit_log DROP CONSTRAINT unaudited;
             SET ROLE gobby_daemon_runtime",
        )
        .await;
        assert!(hub.refusal(write_file()).await.is_some());
        assert_eq!(hub.endings(), [ending("step-native-tool-block", 3)]);
    });
}

/// :313-318, core.py:559: the agent check's third identical refusal ends the run too. It stands
/// with its count when the run cannot be ended, and the next one asks again.
#[test]
fn failed_run_ending_keeps_the_agent_refusal() {
    with_hub(async |mut hub| {
        hub.on_step("polish", json!({}), json!([{"name": "polish"}]))
            .await;
        hub.add_run(None).await;
        hub.session_variables = object(json!({"_agent_blocked_tools": ["Write"]}));
        *hub.registry.ending.lock().expect("ending") = Err(DriverError::SeamUnavailable);
        for _ in 0..2 {
            assert!(hub.agent_refusal(write_file()).await.is_some());
        }
        assert_eq!(hub.endings(), []);

        let mut reasons = Vec::new();
        for _ in 0..2 {
            reasons.push(hub.agent_refusal(write_file()).await.expect("a refusal"));
        }
        assert!(reasons[0].contains("to a terminal blocked state"));
        assert_eq!(reasons[0], reasons[1]);
        assert_eq!(hub.variables().await.1, [counted("tool:write", 4)]);
        assert_eq!(
            hub.endings(),
            [3, 4].map(|count| ending("agent-native-tool-block", count))
        );
    });
}

/// :279 and :285-318 (`test_pending_terminal_denials_are_isolated_by_session`): a third identical
/// refusal ends only its own session's run. Another session's refusals of the same call count on
/// its own instance and end nothing.
#[test]
fn third_refusal_ends_only_its_own_sessions_run() {
    with_hub(async |hub| {
        let steps = json!([{"name": "polish", "blocked_tools": ["Write"]}]);
        hub.on_step("polish", json!({}), steps).await;
        hub.add_run(None).await;
        hub.add_other_run().await;
        for _ in 0..2 {
            assert!(hub.refusal(write_file()).await.is_some());
            let other = hub.check_as(Some(OTHER_SESSION), write_file()).await;
            assert!(other.expect("the check answers").denial.is_some());
        }
        assert_eq!(hub.endings(), []);

        assert!(hub.refusal(write_file()).await.is_some());
        assert_eq!(hub.endings(), [ending("step-native-tool-block", 3)]);
    });
}

/// :269-272: an interactive run outlives the refusals of both checks, which are still counted.
#[test]
fn interactive_run_is_not_ended() {
    with_hub(async |mut hub| {
        let steps = json!([{"name": "polish", "blocked_tools": ["Write"]}]);
        hub.on_step("polish", json!({}), steps).await;
        hub.add_run(None).await;
        hub.change(
            r#"UPDATE agent_runs SET resume_metadata_json = '{"execution_mode": "interactive"}'"#,
        )
        .await;
        hub.session_variables = object(json!({"_agent_blocked_tools": ["Write"]}));
        for _ in 0..3 {
            assert!(hub.refusal(write_file()).await.is_some());
            assert!(hub.agent_refusal(write_file()).await.is_some());
        }
        assert_eq!(hub.endings(), []);

        hub.change("UPDATE agent_runs SET resume_metadata_json = '{}'")
            .await;
        assert!(hub.refusal(write_file()).await.is_some());
        assert!(hub.agent_refusal(write_file()).await.is_some());
        assert_eq!(
            hub.endings(),
            ["step-native-tool-block", "agent-native-tool-block"].map(|rule| ending(rule, 4))
        );
    });
}

/// idle_declaration.py:50-104: a native variable write without a live role is an operator's, unless
/// the session holds a seat. A stored snapshot that does not validate still counts as one, and a
/// run that ended does not. A seat with its role writes what its definition grants.
#[test]
fn native_variable_write_is_judged_on_the_stored_seat() {
    with_hub(async |mut hub| {
        let write = |name: &str, scope: &str, target: &str| {
            let input = json!({"name": name, "value": 1, "scope": scope, "session_id": target});
            ("mcp__gobby__set_variable", input)
        };
        let hue = || write("hue", "session", "#1");
        let seatless = "The calling seat has no protected active agent definition.";
        let refused = |refusal: Option<String>, reason: &str| {
            assert!(
                refusal.as_deref().is_some_and(|text| text.contains(reason)),
                "{refusal:?}"
            );
        };
        // The seeded instance is enabled, and its snapshot does not validate.
        refused(hub.agent_refusal(hue()).await, seatless);
        hub.change("UPDATE agent_step_instances SET enabled = false")
            .await;
        assert_eq!(hub.agent_refusal(hue()).await, None);
        hub.add_run(None).await;
        refused(hub.agent_refusal(hue()).await, seatless);
        for status in ["queued", "pending"] {
            hub.change(&format!("UPDATE agent_runs SET status = '{status}'"))
                .await;
            refused(hub.agent_refusal(hue()).await, seatless);
        }
        hub.change("UPDATE agent_runs SET status = 'success'").await;
        assert_eq!(hub.agent_refusal(hue()).await, None);

        hub.session_variables = object(json!({
            "_agent_type": ROLE,
            "_agent_blocked_tools": [],
            "_agent_blocked_mcp_tools": [],
        }));
        hub.change(&format!(
            "INSERT INTO session_variables (session_id, variables)
             VALUES ('{SESSION}', '{{\"_agent_type\": \"{ROLE}\"}}')"
        ))
        .await;
        hub.definitions.set(Ok(Some(&[])));
        refused(
            hub.agent_refusal(hue()).await,
            "does not grant write_session_variables.",
        );
        hub.definitions.set(Ok(Some(&["write_session_variables"])));
        assert_eq!(hub.agent_refusal(hue()).await, None);

        hub.definitions.set(Ok(Some(&["write_own_step_phase"])));
        assert_eq!(hub.agent_refusal(write("phase", "step", "#1")).await, None);
        refused(
            hub.agent_refusal(write("phase", "step", "#2")).await,
            "may write only its own step variable",
        );
    });
}

/// A read that fails is an error, so the caller refuses the call.
#[test]
fn unreadable_definition_is_a_typed_error() {
    with_hub(async |mut hub| {
        hub.session_variables = object(json!({"_agent_type": ROLE}));
        let mut answers = Vec::new();
        for error in [HelperError::UnavailableReader, HelperError::Deadline] {
            hub.definitions.set(Err(error));
            answers.push(hub.agent_as(Some(SESSION), write_file()).await);
        }
        assert_eq!(
            answers,
            [
                Err(DriverError::SeamUnavailable),
                Err(DriverError::DeadlineExceeded)
            ]
        );
    });
}
