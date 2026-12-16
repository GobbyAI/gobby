//! Dormant assembly of a spawn dry-run result from resolved facts.

use serde_json::{Map, Number, Value, json};

use self::DiagnosticLevel::{Error, Info, Warning};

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

/// Assemble diagnostics in the order used by the spawn dry run.
pub fn evaluate_spawn(input: SpawnEvaluationInput<'_>) -> Value {
    let name = input.agent_name;
    let mut items: Vec<_> = input
        .argument_diagnostics
        .into_iter()
        .map(SpawnDiagnostic::into_json)
        .collect();
    let mut result = json!({
        "can_spawn": false,
        "items": null,
        "agent_name": name,
        "agent_found": false,
        "effective_workflow": null,
        "effective_checkout_mode": null,
        "effective_provider": null,
        "branch_name": null,
        "workflow_evaluation": null
    });
    let Some(agent) = input.agent else {
        items.push(diagnostic(
            "agent",
            Error,
            "AGENT_NOT_FOUND",
            format!("Agent definition '{name}' not found"),
            None,
        ));
        result["items"] = json!(items);
        return result;
    };

    if let Some(reason) = agent.surface_refusal {
        items.push(diagnostic(
            "agent",
            Error,
            "SURFACE_UNSUPPORTED",
            reason,
            None,
        ));
    }
    if let Some(reason) = agent.policy_error {
        items.push(diagnostic(
            "model",
            Error,
            "PROJECT_POLICY_UNREADABLE",
            reason,
            None,
        ));
    }
    if let Some(reason) = agent.provider_error {
        items.push(diagnostic(
            "provider",
            Error,
            "PROVIDER_UNRESOLVED",
            reason,
            None,
        ));
    }
    let provider_text = agent.provider.unwrap_or("None");
    let checkout = agent.checkout_mode;
    items.push(diagnostic(
        "agent",
        Info,
        "AGENT_RESOLVED",
        format!("Agent '{name}' found: provider={provider_text}, checkout_mode={checkout}"),
        Some(json!({
            "provider": agent.provider,
            "checkout_mode": checkout,
            "model": agent.definition_model,
            "timeout": agent.timeout
        })),
    ));
    if agent.policy_error.is_none()
        && let Some(provider) = agent.provider
    {
        append_model(&mut items, provider, agent.model);
    }

    append_workflow(&mut items, agent.workflow.as_ref());
    items.extend(
        agent
            .isolation_diagnostics
            .into_iter()
            .map(SpawnDiagnostic::into_json),
    );
    append_runtime(&mut items, agent.depth, agent.terminal_available);

    let effective_workflow = agent.workflow.as_ref().map(|workflow| workflow.name);
    let pipeline = agent.workflow.and_then(|workflow| workflow.pipeline);
    let pipeline_valid = pipeline.as_ref().is_none_or(|report| report.valid);
    if let Some(report) = pipeline {
        let pipeline_items: Vec<_> = report
            .items
            .into_iter()
            .map(SpawnDiagnostic::into_json)
            .collect();
        items.extend(pipeline_items.iter().cloned());
        result["workflow_evaluation"] = json!({
            "valid": report.valid,
            "items": pipeline_items,
            "workflow_name": report.workflow_name,
            "step_trace": report.step_trace,
            "lifecycle_path": report.lifecycle_path,
            "variables_declared": report.variables_declared
        });
    }
    result["can_spawn"] =
        json!(pipeline_valid && items.iter().all(|item| item["level"] != "error"));
    result["items"] = json!(items);
    result["agent_found"] = json!(true);
    result["effective_workflow"] = json!(effective_workflow);
    result["effective_checkout_mode"] = json!(checkout);
    result["effective_provider"] = json!(agent.provider);
    result["branch_name"] = json!(agent.branch_name);
    result
}

impl SpawnDiagnostic<'_> {
    fn into_json(self) -> Value {
        let detail = (!self.detail.is_empty()).then_some(Value::Object(self.detail));
        diagnostic(self.layer, self.level, self.code, self.message, detail)
    }
}

fn diagnostic(
    layer: &str,
    level: DiagnosticLevel,
    code: &str,
    message: impl Into<String>,
    detail: Option<Value>,
) -> Value {
    let level = match level {
        Info => "info",
        Warning => "warning",
        Error => "error",
    };
    let mut item = json!({"layer": layer, "level": level, "code": code, "message": message.into()});
    if let Some(detail) = detail {
        item["detail"] = detail;
    }
    item
}

fn append_model(items: &mut Vec<Value>, provider: &str, model: LaunchModelEvaluation<'_>) {
    match model {
        LaunchModelEvaluation::Skipped => {}
        LaunchModelEvaluation::Refused(reason) => {
            items.push(diagnostic("model", Error, "MODEL_UNRESOLVED", reason, None));
        }
        LaunchModelEvaluation::Resolved {
            model,
            reasoning_effort,
            fallbacks,
        } => {
            let fallbacks: Vec<_> = fallbacks
                .iter()
                .map(|fallback| {
                    json!({
                        "provider": fallback.provider,
                        "model": fallback.model,
                        "reasoning_effort": fallback.reasoning_effort
                    })
                })
                .collect();
            items.push(diagnostic(
                "model",
                Info,
                "MODEL_RESOLVED",
                format!(
                    "Model resolved to {} for provider {provider}",
                    gobby_runtime::pystr::repr(model)
                ),
                Some(json!({
                    "model": model,
                    "reasoning_effort": reasoning_effort,
                    "fallbacks": fallbacks
                })),
            ));
        }
    }
}

fn append_workflow(items: &mut Vec<Value>, workflow: Option<&SpawnWorkflowEvaluation<'_>>) {
    let layer = "workflow_resolution";
    let Some(workflow) = workflow else {
        items.push(diagnostic(
            layer,
            Info,
            "NO_WORKFLOW",
            "No workflow configured — agent will run without workflow enforcement",
            None,
        ));
        return;
    };
    let name = workflow.name;
    items.push(diagnostic(
        layer,
        Info,
        "WORKFLOW_RESOLVED",
        format!("Workflow resolved to '{name}'"),
        Some(json!({"workflow": name})),
    ));
    match &workflow.validation {
        WorkflowValidation::Valid => {}
        WorkflowValidation::Invalid(reason) => {
            let reason = reason
                .filter(|reason| !reason.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("Workflow '{name}' is not valid for agent spawning"));
            items.push(diagnostic(
                layer,
                Error,
                "WORKFLOW_INVALID_FOR_AGENT",
                reason,
                None,
            ));
        }
        WorkflowValidation::Unavailable => items.push(diagnostic(
            layer,
            Warning,
            "WORKFLOW_VALIDATION_SKIPPED",
            "Workflow validation skipped because the workflow loader is unavailable",
            None,
        )),
    }
}

fn append_runtime(items: &mut Vec<Value>, depth: Option<Result<&str, &str>>, terminals: bool) {
    match depth {
        None => {}
        Some(Ok(reason)) => items.push(diagnostic(
            "runtime",
            Info,
            "SPAWN_DEPTH_OK",
            format!("Spawn depth check passed: {reason}"),
            None,
        )),
        Some(Err(reason)) => items.push(diagnostic(
            "runtime",
            Error,
            "SPAWN_DEPTH_EXCEEDED",
            format!("Cannot spawn: {reason}"),
            Some(json!({"reason": reason})),
        )),
    }
    let (level, code, message) = if terminals {
        (
            Info,
            "TERMINALS_AVAILABLE",
            "Native terminal runtime is configured",
        )
    } else {
        (
            Warning,
            "NO_TERMINALS_AVAILABLE",
            "Native terminal runtime is unavailable — agent may fail to spawn",
        )
    };
    items.push(diagnostic("runtime", level, code, message, None));
}
