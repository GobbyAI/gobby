//! Native adapters for the workflow reload operation.

use std::path::PathBuf;
use std::sync::Arc;

use gobby_core::domain_error::DomainError;
use gobby_core::mcp::{
    LauncherScope, ToolCaller, ToolContext, ToolDefinition, ToolError, ToolFamily, ToolServer,
};
use gobby_core::postgres_pool::{FenceCapture, Pool};
use gobby_pipelines::http::PipelineDefinitions;
use gobby_pipelines::reload::{ReloadReport, apply_reload, plan_reload, registered_checkouts};
use gobby_pipelines::store::PipelineStore;
use gobby_templates::sync::pipelines::embedded_pipeline_templates;
use gobby_templates::sync::startup::{BundledWorkflowSync, sync_embedded_workflow_content};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::websocket::broker::{Batch, BroadcastBroker};

pub fn pipeline_definitions(pool: Arc<Pool>, broker: BroadcastBroker) -> PipelineDefinitions {
    let store = Arc::new(PipelineStore::from_shared_pool(pool));
    let observer = Arc::new(move |event, id| {
        let value = json!({
            "type": "workflow_event",
            "event": event,
            "definition_id": id,
            "timestamp": chrono::Utc::now().to_rfc3339(),
        });
        if let Ok(batch) = Batch::text(value.to_string().into()) {
            broker.publish(&value, &batch);
        }
    });
    PipelineDefinitions::new(store, observer).with_templates(embedded_pipeline_templates())
}

/// Workflow reload service shared by the native HTTP and MCP adapters.
#[derive(Clone)]
pub struct WorkflowReload {
    pool: Arc<Pool>,
    home: PathBuf,
    machine_id: Uuid,
    serial: Arc<Mutex<()>>,
}

impl WorkflowReload {
    pub fn new(pool: Arc<Pool>, home: PathBuf, machine_id: Uuid) -> Self {
        Self {
            pool,
            home,
            machine_id,
            serial: Arc::new(Mutex::new(())),
        }
    }

    pub(crate) async fn reload(
        &self,
        caller: Option<&ToolCaller>,
        dispatch_project: Option<&str>,
        request: ReloadRequest,
    ) -> Result<Value, DomainError> {
        let admitted_project = match caller {
            // The ambient dispatch project routes tools. Unconfined callers can select
            // any trusted local checkout as the target of this operation.
            Some(ToolCaller::ApiKey { .. } | ToolCaller::Browser { .. }) => None,
            Some(ToolCaller::DaemonOwned {
                launcher: LauncherScope::Unbound { .. },
            }) => dispatch_project,
            Some(ToolCaller::DaemonOwned {
                launcher: LauncherScope::Bound { .. },
            }) => {
                return Ok(forbidden(
                    "Project-bound callers cannot reload daemon-wide workflows",
                ));
            }
            _ => {
                return Ok(forbidden(
                    "Agent API tokens cannot modify agent definitions",
                ));
            }
        };
        let project = match request.project_scope(admitted_project) {
            Ok(project) => project,
            Err(message) => return Ok(selection_error(message)),
        };
        // Capture before waiting so a request queued under one lease cannot write under the next.
        let fence = FenceCapture::current().unwrap_or_else(|| self.pool.capture_fence());
        fence.scope(self.reload_scoped(project)).await
    }

    async fn reload_scoped(&self, project: Option<Uuid>) -> Result<Value, DomainError> {
        let _serial = self.serial.lock().await;
        let Some(imported) = self.import_scoped(project).await? else {
            return Ok(selection_error("Project has no registered local checkout"));
        };
        let mut result = json!({
            "success": true,
            "message": "Workflow cache cleared",
            "imported_workflows_synced": imported.synced,
            "imported_workflows_retired": imported.orphaned,
        });
        if !imported.errors.is_empty() {
            result["imported_workflow_sync_errors"] = json!(
                imported
                    .errors
                    .iter()
                    .map(|issue| format!("{}: {}", issue.path.display(), issue.message))
                    .collect::<Vec<_>>()
            );
        }
        let bundled = sync_embedded_workflow_content(
            &self.pool,
            gobby_workflows::condition::regex_specs::cap_patterns,
        )
        .await;
        if add_bundled_result(&mut result, bundled) {
            result["detection_manifests_reloaded"] = json!(self.detection_count().await?);
        }
        Ok(result)
    }

    pub(super) async fn import_startup(&self) -> anyhow::Result<()> {
        let _serial = self.serial.lock().await;
        if let Some(report) = self.import_scoped(None).await? {
            for issue in &report.errors {
                tracing::warn!(
                    target: "gobby.templates",
                    path = ?issue.path,
                    reason = %issue.message,
                    "Landed workflow import skipped content"
                );
            }
            tracing::info!(
                target: "gobby.templates",
                synced = report.synced,
                orphaned = report.orphaned,
                errors = report.errors.len(),
                "Native landed workflow import completed"
            );
        }
        Ok(())
    }

    async fn import_scoped(
        &self,
        project: Option<Uuid>,
    ) -> Result<Option<ReloadReport>, DomainError> {
        let checkouts = registered_checkouts(&self.pool, self.machine_id, project).await?;
        if project.is_some() && checkouts.is_empty() {
            return Ok(None);
        }
        let home = self.home.clone();
        let plan = tokio::task::spawn_blocking(move || plan_reload(&home, &checkouts))
            .await
            .map_err(DomainError::internal)?;
        let store = PipelineStore::from_shared_pool(Arc::clone(&self.pool));
        apply_reload(&store, &plan).await.map(Some)
    }

    async fn detection_count(&self) -> Result<usize, DomainError> {
        let client = self.pool.get().await.map_err(DomainError::internal)?;
        let rows = client
            .query("SELECT provider_id, content FROM detection_manifests", &[])
            .await
            .map_err(DomainError::internal)?;
        let rows: Vec<(String, String)> = rows
            .into_iter()
            .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
            .collect::<Result<_, tokio_postgres::Error>>()
            .map_err(DomainError::internal)?;
        drop(client);
        tokio::task::spawn_blocking(move || {
            let manifests = crate::pane_detection::ManifestSet::from_rows(&rows);
            rows.iter()
                .filter(|(provider, _)| manifests.for_provider(provider).is_some())
                .count()
        })
        .await
        .map_err(DomainError::internal)
    }
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct ReloadRequest {
    project_path: Option<String>,
    project_id: Option<String>,
}

impl ReloadRequest {
    fn project_scope(&self, admitted: Option<&str>) -> Result<Option<Uuid>, &'static str> {
        let parse = |id: &str| Uuid::parse_str(id).map_err(|_| "Invalid project_id");
        let admitted = admitted.map(parse).transpose()?;
        let requested = self.project_id.as_deref().map(parse).transpose()?;
        if self.project_path.is_some() && requested.is_none() {
            return Err("project_id is required with project_path");
        }
        match (admitted, requested) {
            (Some(bound), Some(chosen)) if bound != chosen => Err("Project scope mismatch"),
            (bound, chosen) => Ok(bound.or(chosen)),
        }
    }
}

fn selection_error(message: &str) -> Value {
    json!({"success": false, "error_code": "invalid_arguments", "error": message})
}

fn forbidden(message: &str) -> Value {
    json!({"success": false, "error_code": "forbidden", "error": message})
}

fn add_bundled_result(result: &mut Value, report: BundledWorkflowSync) -> bool {
    let BundledWorkflowSync {
        agents,
        rules,
        pipelines,
        variables,
        detection,
    } = report;
    let mut errors = Vec::new();
    let blocked = rules
        .errors
        .iter()
        .any(|error| error.contains("delivery disposition:"));
    let (detection_count, detection_failed) = match detection {
        Ok(report) => (
            Some(report.synced + report.updated),
            !report.errors.is_empty(),
        ),
        Err(_) => (None, true),
    };
    let kinds = [
        (
            "agents",
            Some(agents.synced + agents.updated),
            !agents.errors.is_empty(),
        ),
        (
            "rules",
            Some(rules.synced + rules.updated),
            !rules.errors.is_empty(),
        ),
        (
            "pipelines",
            Some(pipelines.synced + pipelines.updated),
            !pipelines.errors.is_empty(),
        ),
        (
            "variables",
            Some(variables.synced + variables.updated),
            !variables.errors.is_empty(),
        ),
        ("detection_manifests", detection_count, detection_failed),
    ];
    let mut total = 0;
    for (kind, count, failed) in kinds {
        if failed {
            errors.push(format!("Failed to sync some bundled {kind}"));
        }
        if !blocked {
            if let Some(count) = count {
                result[format!("{kind}_synced")] = json!(count);
                total += count;
            } else {
                result[format!("{kind}_sync_error")] = json!("Bundled sync failed");
            }
        }
    }
    if blocked {
        let message = "delivery disposition: bundled rule reconciliation failed";
        errors.push(message.to_owned());
        result["success"] = json!(false);
        result["error"] = json!(message);
    } else if total > 0 {
        result["message"] = json!(format!(
            "Workflow cache cleared, {total} definitions re-synced to DB"
        ));
    }
    if !errors.is_empty() {
        result["bundled_sync_errors"] = json!(errors);
    }
    !blocked
}

impl ToolFamily for WorkflowReload {
    fn server(&self) -> ToolServer {
        let service = self.clone();
        ToolServer::new(
            "gobby-workflows",
            gobby_templates::mcp::WORKFLOWS_SERVER_DESCRIPTION,
            vec![ToolDefinition::new(
                "reload_cache",
                "Clear the pipeline cache and re-sync imported and bundled definitions to DB. Use this after modifying YAML files.",
                move |ctx: ToolContext, args: ReloadRequest| {
                    let service = service.clone();
                    async move {
                        service
                            .reload(ctx.caller.as_ref(), ctx.project_id.as_deref(), args)
                            .await
                            .map_err(|error| {
                                tracing::warn!(target: "gobby.workflows", ?error, "workflow reload failed");
                                ToolError::Failed {
                                    code: "internal".into(),
                                    message: "Failed to reload cache".into(),
                                }
                            })
                    }
                },
            )],
        )
    }
}
