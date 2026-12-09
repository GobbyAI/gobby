//! Test-owned seam for the rule pass. The red baseline intentionally does no work.

use gobby_workflows::condition::HelperError;
use gobby_workflows::definitions::{
    DefinitionsUnavailable, RuleDefinitionBody, RuleTriggerEvent, StoredRule,
};
use gobby_workflows::event::HookResponse;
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
    NoRulePass
}

struct NoRulePass;

impl RulePass for NoRulePass {
    async fn load(
        &mut self,
        _repo: &mut Repository,
        _input: &PassInput,
    ) -> Result<LoadReport, PassError> {
        Ok(LoadReport {
            revision: None,
            loaded: Vec::new(),
            compiled: CompileCounts::default(),
            invalid: 0,
            diagnostics: Vec::new(),
        })
    }

    async fn evaluate(
        &mut self,
        _repo: &mut Repository,
        _input: &PassInput,
    ) -> Result<PassResult, PassError> {
        Ok(PassResult {
            outcome: Outcome::ZeroMatch,
            response: HookResponse::default(),
            matched: Vec::new(),
            eager_changes: Map::new(),
            audit_order: Vec::new(),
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
    }
}

pub fn block(reason: &str) -> Value {
    json!({"event": "before_tool", "effects": [{"type": "block", "reason": reason}]})
}

pub fn ids(values: &[u128]) -> Vec<Uuid> {
    values.iter().copied().map(Uuid::from_u128).collect()
}
