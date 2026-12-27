//! Native compiled-rule load (DR7). One indexed read of the definition revision vector, then
//! RULE-1A's row load and body parse; conditions, templates and stored patterns are compiled
//! once per cache fill and published only for the revision vector read before the rows.
//!
//! A row whose stored pattern is refused (both engines reject it, or it carries the verbose
//! flag) is reported once per revision and counted on every load. Ruling 61e05fcd: when the
//! row carries a block effect it stays in force, failing closed inside its declared
//! applicability, so an unresolved pattern never grants authority; a refused row with no
//! block effect is skipped.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard};

use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::Pool;
use serde::Serialize;
use serde_json::Value;
use uuid::Uuid;

use crate::condition::{Condition, ConditionError, FunctionSet, Vocabulary, helpers};
use crate::definitions::{
    DefinitionsUnavailable, EffectType, RuleDefinitionBody, RuleDefinitionSource, RuleEffect,
    RuleRepository, RuleTriggerEvent, StoredRule, decode_tags,
};
use crate::matching::patterns::{self, CompiledPattern};
use crate::templates::{TemplateMode, Templates};

use super::PassError;

/// The three definition domains a pass depends on, read together.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RevisionVector {
    pub rules: i64,
    pub agents: i64,
    pub step_workflows: i64,
}

/// Where compiled rules come from: the revision vector, then the rows for one cache key.
pub trait CompiledRuleSource: Send + Sync {
    fn revisions(
        &self,
    ) -> impl Future<Output = Result<RevisionVector, DefinitionsUnavailable>> + Send;

    fn load(
        &self,
        triggers: &[RuleTriggerEvent],
        project_id: Option<Uuid>,
    ) -> impl Future<Output = Result<Vec<StoredRule>, DefinitionsUnavailable>> + Send;
}

/// A domain with no row reads as 0, as RULE-1A's scalar `revision` does.
const REVISIONS_SQL: &str = "SELECT \
    coalesce(max(revision) FILTER (WHERE domain = 'rules'), 0), \
    coalesce(max(revision) FILTER (WHERE domain = 'agents'), 0), \
    coalesce(max(revision) FILTER (WHERE domain = 'agent_step_workflows'), 0) \
    FROM definition_revisions \
    WHERE domain IN ('rules', 'agents', 'agent_step_workflows')";

/// The hub-backed source: the revision vector query plus RULE-1A's repository load, both over
/// the repository's one pool.
pub struct HubRuleSource {
    rows: RuleRepository,
}

impl HubRuleSource {
    pub fn new(pool: Arc<Pool>) -> Self {
        Self {
            rows: RuleRepository::new(pool),
        }
    }
}

impl CompiledRuleSource for HubRuleSource {
    async fn revisions(&self) -> Result<RevisionVector, DefinitionsUnavailable> {
        let client = self
            .rows
            .pool()
            .get()
            .await
            .map_err(|_| DefinitionsUnavailable)?;
        let row = client
            .query_one(REVISIONS_SQL, &[])
            .await
            .map_err(|_| DefinitionsUnavailable)?;
        Ok(RevisionVector {
            rules: row.try_get(0).map_err(|_| DefinitionsUnavailable)?,
            agents: row.try_get(1).map_err(|_| DefinitionsUnavailable)?,
            step_workflows: row.try_get(2).map_err(|_| DefinitionsUnavailable)?,
        })
    }

    async fn load(
        &self,
        triggers: &[RuleTriggerEvent],
        project_id: Option<Uuid>,
    ) -> Result<Vec<StoredRule>, DefinitionsUnavailable> {
        self.rows.load(triggers, project_id).await
    }
}

/// The condition helpers a stored rule may name: the closed RULE-1H inventory, which holds
/// `is_operator_tool` and `assistant_response_matches_any`.
pub fn rule_functions(name: &str) -> bool {
    helpers::is_helper(name)
}

/// The functions a closure-event rule may call: exactly the keys of Python's closure-policy
/// helper contract (`build_closure_condition_helpers` in `src/gobby/tasks/closure_policy.py`),
/// builtins included. Declared for validation only; closure evaluation stays fail-closed until a
/// native implementation exists.
pub fn closure_functions(name: &str) -> bool {
    matches!(
        name,
        "latest_attestation"
            | "any"
            | "all"
            | "len"
            | "str"
            | "int"
            | "bool"
            | "paths_match"
            | "holds_capability"
            | "timestamp"
    )
}

/// The vocabulary for a rule's conditions, chosen by its trigger event as Python's
/// `_condition_functions` routes it: closure events admit exactly the closure-policy contract,
/// every other event the rule helpers beside the core builtins.
pub fn condition_functions(event: RuleTriggerEvent) -> FunctionSet {
    if event.is_closure() {
        FunctionSet::exact(closure_functions)
    } else {
        FunctionSet::with_builtins(rule_functions)
    }
}

/// A condition as compiled at load. A source the compiler refuses stays on the rule and
/// evaluates as an error, so a block effect still fails closed as Python's lazy evaluation does.
pub type CompiledCondition = Result<Condition, ConditionError>;

/// A stored command selector pattern.
#[derive(Debug)]
pub enum PatternSlot {
    Absent,
    Ready(Box<CompiledPattern>),
    /// Refused at load: the selector cannot be resolved, so it fails closed and selects.
    Refused,
}

#[derive(Debug)]
pub struct CompiledEffect {
    pub effect: RuleEffect,
    pub when: Option<CompiledCondition>,
    pub command_pattern: PatternSlot,
    pub command_not_pattern: PatternSlot,
}

#[derive(Debug)]
pub struct CompiledRule {
    pub id: Uuid,
    pub project_id: Option<Uuid>,
    pub name: String,
    pub priority: i32,
    pub body: RuleDefinitionBody,
    /// The stored definition JSON an agent's selectors read (`group`, `category`,
    /// `agent_scope`, `mandatory`).
    pub definition: Value,
    /// The row's stored tags.
    pub tags: Vec<String>,
    /// The row's stored source, which `source:` selectors read.
    pub source: String,
    pub when: Option<CompiledCondition>,
    pub effects: Vec<CompiledEffect>,
    /// Why load refused this row; it then keeps only its block effects, which fail closed.
    pub refused: Option<String>,
}

impl CompiledRule {
    /// Trusted installed rules may write runtime-managed variables (reserved_variables.py).
    pub(super) fn is_internal(&self) -> bool {
        self.source == "installed"
            && self.project_id.is_none()
            && self.tags.iter().any(|tag| tag == "gobby")
            && !self.tags.iter().any(|tag| tag == "user")
    }
}

/// Successful compiles of one cache fill; zero on a hit.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CompileCounts {
    pub rules: usize,
    pub conditions: usize,
    pub patterns: usize,
    pub templates: usize,
}

#[derive(Debug, Clone)]
pub struct CompiledLoad {
    pub revision: RevisionVector,
    /// Loaded rules in row order, refused block rows included.
    pub rules: Arc<[CompiledRule]>,
    pub compiled: CompileCounts,
    /// Rows refused for this key and revision, reported on every load.
    pub invalid: usize,
    /// One line per refused row, emitted once per row and revision.
    pub diagnostics: Vec<String>,
}

impl CompiledLoad {
    /// IDs of the rows that compiled.
    pub fn loaded(&self) -> Vec<Uuid> {
        self.rules
            .iter()
            .filter(|rule| rule.refused.is_none())
            .map(|rule| rule.id)
            .collect()
    }
}

/// Keyed by the whole trigger list, as Python keys its rule cache (core.py:504).
type CacheKey = (Vec<RuleTriggerEvent>, Option<Uuid>);

struct Entry {
    rules: Arc<[CompiledRule]>,
    invalid: usize,
}

#[derive(Default)]
struct State {
    entries: HashMap<CacheKey, Entry>,
    revision: Option<RevisionVector>,
    warned: HashSet<Uuid>,
}

/// Function names a condition may call: the closed helper inventory plus host helpers.
pub type FunctionNames = Arc<dyn Vocabulary + Send + Sync>;

pub struct CompiledRules {
    functions: FunctionNames,
    templates: Arc<Templates>,
    state: Mutex<State>,
}

/// A diagnostic class safe to publish without the rule body or compiler error text.
#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum CensusRefusal {
    BothEngine,
    VerboseFlag,
    Condition,
    Template,
    Other,
}

/// The public metadata and compile outcome for one enabled stored rule.
#[derive(Serialize)]
pub struct CensusRow {
    id: Uuid,
    name: String,
    scope: String,
    /// The trigger event, or `None` when the stored definition names no known one.
    event: Option<&'static str>,
    revision: i64,
    status: &'static str,
    pub refusal_class: Option<CensusRefusal>,
    still_blocks: Option<bool>,
}

/// Compile all enabled, non-deleted rules from a single read-only hub snapshot.
/// The isolated compiler has no access to the daemon's caches or effect handlers.
pub fn census_stored_rules(database_url: &str) -> Result<Vec<CensusRow>, DefinitionsUnavailable> {
    // An authentication failure must stay bound to the caller's URL, without a grant refresh.
    let mut connection =
        connect_readwrite_without_grant(database_url).map_err(|_| DefinitionsUnavailable)?;
    let mut snapshot = connection
        .build_transaction()
        .read_only(true)
        .start()
        .map_err(|_| DefinitionsUnavailable)?;
    // One statement binds the rules revision and rows to the same PostgreSQL snapshot.
    let rows = snapshot
        .query(
            "SELECT id, project_id, name, coalesce(priority, 100), definition_json::text,
                    tags::text, source,
                    (SELECT coalesce(max(revision), 0) FROM definition_revisions
                     WHERE domain = 'rules')
             FROM rule_definitions
             WHERE enabled AND deleted_at IS NULL
             ORDER BY id",
            &[],
        )
        .map_err(|_| DefinitionsUnavailable)?;
    snapshot.commit().map_err(|_| DefinitionsUnavailable)?;

    let templates = Arc::new(Templates::new());
    rows.into_iter()
        .map(|row| {
            let text: String = row.try_get(4).map_err(|_| DefinitionsUnavailable)?;
            let stored = StoredRule {
                id: row.try_get(0).map_err(|_| DefinitionsUnavailable)?,
                project_id: row.try_get(1).map_err(|_| DefinitionsUnavailable)?,
                name: row.try_get(2).map_err(|_| DefinitionsUnavailable)?,
                priority: row.try_get(3).map_err(|_| DefinitionsUnavailable)?,
                definition: serde_json::from_str(&text).ok(),
                tags: decode_tags(row.try_get(5).map_err(|_| DefinitionsUnavailable)?),
                source: row.try_get(6).map_err(|_| DefinitionsUnavailable)?,
            };
            let event = stored
                .definition
                .as_ref()
                .and_then(|definition| definition.get("event")?.as_str())
                .and_then(RuleTriggerEvent::from_wire);
            // A row without a known event is refused before any condition is read.
            let functions = event.map_or(
                FunctionSet::with_builtins(rule_functions),
                condition_functions,
            );
            let compiler = CompiledRules::new(Arc::new(functions), Arc::clone(&templates));
            let (refusal_class, still_blocks) = match compiler.compile_row(&stored) {
                Ok((rule, _, diagnostic)) => (
                    diagnostic,
                    diagnostic.map(|_| {
                        rule.effects
                            .iter()
                            .any(|effect| effect.effect.effect_type == EffectType::Block)
                    }),
                ),
                Err(refusal) => (Some(refusal.class), Some(refusal.rule.is_some())),
            };
            Ok(CensusRow {
                id: stored.id,
                name: stored.name,
                scope: stored
                    .project_id
                    .map_or_else(|| "global".into(), |id| id.to_string()),
                event: event.map(RuleTriggerEvent::as_str),
                revision: row.try_get(7).map_err(|_| DefinitionsUnavailable)?,
                status: if refusal_class.is_some() {
                    "refused"
                } else {
                    "compiled"
                },
                refusal_class,
                still_blocks,
            })
        })
        .collect()
}

impl CompiledRules {
    pub fn new(functions: FunctionNames, templates: Arc<Templates>) -> Self {
        Self {
            functions,
            templates,
            state: Mutex::new(State::default()),
        }
    }

    pub fn templates(&self) -> &Templates {
        &self.templates
    }

    pub(super) fn shared_templates(&self) -> Arc<Templates> {
        Arc::clone(&self.templates)
    }

    /// Compile one condition source with this cache's function names.
    pub fn compile_condition(&self, source: &str) -> CompiledCondition {
        Condition::prepare(source, &*self.functions)
    }

    /// The compiled rules for `triggers` and `project_id`: one load over the union of the
    /// triggers' rules (rule_selection.py:28-64). The revision vector is read first on every
    /// call; rows are read only when this key has no entry for that vector.
    pub async fn load<S: CompiledRuleSource>(
        &self,
        source: &S,
        triggers: &[RuleTriggerEvent],
        project_id: Option<Uuid>,
    ) -> Result<CompiledLoad, PassError> {
        let Ok(revision) = source.revisions().await else {
            // A stale cache is never reused after a failed read.
            *lock(&self.state) = State::default();
            return Err(PassError::DefinitionsUnavailable);
        };
        let key: CacheKey = (triggers.to_vec(), project_id);
        {
            let mut state = lock(&self.state);
            if state.revision != Some(revision) {
                *state = State {
                    revision: Some(revision),
                    ..State::default()
                };
            }
            if let Some(entry) = state.entries.get(&key) {
                return Ok(CompiledLoad {
                    revision,
                    rules: entry.rules.clone(),
                    compiled: CompileCounts::default(),
                    invalid: entry.invalid,
                    diagnostics: Vec::new(),
                });
            }
        }
        let rows = source
            .load(triggers, project_id)
            .await
            .map_err(|DefinitionsUnavailable| PassError::DefinitionsUnavailable)?;
        let mut counts = CompileCounts::default();
        let mut refused = Vec::new();
        let mut rules = Vec::with_capacity(rows.len());
        for row in rows {
            match self.compile_row(&row) {
                Ok((rule, row_counts, _)) => {
                    counts.conditions += row_counts.conditions;
                    counts.patterns += row_counts.patterns;
                    counts.templates += row_counts.templates;
                    counts.rules += 1;
                    rules.push(rule);
                }
                Err(Refusal { detail, rule, .. }) => {
                    refused.push((row.id, format!("rule {}: {detail}", row.name)));
                    rules.extend(rule.map(|rule| *rule));
                }
            }
        }
        let rules: Arc<[CompiledRule]> = rules.into();
        let mut state = lock(&self.state);
        let mut diagnostics = Vec::new();
        // Publish only for the vector read before the rows; a concurrent change wins.
        if state.revision == Some(revision) {
            for (id, line) in &refused {
                if state.warned.insert(*id) {
                    tracing::warn!(target: "gobby.workflows.rules", "{line}");
                    diagnostics.push(line.clone());
                }
            }
            state.entries.insert(
                key,
                Entry {
                    rules: rules.clone(),
                    invalid: refused.len(),
                },
            );
        }
        Ok(CompiledLoad {
            revision,
            rules,
            compiled: counts,
            invalid: refused.len(),
            diagnostics,
        })
    }

    fn compile_row(
        &self,
        row: &StoredRule,
    ) -> Result<(CompiledRule, CompileCounts, Option<CensusRefusal>), Refusal> {
        let definition = row.definition.as_ref().ok_or_else(|| Refusal {
            class: CensusRefusal::Other,
            detail: "stored definition is not representable JSON".into(),
            rule: None,
        })?;
        let body = RuleDefinitionBody::parse(definition).map_err(|error| Refusal {
            class: CensusRefusal::Other,
            detail: format!("invalid definition: {error}"),
            rule: None,
        })?;
        let mut counts = CompileCounts::default();
        let mut refusal = None;
        let mut effects = Vec::with_capacity(body.effects.len());
        for effect in &body.effects {
            let mut slot = |pattern: Option<&str>, field: &str| match compile_pattern(pattern) {
                Ok(slot) => {
                    counts.patterns += usize::from(matches!(slot, PatternSlot::Ready(_)));
                    slot
                }
                Err((class, reason)) => {
                    refusal.get_or_insert_with(|| (class, format!("{field} {reason}")));
                    PatternSlot::Refused
                }
            };
            let command_pattern = slot(effect.command_pattern.as_deref(), "command_pattern");
            let command_not_pattern =
                slot(effect.command_not_pattern.as_deref(), "command_not_pattern");
            effects.push(CompiledEffect {
                effect: effect.clone(),
                when: None,
                command_pattern,
                command_not_pattern,
            });
        }
        let mut condition_failed = false;
        let mut condition = |source: &Option<String>| {
            source.as_deref().map(|source| {
                let compiled = self.compile_condition(source);
                counts.conditions += usize::from(compiled.is_ok());
                condition_failed |= compiled.is_err();
                compiled
            })
        };
        let when = condition(&body.when);
        for compiled in &mut effects {
            compiled.when = condition(&compiled.effect.when);
        }
        let mut template_failed = false;
        for effect in &body.effects {
            for source in template_sources(effect) {
                if self.templates.compile(TemplateMode::Rule, source).is_ok() {
                    counts.templates += 1;
                } else {
                    template_failed = true;
                }
            }
        }
        let mut rule = CompiledRule {
            id: row.id,
            project_id: row.project_id,
            name: row.name.clone(),
            priority: row.priority,
            when,
            effects,
            body,
            definition: definition.clone(),
            tags: row.tags.clone(),
            source: row.source.clone(),
            refused: None,
        };
        let Some((class, detail)) = refusal else {
            let diagnostic = if condition_failed {
                Some(CensusRefusal::Condition)
            } else {
                template_failed.then_some(CensusRefusal::Template)
            };
            return Ok((rule, counts, diagnostic));
        };
        rule.effects
            .retain(|effect| effect.effect.effect_type == EffectType::Block);
        let keeps_policy = !rule.effects.is_empty();
        rule.refused = Some(detail.clone());
        Err(Refusal {
            class,
            detail: if keeps_policy {
                format!("{detail}; its block effects fail closed")
            } else {
                format!("{detail}; row skipped")
            },
            rule: keeps_policy.then(|| Box::new(rule)),
        })
    }
}

/// A row load refused, and the fail-closed rule it leaves when it carries a block effect.
struct Refusal {
    class: CensusRefusal,
    detail: String,
    rule: Option<Box<CompiledRule>>,
}

/// D33 compile through RULE-N2's engine, after the verbose-flag refusal (GO disposition,
/// Dec 5): a stored pattern carrying the flag is refused before any engine fallback.
fn compile_pattern(pattern: Option<&str>) -> Result<PatternSlot, (CensusRefusal, String)> {
    let Some(pattern) = pattern else {
        return Ok(PatternSlot::Absent);
    };
    match patterns::compile(pattern) {
        Ok(compiled) if compiled.uses_verbose_flag() => {
            Err((CensusRefusal::VerboseFlag, VERBOSE.into()))
        }
        Ok(compiled) => Ok(PatternSlot::Ready(Box::new(compiled))),
        Err(error) if error.verbose => Err((CensusRefusal::VerboseFlag, VERBOSE.into())),
        Err(error) => Err((CensusRefusal::BothEngine, error.to_string())),
    }
}

const VERBOSE: &str = "pattern uses the verbose flag (x), which rules may not use";

/// Every effect string the pass renders as a rule-mode template. Plain text takes the render
/// fast path, so only strings that open a Jinja expression or statement are templates.
fn template_sources(effect: &RuleEffect) -> Vec<&str> {
    fn nested<'a>(value: &'a Value, out: &mut Vec<&'a str>) {
        match value {
            Value::String(text) => out.push(text),
            Value::Array(items) => items.iter().for_each(|item| nested(item, out)),
            Value::Object(map) => map.values().for_each(|item| nested(item, out)),
            _ => {}
        }
    }
    let mut out = Vec::new();
    for text in [
        &effect.reason,
        &effect.template,
        &effect.message,
        &effect.worktree_path,
        &effect.elicitation_error,
    ]
    .into_iter()
    .flatten()
    {
        out.push(text.as_str());
    }
    for path in effect.watch_paths.iter().flatten() {
        out.push(path.as_str());
    }
    for map in [
        &effect.arguments,
        &effect.input_updates,
        &effect.elicitation_content,
    ]
    .into_iter()
    .flatten()
    {
        map.values().for_each(|value| nested(value, &mut out));
    }
    for map in effect.updated_permissions.iter().flatten() {
        map.values().for_each(|value| nested(value, &mut out));
    }
    if let Value::String(text) = &effect.value {
        out.push(text);
    }
    out.retain(|text| text.contains("{{") || text.contains("{%"));
    out
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}
