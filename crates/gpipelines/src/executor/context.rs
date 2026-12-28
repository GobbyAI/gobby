//! Execution context pieces: declared input resolution, per-step invocation ids, the run's
//! child session and the context map every step renders against.

use std::fmt;

use gobby_core::json::Json;
use gobby_runtime::pystr;
use serde_json::{Map, Value};
use uuid::Uuid;

use super::Executor;
use super::host::RegisterSession;
use crate::executions::PipelineExecution;
use crate::render::Context;

/// The session source of a pipeline's child session.
const PIPELINE_SOURCE: &str = "pipeline";

/// A pipeline's inputs after defaults and string coercion. `Debug` names the inputs but
/// never prints their values.
#[derive(Clone, Default, PartialEq)]
pub struct ResolvedInputs {
    /// Declared defaults overlaid with the caller's inputs.
    pub inputs: Map<String, Value>,
    /// Names declared `type: string`, in declaration order (the context's `_string_inputs`).
    pub string_inputs: Vec<String>,
}

impl fmt::Debug for ResolvedInputs {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ResolvedInputs")
            .field("inputs", &self.inputs.keys().collect::<Vec<_>>())
            .field("string_inputs", &self.string_inputs)
            .finish()
    }
}

/// Resolve a pipeline's declared inputs against the caller's.
///
/// A declared object spec contributes its `default` (null when absent); any other spec is
/// its own default. Caller inputs override defaults. Inputs declared `type: string` are
/// converted with Python `str()` unless null. Session ids are injected later by the
/// executor, not here.
///
/// Mirrors `pipeline_executor.py:497-514`.
pub fn resolve_inputs(pipeline: &Value, inputs: &Map<String, Value>) -> ResolvedInputs {
    let declared = pipeline.get("inputs").and_then(Value::as_object);
    let mut merged = Map::new();
    let mut string_inputs = Vec::new();
    for (key, spec) in declared.into_iter().flatten() {
        let default = match spec {
            Value::Object(fields) => fields.get("default").cloned().unwrap_or(Value::Null),
            bare => bare.clone(),
        };
        merged.insert(key.clone(), default);
        if spec.get("type").and_then(Value::as_str) == Some("string") {
            string_inputs.push(key.clone());
        }
    }
    for (key, value) in inputs {
        merged.insert(key.clone(), value.clone());
    }
    for key in &string_inputs {
        if let Some(value) = merged.get_mut(key)
            && !value.is_null()
        {
            *value = Value::String(python_str(value));
        }
    }
    ResolvedInputs {
        inputs: merged,
        string_inputs,
    }
}

/// `uuid5(NAMESPACE_URL, "gobby-pipeline:{execution_id}:{step_id}")`: stable per step of
/// one execution (`pipeline_executor.py:67-69`).
pub fn step_invocation_id(execution_id: Uuid, step_id: &str) -> Uuid {
    Uuid::new_v5(
        &Uuid::NAMESPACE_URL,
        format!("gobby-pipeline:{execution_id}:{step_id}").as_bytes(),
    )
}

/// Python `str()` of a JSON value.
pub(super) fn python_str(value: &Value) -> String {
    pystr::str_of(&Json::from(value))
}

/// Python's type name of a JSON value, as a `TypeError` or `AttributeError` prints it.
pub(super) fn python_type(value: &Value) -> &'static str {
    match value {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(number) if number.is_f64() => "float",
        Value::Number(_) => "int",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

/// Python truthiness of a JSON value.
pub(super) fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|number| number != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(fields) => !fields.is_empty(),
    }
}

/// The run's sessions after child-session setup (`pipeline_executor.py:430-495`).
pub(super) struct RunSessions {
    /// The session the run executes under: the child session, or the caller's.
    pub pipeline: Option<Uuid>,
    /// The caller's session as the close check compares it.
    pub caller: Option<Uuid>,
    /// The context's `parent_session_id`.
    pub parent: Option<Uuid>,
}

/// What the context map is built from.
pub(super) struct ContextSeed<'a> {
    pub pipeline: &'a Value,
    pub inputs: &'a Map<String, Value>,
    pub project_id: Uuid,
    pub sessions: &'a RunSessions,
}

impl Executor {
    /// Register the top-level run's child session under the caller, or keep the caller's
    /// session. Every failure keeps the caller's session; a resume first finds the child
    /// it was launched under and registers under that child's parent.
    ///
    /// Mirrors `pipeline_executor.py:430-495`.
    pub(super) async fn setup_sessions(
        &self,
        execution: &PipelineExecution,
        session_id: Option<Uuid>,
        parent_session_id: Option<Uuid>,
        depth: u32,
        resumed: bool,
        project_id: Uuid,
    ) -> RunSessions {
        let mut sessions = RunSessions {
            pipeline: Some(session_id.unwrap_or(self.system_session_id)),
            caller: Some(session_id.unwrap_or(self.system_session_id)),
            parent: parent_session_id,
        };
        let Some(manager) = self.sessions.as_deref().filter(|_| depth == 0) else {
            return sessions;
        };
        let external_id = format!("pipeline-{}", execution.id);
        if resumed {
            match manager
                .find_by_external_id(&external_id, project_id, PIPELINE_SOURCE)
                .await
            {
                Ok(Some(reused)) if Some(reused.id) == sessions.caller => {
                    sessions.caller =
                        Some(reused.parent_session_id.unwrap_or(self.system_session_id));
                }
                Ok(_) => {}
                Err(_) => return sessions,
            }
        }
        let Some(caller) = sessions.caller else {
            return sessions;
        };
        let request = RegisterSession {
            external_id,
            source: PIPELINE_SOURCE.to_owned(),
            project_id,
            parent_session_id: caller,
            agent_depth: 0,
        };
        let Ok(child) = manager.register(request).await else {
            return sessions;
        };
        sessions.pipeline = Some(child.id);
        sessions.parent = Some(caller);
        // Both writes are best effort (`_best_effort_child_session_setup`).
        let _ = manager.mark_pipeline_agent_type(child.id).await;
        let _ = self
            .store
            .update_execution_session(execution.id, child.id)
            .await;
        sessions
    }

    /// The execution context: resolved inputs with the session ids injected, the steps
    /// map, the session and project fields and `_string_inputs`.
    ///
    /// Mirrors `pipeline_executor.py:497-554`.
    pub(super) async fn build_context(&self, seed: ContextSeed<'_>) -> Context {
        let resolved = resolve_inputs(seed.pipeline, seed.inputs);
        let mut inputs = resolved.inputs;
        if let Some(parent) = seed.sessions.parent
            && !seed.inputs.get("parent_session_id").is_some_and(truthy)
        {
            inputs.insert("parent_session_id".to_owned(), uuid_value(parent));
        }
        if let Some(session) = seed.sessions.pipeline
            && !inputs.contains_key("session_id")
        {
            inputs.insert("session_id".to_owned(), uuid_value(session));
        }
        let project = self.project.as_deref();
        let project_path = match project {
            Some(project) => project.project_path(seed.project_id).await,
            None => None,
        };
        let mut current_branch = None;
        if let (Some(project), Some(path)) = (project, project_path.as_deref())
            && !path.is_empty()
        {
            current_branch = project.current_branch(path).await;
        }
        let current_branch = current_branch
            .filter(|branch| !branch.is_empty())
            .unwrap_or_else(|| "main".to_owned());
        let mut context = Map::new();
        context.insert("inputs".to_owned(), Value::Object(inputs));
        context.insert(
            "_string_inputs".to_owned(),
            Value::Array(
                resolved
                    .string_inputs
                    .into_iter()
                    .map(Value::String)
                    .collect(),
            ),
        );
        context.insert("steps".to_owned(), Value::Object(Map::new()));
        context.insert(
            "session_id".to_owned(),
            optional_uuid(seed.sessions.pipeline),
        );
        context.insert(
            "parent_session_id".to_owned(),
            optional_uuid(seed.sessions.parent),
        );
        context.insert("project_id".to_owned(), uuid_value(seed.project_id));
        context.insert(
            "project_path".to_owned(),
            project_path.map_or(Value::Null, Value::String),
        );
        context.insert("current_branch".to_owned(), Value::String(current_branch));
        context
    }
}

fn uuid_value(id: Uuid) -> Value {
    Value::String(id.to_string())
}

fn optional_uuid(id: Option<Uuid>) -> Value {
    id.map_or(Value::Null, uuid_value)
}
