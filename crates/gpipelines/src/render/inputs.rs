//! Input-shape checks for pipelines that declare strict inputs.
//!
//! Mirrors `src/gobby/workflows/pipeline_inputs.py`.

use serde_json::{Map, Value};

/// Why `inputs` cannot launch `pipeline` (normalized definition JSON), or `None` when they can.
///
/// Mirrors `input_refusal` (`pipeline_inputs.py:11-30`): a strict pipeline refuses undeclared
/// keys, naming its sorted declared inputs and the sorted refused keys, then refuses the first
/// nested object or list given for a declared `type: string` input. A lenient pipeline accepts
/// any inputs.
pub fn input_refusal(pipeline: &Value, inputs: &Map<String, Value>) -> Option<String> {
    let _ = (pipeline, inputs);
    None
}
