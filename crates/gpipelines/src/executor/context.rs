//! Execution context pieces: declared input resolution and per-step invocation ids.

use serde_json::{Map, Value};
use uuid::Uuid;

/// A pipeline's inputs after defaults and string coercion.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ResolvedInputs {
    /// Declared defaults overlaid with the caller's inputs.
    pub inputs: Map<String, Value>,
    /// Names declared `type: string`, in declaration order (the context's `_string_inputs`).
    pub string_inputs: Vec<String>,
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
    let _ = (pipeline, inputs);
    ResolvedInputs::default()
}

/// `uuid5(NAMESPACE_URL, "gobby-pipeline:{execution_id}:{step_id}")`: stable per step of
/// one execution (`pipeline_executor.py:67-69`).
pub fn step_invocation_id(execution_id: Uuid, step_id: &str) -> Uuid {
    let _ = (execution_id, step_id);
    Uuid::nil()
}
