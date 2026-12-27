use std::sync::Arc;

use gobby_agents::spawn_evaluation::{
    DiagnosticLevel, PipelineEvaluation, SpawnDiagnostic, SpawnWorkflowEvaluation,
    WorkflowValidation,
};
use gobby_core::mcp::ToolError;
use gobby_core::postgres_pool::Pool;
use gobby_pipelines::resolve::resolve;
use gobby_pipelines::store::{ListDefinitions, PipelineStore};
use uuid::Uuid;

pub(super) struct Facts<'a> {
    name: &'a str,
    validation_error: Option<String>,
    code: &'static str,
    message: String,
}

pub(super) async fn read<'a>(
    pool: &Arc<Pool>,
    project: Option<Uuid>,
    name: &'a str,
) -> Result<Facts<'a>, ToolError> {
    let rows = PipelineStore::from_shared_pool(Arc::clone(pool))
        .list(ListDefinitions {
            project_id: project,
            ..Default::default()
        })
        .await
        .map_err(|_| super::execution_error("Could not read pipeline definitions".into()))?;
    let (validation_error, code, message) = match resolve(&rows, name, project) {
        Ok(Some(_)) => (
            None,
            "PIPELINE_TYPE",
            format!("'{name}' is a pipeline workflow — step checks skipped"),
        ),
        Ok(None) => (
            Some(format!("Pipeline '{name}' not found")),
            "WORKFLOW_NOT_FOUND",
            format!("Workflow '{name}' not found"),
        ),
        Err(error) => {
            let message = format!("Failed to load pipeline '{name}': {}", error.message());
            (Some(message.clone()), "WORKFLOW_LOAD_ERROR", message)
        }
    };
    Ok(Facts {
        name,
        validation_error,
        code,
        message,
    })
}

impl Facts<'_> {
    pub(super) fn evaluation(&self) -> SpawnWorkflowEvaluation<'_> {
        let valid = self.validation_error.is_none();
        SpawnWorkflowEvaluation {
            name: self.name,
            validation: self
                .validation_error
                .as_deref()
                .map_or(WorkflowValidation::Valid, |reason| {
                    WorkflowValidation::Invalid(Some(reason))
                }),
            pipeline: Some(PipelineEvaluation {
                valid,
                workflow_name: Some(self.name),
                items: vec![SpawnDiagnostic {
                    layer: "structure",
                    level: if valid {
                        DiagnosticLevel::Info
                    } else {
                        DiagnosticLevel::Error
                    },
                    code: self.code,
                    message: &self.message,
                    detail: Default::default(),
                }],
                step_trace: Vec::new(),
                lifecycle_path: Vec::new(),
                variables_declared: Vec::new(),
            }),
        }
    }
}
