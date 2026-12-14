//! Test-owned seam for rule tags and agent rule selection (pair 4A), bound to the native
//! engine. Rows carry the `rule_definitions.tags` column apart from `definition_json`; an
//! agent arrives as an inert pin with its selector data and explicit rule names. Each
//! binding point names what the engine cannot carry yet and drops it.

use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard};

use gobby_core::hook_ledger::EpochScope;
use gobby_templates::{AgentDefinitionPin, AgentRuleSelectorData};
use gobby_workflows::condition::{Args, HelperError, HelperFuture};
use gobby_workflows::definitions::{
    DefinitionsUnavailable, LoadedRule, RuleDefinitionSource, RuleTriggerEvent, StoredRule,
};
use gobby_workflows::engine::compiled::{
    CompiledRule, CompiledRuleSource, CompiledRules, FunctionNames, RevisionVector, rule_functions,
};
use gobby_workflows::engine::pass::{HelperContext, HelperHost, PassDriver, PassInput};
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::matching::selectors::Selection;
use gobby_workflows::seams::memory::ScriptedCheckout;
use gobby_workflows::seams::{CheckoutReads, LocalCheckout};
use gobby_workflows::templates::Templates;
use serde_json::{Map, Value, json};
use uuid::Uuid;

/// A resolved agent: its inert pin, its normalized selector data and its explicit rule names.
pub type ResolvedAgent<'a> = (
    &'a AgentDefinitionPin,
    &'a AgentRuleSelectorData,
    &'a [&'a str],
);

/// A global note row whose stored `rule_definitions.source` column is `source`.
pub fn sourced_note(
    id: u128,
    name: &str,
    priority: i32,
    mandatory: bool,
    tags: Option<&[&str]>,
    source: &str,
) -> StoredRule {
    StoredRule {
        source: source.to_owned(),
        ..note(id, name, priority, None, mandatory, tags)
    }
}

/// The source a stored row read from the hub; `None` when the row carries no source.
pub fn stored_source(row: &StoredRule) -> Option<String> {
    Some(row.source.clone())
}

/// An observational turn-end note row. `tags` is the stored `rule_definitions.tags` column:
/// `None` is an absent column value.
pub fn note(
    id: u128,
    name: &str,
    priority: i32,
    project_id: Option<Uuid>,
    mandatory: bool,
    tags: Option<&[&str]>,
) -> StoredRule {
    StoredRule {
        id: Uuid::from_u128(id),
        project_id,
        name: name.to_owned(),
        priority,
        definition: Some(json!({
            "event": "turn_end",
            "mandatory": mandatory,
            "effects": [{"type": "set_variable", "variable": format!("note_{id}"), "value": true}],
        })),
        tags: tags
            .unwrap_or_default()
            .iter()
            .map(|&tag| tag.to_owned())
            .collect(),
        source: "installed".to_owned(),
    }
}

/// The tags a stored row read from the hub.
pub fn stored_tags(row: &StoredRule) -> Vec<String> {
    row.tags.clone()
}

/// The tags a cached, validated row kept.
pub fn loaded_tags(rule: &LoadedRule) -> Vec<String> {
    rule.tags.clone()
}

/// The tags a compiled row kept.
pub fn compiled_tags(rule: &CompiledRule) -> Vec<String> {
    rule.tags.clone()
}

/// In-memory rule rows behind a settable revision vector, counting row loads.
pub struct Rows(Mutex<RowsState>);

struct RowsState {
    revision: RevisionVector,
    rows: Vec<StoredRule>,
    loads: usize,
}

impl Rows {
    pub fn new(rows: Vec<StoredRule>) -> Self {
        Self(Mutex::new(RowsState {
            revision: RevisionVector {
                rules: 1,
                agents: 2,
                step_workflows: 3,
            },
            rows,
            loads: 0,
        }))
    }

    pub fn set_revision(&self, revision: RevisionVector) {
        self.state().revision = revision;
    }

    pub fn loads(&self) -> usize {
        self.state().loads
    }

    fn state(&self) -> MutexGuard<'_, RowsState> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn visible(&self, triggers: &[RuleTriggerEvent], project_id: Option<Uuid>) -> Vec<StoredRule> {
        let mut state = self.state();
        state.loads += 1;
        let mut rows: Vec<StoredRule> = state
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
        rows
    }
}

impl CompiledRuleSource for Rows {
    fn revisions(
        &self,
    ) -> impl Future<Output = Result<RevisionVector, DefinitionsUnavailable>> + Send {
        std::future::ready(Ok(self.state().revision))
    }

    fn load(
        &self,
        triggers: &[RuleTriggerEvent],
        project_id: Option<Uuid>,
    ) -> impl Future<Output = Result<Vec<StoredRule>, DefinitionsUnavailable>> + Send {
        std::future::ready(Ok(self.visible(triggers, project_id)))
    }
}

impl RuleDefinitionSource for Rows {
    fn revision(&self) -> impl Future<Output = Result<i64, DefinitionsUnavailable>> + Send {
        std::future::ready(Ok(self.state().revision.rules))
    }

    fn load(
        &self,
        triggers: &[RuleTriggerEvent],
        project_id: Option<Uuid>,
    ) -> impl Future<Output = Result<Vec<StoredRule>, DefinitionsUnavailable>> + Send {
        std::future::ready(Ok(self.visible(triggers, project_id)))
    }
}

/// The engine's compiler with the ordinary rule vocabulary.
pub fn compiler() -> CompiledRules {
    let functions: FunctionNames = Arc::new(rule_functions);
    CompiledRules::new(functions, Arc::new(Templates::new()))
}

/// The IDs of the notes one turn-end pass applies, in evaluation order. The project is the
/// caller's verified project; `agent_type` is the session's `_agent_type` variable.
pub async fn applied_notes(
    rows: &Rows,
    project_id: Option<Uuid>,
    agent_type: Option<&str>,
    agent: Option<ResolvedAgent<'_>>,
) -> Vec<Uuid> {
    // The engine reads the pin's name and the selection data; the revision and hash stay inert.
    let selection = agent.map(|(pin, selectors, explicit)| Selection {
        name: &pin.identity.name,
        explicit: explicit.to_vec(),
        include: selectors.include.iter().map(String::as_str).collect(),
        exclude: selectors.exclude.iter().map(String::as_str).collect(),
    });
    let mut variables = Map::new();
    if let Some(agent_type) = agent_type {
        variables.insert("_agent_type".into(), Value::from(agent_type));
    }
    let empty = Map::new();
    let tool_classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let local = LocalCheckout::default();
    let mut node = ScriptedCheckout::new(std::iter::empty());
    let mut reads = CheckoutReads::new(EpochScope::Local, "", &local, &mut node);
    let input = PassInput {
        triggers: &[RuleTriggerEvent::TurnEnd],
        event_type: RuleTriggerEvent::TurnEnd.as_str(),
        project_id,
        project_path: None,
        data: &empty,
        metadata: &empty,
        variables: &variables,
        is_spawned_agent: false,
        agent: selection.as_ref(),
        tool_classes: &tool_classes,
        host: &NoHelpers,
        path_host: None,
        can_rewrite_input: false,
    };
    PassDriver::new(compiler())
        .evaluate(rows, &input, &mut reads, None, None)
        .await
        .expect("an observational pass over valid notes")
        .matched
}

/// Notes call no helper; any call fails.
struct NoHelpers;

impl HelperHost for NoHelpers {
    fn rule_now(&self) -> Result<chrono::DateTime<chrono::Utc>, HelperError> {
        Err(HelperError::UnavailableReader)
    }

    fn has_function(&self, _name: &str) -> bool {
        false
    }

    fn call<'a>(
        &'a self,
        _context: HelperContext<'a>,
        _name: &'a str,
        _args: Args,
    ) -> HelperFuture<'a> {
        Box::pin(async { Err(HelperError::Exception) })
    }
}
