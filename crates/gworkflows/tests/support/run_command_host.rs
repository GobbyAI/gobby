//! Test-owned fakes for the `run_command` ports: a scripted command runner, a scripted host with
//! a manual clock and stored background work, and a helper host lending the event's scope. The
//! real rule pass drives them.

use std::collections::VecDeque;
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use gobby_core::hook_ledger::EpochScope;
use gobby_core::route_family::BoxFut;
use gobby_workflows::condition::{Args, HelperError, HelperFuture};
use gobby_workflows::definitions::{
    DefinitionsUnavailable, RuleDefinitionBody, RuleTriggerEvent, StoredRule,
};
use gobby_workflows::engine::compiled::{
    CompiledRuleSource, CompiledRules, FunctionNames, RevisionVector, rule_functions,
};
use gobby_workflows::engine::external_commands::{
    BackgroundCommands, CommandRequest, CommandResult, CommandRunner, CommandRunnerError,
    MaterializeFailed, MaterializedScripts, RunCommandAudit, RunCommandHost, RunCommandScope,
    SpawnRefused,
};
use gobby_workflows::engine::pass::{
    HelperContext, HelperHost, PassDriver, PassInput, PassOutcome,
};
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::normalize::normalize_tool_fields;
use gobby_workflows::seams::memory::ScriptedCheckout;
use gobby_workflows::seams::{CheckoutReads, LocalCheckout};
use gobby_workflows::templates::Templates;
use serde_json::{Map, Value, json};
use uuid::Uuid;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Records every request and answers from a script; an empty script answers a silent success.
#[derive(Default)]
pub struct ScriptedRunner {
    requests: Mutex<Vec<CommandRequest>>,
    replies: Mutex<VecDeque<Result<CommandResult, CommandRunnerError>>>,
}

impl ScriptedRunner {
    pub fn reply(&self, reply: Result<CommandResult, CommandRunnerError>) {
        lock(&self.replies).push_back(reply);
    }

    pub fn requests(&self) -> Vec<CommandRequest> {
        lock(&self.requests).clone()
    }
}

impl CommandRunner for ScriptedRunner {
    fn run<'a>(
        &'a self,
        request: CommandRequest,
    ) -> BoxFut<'a, Result<CommandResult, CommandRunnerError>> {
        lock(&self.requests).push(request);
        let reply = lock(&self.replies)
            .pop_front()
            .unwrap_or_else(|| Ok(exited(0, b"")));
        Box::pin(async move { reply })
    }
}

/// A child that exited with `code` after writing `stdout`.
pub fn exited(code: i32, stdout: &[u8]) -> CommandResult {
    CommandResult {
        exit_status: Some(code),
        stdout: stdout.to_vec(),
        stdout_bytes: stdout.len(),
        stderr_bytes: 0,
    }
}

/// One scripted `materialize` answer.
pub enum Materialize {
    /// Answers after advancing the host clock by `advance`.
    Ready {
        result: Result<MaterializedScripts, MaterializeFailed>,
        advance: Duration,
    },
    /// Never answers.
    Hang,
}

/// The scripted host: a manual monotonic clock, recorded audits, deliveries and materialize
/// calls, and spawned background work kept for the test to drive.
pub struct ScriptedHost {
    clock: Mutex<Instant>,
    pub runner: Arc<ScriptedRunner>,
    materialize: Mutex<VecDeque<Materialize>>,
    materialize_calls: Mutex<Vec<(String, Option<Uuid>)>>,
    audits: Mutex<Vec<RunCommandAudit>>,
    deliveries: Mutex<Vec<(Uuid, String)>>,
    spawned: Mutex<Vec<BoxFut<'static, ()>>>,
    refuse_spawn: AtomicBool,
}

impl ScriptedHost {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            clock: Mutex::new(Instant::now()),
            runner: Arc::new(ScriptedRunner::default()),
            materialize: Mutex::new(VecDeque::new()),
            materialize_calls: Mutex::new(Vec::new()),
            audits: Mutex::new(Vec::new()),
            deliveries: Mutex::new(Vec::new()),
            spawned: Mutex::new(Vec::new()),
            refuse_spawn: AtomicBool::new(false),
        })
    }

    pub fn advance(&self, by: Duration) {
        *lock(&self.clock) += by;
    }

    pub fn script_materialize(&self, answer: Materialize) {
        lock(&self.materialize).push_back(answer);
    }

    pub fn materialize_calls(&self) -> Vec<(String, Option<Uuid>)> {
        lock(&self.materialize_calls).clone()
    }

    pub fn audits(&self) -> Vec<RunCommandAudit> {
        lock(&self.audits).clone()
    }

    pub fn deliveries(&self) -> Vec<(Uuid, String)> {
        lock(&self.deliveries).clone()
    }

    pub fn spawned(&self) -> usize {
        lock(&self.spawned).len()
    }

    /// Takes the oldest stored background work, to be driven by the test.
    pub fn take_spawned(&self) -> BoxFut<'static, ()> {
        let mut spawned = lock(&self.spawned);
        assert!(!spawned.is_empty(), "no background work was spawned");
        spawned.remove(0)
    }

    pub fn refuse_spawns(&self, refuse: bool) {
        self.refuse_spawn.store(refuse, Ordering::SeqCst);
    }
}

impl RunCommandHost for ScriptedHost {
    fn now(&self) -> Instant {
        *lock(&self.clock)
    }

    fn runner(&self) -> Arc<dyn CommandRunner> {
        self.runner.clone()
    }

    fn materialize<'a>(
        &'a self,
        skill: &'a str,
        project_id: Option<Uuid>,
    ) -> BoxFut<'a, Result<MaterializedScripts, MaterializeFailed>> {
        lock(&self.materialize_calls).push((skill.to_owned(), project_id));
        let answer = lock(&self.materialize)
            .pop_front()
            .expect("an unscripted materialize call");
        match answer {
            Materialize::Ready { result, advance } => {
                self.advance(advance);
                Box::pin(async move { result })
            }
            Materialize::Hang => Box::pin(std::future::pending()),
        }
    }

    fn audit(&self, record: RunCommandAudit) -> BoxFut<'_, ()> {
        lock(&self.audits).push(record);
        Box::pin(async {})
    }

    fn deliver(&self, platform_session_id: Uuid, context: String) -> BoxFut<'_, ()> {
        lock(&self.deliveries).push((platform_session_id, context));
        Box::pin(async {})
    }

    fn spawn(&self, work: BoxFut<'static, ()>) -> Result<(), SpawnRefused> {
        if self.refuse_spawn.load(Ordering::SeqCst) {
            return Err(SpawnRefused);
        }
        lock(&self.spawned).push(work);
        Ok(())
    }
}

/// The caller's helper host: binds no helper and lends the event's `run_command` scope.
struct ScopeHost(Option<RunCommandScope>);

impl HelperHost for ScopeHost {
    fn has_function(&self, _name: &str) -> bool {
        false
    }

    fn rule_now(&self) -> Result<chrono::DateTime<chrono::Utc>, HelperError> {
        Err(HelperError::UnavailableReader)
    }

    fn call<'a>(
        &'a self,
        _context: HelperContext<'a>,
        _name: &'a str,
        _args: Args,
    ) -> HelperFuture<'a> {
        Box::pin(async { Err(HelperError::Exception) })
    }

    fn run_commands(&self) -> Option<&RunCommandScope> {
        self.0.as_ref()
    }
}

/// The rows as a compiled-rule source at a fixed revision.
struct Rows(Vec<StoredRule>);

impl CompiledRuleSource for Rows {
    fn revisions(
        &self,
    ) -> impl Future<Output = Result<RevisionVector, DefinitionsUnavailable>> + Send {
        std::future::ready(Ok(RevisionVector {
            rules: 1,
            agents: 1,
            step_workflows: 1,
        }))
    }

    fn load(
        &self,
        triggers: &[RuleTriggerEvent],
        _project_id: Option<Uuid>,
    ) -> impl Future<Output = Result<Vec<StoredRule>, DefinitionsUnavailable>> + Send {
        let rows = self
            .0
            .iter()
            .filter(|row| {
                row.definition
                    .as_ref()
                    .and_then(|definition| definition["event"].as_str())
                    .and_then(RuleTriggerEvent::from_wire)
                    .is_some_and(|event| triggers.contains(&event))
            })
            .cloned()
            .collect();
        std::future::ready(Ok(rows))
    }
}

/// A mandatory rule row, so selection needs no agent definition.
pub fn row(id: u128, name: &str, priority: i32, mut definition: Value) -> StoredRule {
    definition["mandatory"] = json!(true);
    RuleDefinitionBody::parse(&definition).unwrap_or_else(|error| panic!("{name}: {error}"));
    StoredRule {
        id: Uuid::from_u128(id),
        project_id: None,
        name: name.to_owned(),
        priority,
        definition: Some(definition),
        tags: Vec::new(),
        source: "installed".to_owned(),
    }
}

/// A rule on `event` whose only effect is `run_command` with `fields` merged in.
pub fn command_rule(id: u128, name: &str, event: &str, fields: Value) -> StoredRule {
    let mut effect = json!({"type": "run_command", "command": ["synthetic-scanner", "--scan"]});
    for (key, value) in fields.as_object().expect("object fields") {
        effect[key] = value.clone();
    }
    row(id, name, 10, json!({"event": event, "effects": [effect]}))
}

/// Where the delivery's checkout lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    Hub,
    Node,
}

/// One event through the real pass.
pub struct Event {
    pub trigger: RuleTriggerEvent,
    pub project_id: Option<Uuid>,
    pub project_path: Option<String>,
    pub data: Map<String, Value>,
    pub origin: Origin,
    /// Whether the provider runs a rewritten input, as the pass normalizes for it.
    pub can_rewrite_input: bool,
}

pub const PROJECT_ID: Uuid = Uuid::from_u128(0x0e11);
pub const CHECKOUT: &str = "/synthetic/verified/checkout";

impl Event {
    pub fn new(trigger: RuleTriggerEvent, data: Value) -> Self {
        Self {
            trigger,
            project_id: Some(PROJECT_ID),
            project_path: Some(CHECKOUT.to_owned()),
            data: data.as_object().expect("object data").clone(),
            origin: Origin::Hub,
            can_rewrite_input: false,
        }
    }
}

/// The scope one event lends: the shared host and background registry, the event session and
/// its verified platform session.
pub fn scope(
    host: &Arc<ScriptedHost>,
    background: &Arc<BackgroundCommands>,
    session_id: &str,
    platform_session_id: Option<Uuid>,
    blocking_deadline: Option<Instant>,
) -> RunCommandScope {
    RunCommandScope {
        host: host.clone(),
        background: background.clone(),
        session_id: session_id.to_owned(),
        platform_session_id,
        blocking_deadline,
        checkout: None,
    }
}

/// Runs the rows over `event` with `scope` bound through the helper host.
pub async fn evaluate(
    rows: &[StoredRule],
    event: &Event,
    scope: Option<RunCommandScope>,
) -> PassOutcome {
    let functions: FunctionNames = Arc::new(rule_functions);
    let driver = PassDriver::new(CompiledRules::new(functions, Arc::new(Templates::new())));
    let source = Rows(rows.to_vec());
    let host = ScopeHost(scope);
    let tool_classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let local = LocalCheckout::default();
    let mut node = ScriptedCheckout::new(std::iter::empty());
    let epoch = match event.origin {
        Origin::Hub => EpochScope::Local,
        Origin::Node => EpochScope::Remote(Uuid::from_u128(0x40de)),
    };
    let mut reads = CheckoutReads::new(epoch, "", &local, &mut node);
    let metadata = Map::new();
    let variables = Map::new();
    let input = PassInput {
        triggers: std::slice::from_ref(&event.trigger),
        event_type: event.trigger.as_str(),
        project_id: event.project_id,
        project_path: event.project_path.as_deref(),
        data: &event.data,
        metadata: &metadata,
        variables: &variables,
        is_spawned_agent: false,
        agent: None,
        tool_classes: &tool_classes,
        host: &host,
        path_host: None,
        can_rewrite_input: event.can_rewrite_input,
    };
    driver
        .evaluate(&source, &input, &mut reads, None, None)
        .await
        .expect("the pass runs")
}

/// `data` through the normalizer of a hub delivery, as a provider that does or does not run a
/// rewritten input.
pub fn normalized(data: &Map<String, Value>, can_rewrite_input: bool) -> Map<String, Value> {
    let local = LocalCheckout::default();
    let mut node = ScriptedCheckout::new(std::iter::empty());
    let mut reads = CheckoutReads::new(EpochScope::Local, "", &local, &mut node);
    let mut data = data.clone();
    normalize_tool_fields(&mut reads, &mut data, can_rewrite_input)
        .expect("fixture data normalizes");
    data
}

/// A materialized skill whose scripts root is `scripts_dir`.
pub fn materialized(scripts_dir: PathBuf, environment: &[(&str, &str)]) -> MaterializedScripts {
    MaterializedScripts {
        scripts_dir,
        environment: environment
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect(),
    }
}
