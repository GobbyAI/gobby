//! Dormant assembly of a spawn dry-run result from resolved facts.

use serde_json::{Map, Number, Value};

pub enum DiagnosticLevel {
    Info,
    Warning,
    Error,
}

pub struct SpawnDiagnostic<'a> {
    pub layer: &'a str,
    pub level: DiagnosticLevel,
    pub code: &'a str,
    pub message: &'a str,
    pub detail: Map<String, Value>,
}

pub struct SpawnEvaluationInput<'a> {
    pub agent_name: &'a str,
    pub argument_diagnostics: Vec<SpawnDiagnostic<'a>>,
    pub agent: Option<ResolvedSpawnEvaluation<'a>>,
}

pub struct ResolvedSpawnEvaluation<'a> {
    /// Surface refusal text from the definition's spawn policy.
    pub surface_refusal: Option<&'a str>,
    pub policy_error: Option<&'a str>,
    pub provider_error: Option<&'a str>,
    pub provider: Option<&'a str>,
    pub checkout_mode: &'a str,
    pub definition_model: Option<&'a str>,
    pub timeout: Number,
    pub model: LaunchModelEvaluation<'a>,
    pub workflow: Option<SpawnWorkflowEvaluation<'a>>,
    pub branch_name: Option<&'a str>,
    pub isolation_diagnostics: Vec<SpawnDiagnostic<'a>>,
    pub depth: Option<Result<&'a str, &'a str>>,
    pub terminal_available: bool,
}

pub enum LaunchModelEvaluation<'a> {
    Skipped,
    Refused(&'a str),
    Resolved {
        model: &'a str,
        reasoning_effort: Option<&'a str>,
        fallbacks: &'a [LaunchModelFallback<'a>],
    },
}

pub struct LaunchModelFallback<'a> {
    pub provider: &'a str,
    pub model: &'a str,
    pub reasoning_effort: Option<&'a str>,
}

pub struct SpawnWorkflowEvaluation<'a> {
    pub name: &'a str,
    pub validation: WorkflowValidation<'a>,
    pub pipeline: Option<PipelineEvaluation<'a>>,
}

pub enum WorkflowValidation<'a> {
    Valid,
    Invalid(Option<&'a str>),
    Unavailable,
}

pub struct PipelineEvaluation<'a> {
    pub valid: bool,
    pub workflow_name: Option<&'a str>,
    pub items: Vec<SpawnDiagnostic<'a>>,
    pub step_trace: Vec<Value>,
    pub lifecycle_path: Vec<String>,
    pub variables_declared: Vec<String>,
}

pub fn evaluate_spawn(_input: SpawnEvaluationInput<'_>) -> Value {
    Value::Null
}
