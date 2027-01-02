//! Test-owned seam for the rule pass, bound to the native engine.

use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard};

use gobby_core::hook_ledger::EpochScope;
use gobby_workflows::condition::value::Value as ConditionValue;
use gobby_workflows::condition::{Args, HelperError, HelperFuture};
pub use gobby_workflows::definitions::ToolScope;
use gobby_workflows::definitions::{
    DefinitionsUnavailable, RuleDefinitionBody, RuleTriggerEvent, StoredRule,
};
use gobby_workflows::engine::PassError as EnginePassError;
use gobby_workflows::engine::compiled::{
    CompiledRuleSource, CompiledRules, FunctionNames, RevisionVector, rule_functions,
};
pub use gobby_workflows::engine::pass::{BlockGate, DeferredProxyHook};
use gobby_workflows::engine::pass::{
    HelperContext, HelperHost, Outcome as EngineOutcome, PassDriver, PassInput as EnginePassInput,
};
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::event::HookResponse;
use gobby_workflows::seams::memory::ScriptedCheckout;
use gobby_workflows::seams::{CheckoutReads, LocalCheckout};
use gobby_workflows::templates::Templates;
use serde_json::{Map, Value, json};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Revisions {
    pub rules: i64,
    pub agents: i64,
    pub step_workflows: i64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CompileCounts {
    pub rules: usize,
    pub conditions: usize,
    pub patterns: usize,
    pub templates: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadReport {
    pub revision: Option<Revisions>,
    pub loaded: Vec<Uuid>,
    pub compiled: CompileCounts,
    pub invalid: usize,
    pub diagnostics: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PassError {
    DefinitionsUnavailable,
    DeadlineExceeded,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PassProject {
    GlobalOnly,
    Resolved { project_id: Uuid, source: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadLog {
    pub revisions: usize,
    pub loads: Vec<(RuleTriggerEvent, Option<Uuid>)>,
}

pub struct Repository {
    pub revision: Result<Revisions, DefinitionsUnavailable>,
    pub rows: Vec<StoredRule>,
    pub reads: ReadLog,
}

impl Repository {
    pub fn new(rows: Vec<StoredRule>) -> Self {
        Self {
            revision: Ok(Revisions {
                rules: 1,
                agents: 2,
                step_workflows: 3,
            }),
            rows,
            reads: ReadLog {
                revisions: 0,
                loads: Vec::new(),
            },
        }
    }
}

#[derive(Debug, Clone)]
pub struct PassInput {
    pub event: RuleTriggerEvent,
    pub project: PassProject,
    pub data: Map<String, Value>,
    pub metadata: Map<String, Value>,
    pub variables: Map<String, Value>,
    pub is_spawned_agent: bool,
    pub tool_classes: Vec<String>,
    pub helper_error: Option<HelperError>,
}

impl Default for PassInput {
    fn default() -> Self {
        Self {
            event: RuleTriggerEvent::BeforeTool,
            project: PassProject::GlobalOnly,
            data: Map::new(),
            metadata: Map::new(),
            variables: Map::new(),
            is_spawned_agent: false,
            tool_classes: Vec::new(),
            helper_error: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    ZeroMatch,
    MatchedAllow,
    Mutating,
    Block,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PassResult {
    pub outcome: Outcome,
    pub response: HookResponse,
    pub matched: Vec<Uuid>,
    pub eager_changes: Map<String, Value>,
    pub audit_order: Vec<Uuid>,
    pub gates: Vec<BlockGate>,
    pub proxy_hooks: Vec<DeferredProxyHook>,
    pub tool_scope: Option<ToolScope>,
}

pub trait RulePass {
    async fn load(
        &mut self,
        repo: &mut Repository,
        input: &PassInput,
    ) -> Result<LoadReport, PassError>;
    async fn evaluate(
        &mut self,
        repo: &mut Repository,
        input: &PassInput,
    ) -> Result<PassResult, PassError>;
}

pub fn subject() -> impl RulePass {
    let functions: FunctionNames =
        Arc::new(|name: &str| rule_functions(name) || name == FIXTURE_READ);
    EngineRulePass {
        driver: PassDriver::new(CompiledRules::new(functions, Arc::new(Templates::new()))),
    }
}

const FIXTURE_READ: &str = "fixture_read";
const FIXTURE_READ_CURRENT: &str = "fixture_read_current";

struct EngineRulePass {
    driver: PassDriver,
}

/// The test repository as a compiled-rule source, filtered and ordered as the hub query is.
struct RepositorySource<'r>(Mutex<&'r mut Repository>);

impl<'r> RepositorySource<'r> {
    fn repo(&self) -> MutexGuard<'_, &'r mut Repository> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl CompiledRuleSource for RepositorySource<'_> {
    fn revisions(
        &self,
    ) -> impl Future<Output = Result<RevisionVector, DefinitionsUnavailable>> + Send {
        let mut repo = self.repo();
        repo.reads.revisions += 1;
        let revision = repo
            .revision
            .as_ref()
            .map(|revision| RevisionVector {
                rules: revision.rules,
                agents: revision.agents,
                step_workflows: revision.step_workflows,
            })
            .map_err(|_| DefinitionsUnavailable);
        std::future::ready(revision)
    }

    fn load(
        &self,
        triggers: &[RuleTriggerEvent],
        project_id: Option<Uuid>,
    ) -> impl Future<Output = Result<Vec<StoredRule>, DefinitionsUnavailable>> + Send {
        let mut repo = self.repo();
        repo.reads.loads.push((triggers[0], project_id));
        let mut rows: Vec<StoredRule> = repo
            .rows
            .iter()
            .filter(|row| row.project_id.is_none() || row.project_id == project_id)
            .filter(|row| {
                row.definition
                    .as_ref()
                    .and_then(|definition| definition["event"].as_str())
                    .and_then(RuleTriggerEvent::from_wire)
                    .is_some_and(|event| triggers.contains(&event))
            })
            .cloned()
            .collect();
        rows.sort_by(|a, b| (a.priority, &a.name).cmp(&(b.priority, &b.name)));
        std::future::ready(Ok(rows))
    }
}

/// The caller's helper host: `fixture_read()` fails as `helper_error` scripts.
struct FixtureHost(Option<HelperError>);

impl HelperHost for FixtureHost {
    fn rule_now(&self) -> Result<chrono::DateTime<chrono::Utc>, HelperError> {
        Err(HelperError::UnavailableReader)
    }

    fn has_function(&self, name: &str) -> bool {
        matches!(name, FIXTURE_READ | FIXTURE_READ_CURRENT)
    }

    fn call<'a>(
        &'a self,
        context: HelperContext<'a>,
        name: &'a str,
        args: Args,
    ) -> HelperFuture<'a> {
        if name == FIXTURE_READ_CURRENT {
            return Box::pin(async move {
                tokio::task::yield_now().await;
                let [ConditionValue::Str(key)] = args.positional.as_slice() else {
                    return Err(HelperError::Exception);
                };
                let value = context
                    .variables
                    .get(key.as_ref())
                    .ok_or(HelperError::Exception)?;
                ConditionValue::from_json(value).map_err(|_| HelperError::Exception)
            });
        }
        let result = match (name, self.0) {
            (FIXTURE_READ, Some(error)) => Err(error),
            (FIXTURE_READ, None) => Ok(ConditionValue::Bool(true)),
            _ => Err(HelperError::Exception),
        };
        Box::pin(async move { result })
    }
}

fn project_id(input: &PassInput) -> Option<Uuid> {
    match input.project {
        PassProject::GlobalOnly => None,
        PassProject::Resolved { project_id, .. } => Some(project_id),
    }
}

fn pass_error(error: EnginePassError) -> PassError {
    match error {
        EnginePassError::DefinitionsUnavailable => PassError::DefinitionsUnavailable,
        EnginePassError::DeadlineExceeded => PassError::DeadlineExceeded,
        EnginePassError::InputUnavailable => panic!("fixture tool input failed normalization"),
        EnginePassError::TemplateRefused(_) => panic!("fixture template was refused"),
    }
}

impl RulePass for EngineRulePass {
    async fn load(
        &mut self,
        repo: &mut Repository,
        input: &PassInput,
    ) -> Result<LoadReport, PassError> {
        let source = RepositorySource(Mutex::new(repo));
        let load = self
            .driver
            .load(
                &source,
                std::slice::from_ref(&input.event),
                project_id(input),
            )
            .await
            .map_err(pass_error)?;
        Ok(LoadReport {
            revision: Some(Revisions {
                rules: load.revision.rules,
                agents: load.revision.agents,
                step_workflows: load.revision.step_workflows,
            }),
            loaded: load.loaded(),
            compiled: CompileCounts {
                rules: load.compiled.rules,
                conditions: load.compiled.conditions,
                patterns: load.compiled.patterns,
                templates: load.compiled.templates,
            },
            invalid: load.invalid,
            diagnostics: load.diagnostics,
        })
    }

    async fn evaluate(
        &mut self,
        repo: &mut Repository,
        input: &PassInput,
    ) -> Result<PassResult, PassError> {
        let source = RepositorySource(Mutex::new(repo));
        let tool_classes = ToolClassPolicy::new(input.tool_classes.iter().map(String::as_str));
        let host = FixtureHost(input.helper_error);
        // A hub-local delivery: normalization reads the local checkout, never a node.
        let local = LocalCheckout::default();
        let mut node = ScriptedCheckout::new(std::iter::empty());
        let mut reads = CheckoutReads::new(EpochScope::Local, "", &local, &mut node);
        let pass_input = EnginePassInput {
            triggers: std::slice::from_ref(&input.event),
            event_type: input.event.as_str(),
            project_id: project_id(input),
            project_path: None,
            data: &input.data,
            metadata: &input.metadata,
            variables: &input.variables,
            is_spawned_agent: input.is_spawned_agent,
            agent: None,
            tool_classes: &tool_classes,
            host: &host,
            path_host: None,
            can_rewrite_input: false,
        };
        let result = self
            .driver
            .evaluate(&source, &pass_input, &mut reads, None, None)
            .await
            .map_err(pass_error)?;
        Ok(PassResult {
            outcome: match result.outcome {
                EngineOutcome::ZeroMatch => Outcome::ZeroMatch,
                EngineOutcome::MatchedAllow => Outcome::MatchedAllow,
                EngineOutcome::Mutating => Outcome::Mutating,
                EngineOutcome::Block => Outcome::Block,
            },
            response: result.response,
            matched: result.matched,
            eager_changes: result.eager_changes,
            audit_order: result.audit_order,
            gates: result.gates,
            proxy_hooks: result.proxy_hooks,
            tool_scope: result.tool_scope,
        })
    }
}

pub fn row(
    id: u128,
    name: &str,
    priority: i32,
    project_id: Option<Uuid>,
    mut definition: Value,
) -> StoredRule {
    definition["mandatory"] = json!(true);
    RuleDefinitionBody::parse(&definition).unwrap_or_else(|error| panic!("{name}: {error}"));
    StoredRule {
        id: Uuid::from_u128(id),
        project_id,
        name: name.to_owned(),
        priority,
        definition: Some(definition),
        tags: Vec::new(),
        source: "installed".to_owned(),
    }
}

pub fn block(reason: &str) -> Value {
    json!({"event": "before_tool", "effects": [{"type": "block", "reason": reason}]})
}

pub fn ids(values: &[u128]) -> Vec<Uuid> {
    values.iter().copied().map(Uuid::from_u128).collect()
}
