//! Test-owned driver contract over the native driver.

use std::collections::HashMap;
use std::future::{Future, pending, ready};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gobby_core::{hook_ledger::EpochScope, route_family::BoxFut};
use gobby_workflows::condition::HelperError;
use gobby_workflows::condition::rule_queries::{
    AgentDefinitions, DefinitionRecord, InvalidDefinition, QueryFuture,
};
use gobby_workflows::definitions::{DefinitionsUnavailable, RuleTriggerEvent, StoredRule};
use gobby_workflows::engine::compiled::{CompiledRuleSource, RevisionVector};
use gobby_workflows::engine::driver::{
    AdmissionRelease, DriverError, DriverInput, DriverOutcome, PassProject, SessionBinding,
};
use gobby_workflows::engine::eval_context::ProjectRecord;
use gobby_workflows::engine::native_driver::NativeRuleDriver;
pub use gobby_workflows::engine::native_driver::{
    BlockAuditRow, ClaimMerge, DriverLifecycle, DriverStore, LifecycleContext, PassMode, PassRunner,
};
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::event::{HookEvent, HookEventType, SessionSource};
use serde_json::{Map, Value, json};
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq)]
pub struct Seen {
    pub session_id: Option<Uuid>,
    pub project: PassProject,
    pub can_rewrite_input: bool,
    pub is_spawned_agent: bool,
    pub variables: Map<String, Value>,
    pub budget_was_present: bool,
}

type DefinitionAnswer = Result<Option<Result<DefinitionRecord, InvalidDefinition>>, HelperError>;
type CommitAnswers = HashMap<(Uuid, Uuid), Result<bool, DriverError>>;

#[derive(Default)]
pub struct Probe {
    /// The main checkout each (session, project, task checkout) may merge from, read once.
    pub base_merge_checkouts: Mutex<HashMap<(Uuid, Uuid, PathBuf), PathBuf>>,
    pub seen: Mutex<Vec<Seen>>,
    pub loads: AtomicUsize,
    /// The trigger list of every rule load, in order.
    pub load_triggers: Mutex<Vec<Vec<RuleTriggerEvent>>>,
    pub block_audit: Mutex<Vec<(String, String)>>,
    // Green binds subject() to a single in-memory implementation of the native
    // session-variable and audit store seam, reading and writing this map.
    pub persisted: Mutex<Map<String, Value>>,
    pub unavailable: AtomicBool,
    /// Scripted answers by name. An absent name has no row.
    pub definitions: Mutex<HashMap<String, DefinitionAnswer>>,
    /// Names and project IDs requested by the driver, in order.
    pub named: Mutex<Vec<(String, Option<String>)>>,
    /// The scripted project answer. Unset has no row.
    pub project: Mutex<Option<Result<Option<ProjectRecord>, DriverError>>>,
    /// Project IDs requested by the driver, in order.
    pub project_reads: Mutex<Vec<Uuid>>,
    pub commit_answers: Mutex<CommitAnswers>,
    pub commit_reads: Mutex<Vec<(Uuid, Uuid)>>,
}

impl Probe {
    pub fn trace(&self) -> Vec<Seen> {
        self.seen.lock().expect("fixture trace").clone()
    }
    pub fn variables(&self) -> Map<String, Value> {
        self.persisted.lock().expect("fixture variables").clone()
    }
}

/// Scripted benign observation; never launches an external effect or reads a reference.
pub struct ObserveNote {
    pub probe: Arc<Probe>,
    pub triggers: Vec<RuleTriggerEvent>,
    pub facts: Map<String, Value>,
    pub mode: PassMode,
}

impl ObserveNote {
    pub fn standard(probe: Arc<Probe>) -> Self {
        Self {
            probe,
            triggers: vec![RuleTriggerEvent::TurnEnd],
            facts: Map::new(),
            mode: PassMode::Full,
        }
    }
}

impl DriverLifecycle for ObserveNote {
    fn run<'a>(
        &'a self,
        context: LifecycleContext<'a>,
        pass: &'a mut dyn PassRunner,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        Box::pin(async move {
            self.probe.seen.lock().expect("fixture trace").push(Seen {
                session_id: context.session_id,
                project: context.project,
                can_rewrite_input: context.can_rewrite_input,
                is_spawned_agent: context.is_spawned_agent,
                variables: context.variables.clone(),
                budget_was_present: context.deadline > Instant::now(),
            });
            // A hanging synthetic observer, bounded by the driver under test.
            if context.event.data.get("fixture_pause") == Some(&json!(true)) {
                pending::<()>().await;
            }
            let result = pass
                .evaluate(
                    &self.triggers,
                    &context.event.data,
                    context.variables,
                    &self.facts,
                    self.mode,
                )
                .await?;
            Ok(DriverOutcome {
                response: result.response,
                eager_changes: result.eager_changes,
                staged_effects: Default::default(),
                outcome: result.outcome,
                audit_records: Vec::new(),
                observed_claim_task_id: None,
            })
        })
    }
}

#[derive(Default)]
pub struct Admission(pub usize);
impl AdmissionRelease for Admission {
    fn release(&mut self) {
        self.0 += 1;
    }
}

pub fn event(source: SessionSource) -> HookEvent {
    HookEvent {
        event_type: HookEventType::Stop,
        session_id: "fixture-provider-session".into(),
        source,
        timestamp: time::OffsetDateTime::UNIX_EPOCH,
        data: Map::new(),
        machine_id: None,
        cwd: None,
        user_id: None,
        project_id: None,
        task_id: None,
        workflow_id: None,
        metadata: Map::new(),
        lifecycle: Default::default(),
    }
}

/// The binding of the session row `seed_step_fixture` writes.
pub fn step_binding(session_id: Uuid) -> SessionBinding {
    SessionBinding {
        session_id,
        machine_id: Uuid::from_u128(44),
        project_id: Uuid::from_u128(45),
        source: "codex".into(),
        external_id: "step-fixture".into(),
        agent_matches: false,
    }
}

pub fn input<'a>(
    event: &'a mut HookEvent,
    session_id: Option<Uuid>,
    classes: &'a ToolClassPolicy,
    admission: &'a mut Admission,
) -> DriverInput<'a> {
    DriverInput {
        event,
        supports_model_context: false,
        session_id,
        session_binding: session_id.map(step_binding),
        project: PassProject::GlobalOnly,
        checkout_origin: EpochScope::Local,
        tool_classes: classes,
        deadline: Instant::now() + Duration::from_secs(5),
        admission,
        ownership: None,
        session_queries: None,
        task_queries: None,
    }
}

pub fn note_row() -> StoredRule {
    StoredRule {
        id: Uuid::from_u128(1),
        project_id: None,
        name: "fixture-note".into(),
        priority: 10,
        definition: Some(
            json!({"event": "turn_end", "mandatory": true, "effects": [{"type": "set_variable", "variable": "fixture_seen", "value": true}]}),
        ),
        tags: Vec::new(),
        source: "installed".into(),
    }
}

pub fn fact_row() -> StoredRule {
    StoredRule {
        definition: Some(
            json!({"event": "turn_end", "mandatory": true, "when": "fixture_label == 'sample'", "effects": [{"type": "set_variable", "variable": "fixture_fact_seen", "value": true}]}),
        ),
        ..note_row()
    }
}

struct Source {
    rows: Vec<StoredRule>,
    probe: Arc<Probe>,
}
impl CompiledRuleSource for Source {
    fn revisions(
        &self,
    ) -> impl Future<Output = Result<RevisionVector, DefinitionsUnavailable>> + Send {
        ready(if self.probe.unavailable.load(Ordering::SeqCst) {
            Err(DefinitionsUnavailable)
        } else {
            Ok(RevisionVector {
                rules: 1,
                agents: 1,
                step_workflows: 1,
            })
        })
    }
    fn load(
        &self,
        triggers: &[RuleTriggerEvent],
        _project_id: Option<Uuid>,
    ) -> impl Future<Output = Result<Vec<StoredRule>, DefinitionsUnavailable>> + Send {
        self.probe.loads.fetch_add(1, Ordering::SeqCst);
        self.probe
            .load_triggers
            .lock()
            .expect("fixture load triggers")
            .push(triggers.to_vec());
        ready(Ok(self
            .rows
            .iter()
            .filter(|row| {
                row.definition
                    .as_ref()
                    .and_then(|body| body["event"].as_str())
                    .and_then(RuleTriggerEvent::from_wire)
                    .is_some_and(|trigger| triggers.contains(&trigger))
            })
            .cloned()
            .collect()))
    }
}

/// The in-memory driver store and block audit probe.
pub struct ProbeStore(pub Arc<Probe>);

impl DriverStore for ProbeStore {
    fn base_merge_checkout<'a>(
        &'a self,
        session_id: Uuid,
        project_id: Uuid,
        checkout_root: &'a Path,
        _origin: EpochScope,
    ) -> BoxFut<'a, Option<PathBuf>> {
        let main = self
            .0
            .base_merge_checkouts
            .lock()
            .expect("fixture merge authority")
            .remove(&(session_id, project_id, checkout_root.to_owned()));
        Box::pin(ready(main))
    }

    fn project(&self, project_id: Uuid) -> BoxFut<'_, Result<Option<ProjectRecord>, DriverError>> {
        self.0
            .project_reads
            .lock()
            .expect("fixture project reads")
            .push(project_id);
        let answer = self.0.project.lock().expect("fixture project").clone();
        Box::pin(ready(answer.unwrap_or(Ok(None))))
    }

    fn target_task_commit_presence(
        &self,
        project_id: Uuid,
        task_id: Uuid,
    ) -> BoxFut<'_, Result<Option<bool>, DriverError>> {
        Box::pin(async move {
            self.0
                .commit_reads
                .lock()
                .expect("fixture reads")
                .push((project_id, task_id));
            self.0
                .commit_answers
                .lock()
                .expect("fixture answers")
                .get(&(project_id, task_id))
                .copied()
                .transpose()
        })
    }

    fn load(&self, _session_id: Uuid) -> BoxFut<'_, Result<Map<String, Value>, DriverError>> {
        Box::pin(ready(Ok(self.0.variables())))
    }
    fn merge<'a>(
        &'a self,
        _session_id: Uuid,
        changes: &'a Map<String, Value>,
        _claims: &'a ClaimMerge,
    ) -> BoxFut<'a, Result<(), DriverError>> {
        let mut persisted = self.0.persisted.lock().expect("fixture variables");
        persisted.extend(
            changes
                .iter()
                .map(|(key, value)| (key.clone(), value.clone())),
        );
        Box::pin(ready(Ok(())))
    }
    fn audit<'a>(
        &'a self,
        _session_id: Uuid,
        step: &'a str,
        _tool_name: &'a str,
        rows: &'a [BlockAuditRow<'a>],
    ) -> BoxFut<'a, ()> {
        self.0
            .block_audit
            .lock()
            .expect("fixture block audit")
            .extend(
                rows.iter()
                    .map(|row| (row.rule_name.to_owned(), step.to_owned())),
            );
        Box::pin(ready(()))
    }
}

pub fn subject(
    rows: Vec<StoredRule>,
    probe: Arc<Probe>,
    lifecycle: Arc<dyn DriverLifecycle>,
) -> NativeRuleDriver<impl CompiledRuleSource, ProbeStore> {
    subject_with_store(rows, probe.clone(), lifecycle, ProbeStore(probe))
}

/// A reader backed by the driver's scripted probe.
pub struct ScriptedDefinitions(pub Arc<Probe>);

impl AgentDefinitions for ScriptedDefinitions {
    fn session_definition<'a>(
        &'a mut self,
        _session_id: &'a str,
    ) -> QueryFuture<'a, Option<DefinitionRecord>> {
        panic!("the driver reads definitions by name")
    }

    fn named_definition<'a>(
        &'a mut self,
        name: &'a str,
        project_id: Option<&'a str>,
    ) -> QueryFuture<'a, Option<Result<DefinitionRecord, InvalidDefinition>>> {
        self.0
            .named
            .lock()
            .unwrap()
            .push((name.to_owned(), project_id.map(str::to_owned)));
        let answer = self.0.definitions.lock().unwrap().get(name).cloned();
        Box::pin(ready(answer.unwrap_or(Ok(None))))
    }
}

/// The native driver over the fixture rows with the given store.
pub fn subject_with_store<T: DriverStore>(
    rows: Vec<StoredRule>,
    probe: Arc<Probe>,
    lifecycle: Arc<dyn DriverLifecycle>,
    store: T,
) -> NativeRuleDriver<impl CompiledRuleSource, T> {
    let definitions_probe = Arc::clone(&probe);
    NativeRuleDriver::new(
        Source { rows, probe },
        store,
        Arc::new(move || Box::new(ScriptedDefinitions(Arc::clone(&definitions_probe)))),
        lifecycle,
    )
}
