use base64::{Engine as _, engine::general_purpose::STANDARD};
use chrono::Utc;
use gobby_core::admission::Caller;
use gobby_core::domain_error::{DomainError, DomainErrorClass as Class};
use gobby_core::mcp::ToolCaller;
use gobby_core::postgres_pool::Pool;
use gobby_core::project::PERSONAL_PROJECT_ID;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use tokio_postgres::Client;
use uuid::Uuid;

use crate::admission::ManualAdmission;
use crate::family::{CronFamily, ManualRunner};
use crate::http_output::{self, CaptureState, ReadSpec};
use crate::jobs::{JobPatch, JobQuery, Jobs};
use crate::model::{ActionType, CronJob, CronRun};
use crate::output_files::OutputFiles;
use crate::runs::Runs;
use crate::service::{CreateJob, resolve_job, resolve_pipeline_task};

const AGENT_FORBIDDEN: &str =
    "Agent credentials cannot manage shell cron jobs or run, toggle, or delete jobs";

#[derive(Default)]
pub struct Runtime<'a> {
    pub manual: Option<&'a ManualRunner>,
    pub files: Option<&'a OutputFiles>,
}

/// Execute a Cron tool after admission by the MCP front door.
pub async fn call(
    db: &Pool,
    project: Uuid,
    caller: &Caller,
    tool: &str,
    arguments: &Value,
) -> Result<Value, DomainError> {
    call_with_runtime(db, project, caller, tool, arguments, Runtime::default()).await
}

/// The MCP owner supplies the recovered scheduler and hub storage capabilities.
pub async fn call_with_runtime(
    db: &Pool,
    project: Uuid,
    caller: &Caller,
    tool: &str,
    arguments: &Value,
    runtime: Runtime<'_>,
) -> Result<Value, DomainError> {
    let agent = match effective_caller(caller) {
        Caller::BrowserConfined(_) => {
            return Err(DomainError::new(
                Class::Forbidden,
                "Confined browser credentials cannot use Cron tools",
            ));
        }
        Caller::Agent(claims) => {
            if Uuid::parse_str(&claims.project_id).ok() != Some(project) {
                return Err(DomainError::new(Class::Missing, "Project not found"));
            }
            true
        }
        Caller::AgentRenewal(_) => {
            return Err(
                DomainError::new(Class::Forbidden, "Agent credential expired")
                    .with_detail(json!({"code": "capability_expired"})),
            );
        }
        Caller::RuntimeGrant(_) => {
            return Err(
                DomainError::new(Class::Forbidden, "Runtime grant cannot use Cron tools")
                    .with_detail(json!({"code": "route_not_permitted"})),
            );
        }
        Caller::ApiKey { .. }
        | Caller::BreakGlass
        | Caller::Browser { .. }
        | Caller::Internal { .. }
        | Caller::DaemonOwned { .. } => false,
    };
    dispatch(db, Some(project), agent, tool, arguments, runtime)
        .await
        .map_err(|error| scheduler_error(tool, error))
}

/// The native adapter supplies an authenticated dispatch project and caller.
/// Only an admitted unbound operator may omit the project.
pub async fn call_admitted(
    db: &Pool,
    family: &CronFamily,
    project: Option<Uuid>,
    caller: &ToolCaller,
    tool: &str,
    arguments: &Value,
) -> Result<Value, DomainError> {
    let agent = matches!(
        caller,
        ToolCaller::Session { .. } | ToolCaller::Agent { .. }
    );
    if project.is_none()
        && !matches!(
            caller,
            ToolCaller::ApiKey { .. } | ToolCaller::Browser { .. }
        )
    {
        return Err(DomainError::new(
            Class::Forbidden,
            "Cron tool requires a project",
        ));
    }
    if let ToolCaller::Session { project_id, .. } | ToolCaller::Agent { project_id, .. } = caller
        && Uuid::parse_str(project_id)
            .ok()
            .is_none_or(|bound| Some(bound) != project)
    {
        return Err(DomainError::new(Class::Missing, "Project not found"));
    }
    if tool == "list_cron_runs" {
        return list_recent_runs(db, project, arguments).await;
    }
    let runtime = Runtime {
        manual: family.manual(),
        files: family.files(),
    };
    dispatch(db, project, agent, tool, arguments, runtime)
        .await
        .map_err(|error| scheduler_error(tool, error))
}

fn scheduler_error(tool: &str, error: DomainError) -> DomainError {
    if crate::write::is_stale(&error) {
        DomainError::new(Class::Unavailable, error.message())
            .with_detail(json!({"code": crate::write::SCHEDULER_UNAVAILABLE}))
    } else if tool == "run_cron_job"
        && error.class() == Class::Unavailable
        && error.detail().is_none()
    {
        error.with_detail(json!({"code": crate::write::SCHEDULER_UNAVAILABLE}))
    } else {
        error
    }
}

async fn dispatch(
    db: &Pool,
    project: Option<Uuid>,
    agent: bool,
    tool: &str,
    arguments: &Value,
    runtime: Runtime<'_>,
) -> Result<Value, DomainError> {
    let args = arguments
        .as_object()
        .ok_or_else(|| DomainError::new(Class::Validation, "Invalid cron arguments"))?;
    let project = dispatch_project(db, project, tool, args).await?;
    match tool {
        "list_cron_jobs" => {
            let cursor = optional::<String>(args, "cursor")?;
            let client = db.get().await.map_err(DomainError::internal)?;
            let page = Jobs::list(
                &client,
                JobQuery {
                    project_id: project,
                    enabled: optional(args, "enabled")?,
                    exclude_retired: true,
                    limit: optional(args, "limit")?,
                    cursor: cursor.as_deref(),
                    ..JobQuery::default()
                },
            )
            .await?;
            let jobs: Vec<_> = page.items.iter().map(CronJob::to_brief).collect();
            Ok(
                json!({"success": true, "count": jobs.len(), "jobs": jobs, "next_cursor": page.next_cursor}),
            )
        }
        "create_cron_job" => {
            if !args.get("action_config").is_some_and(Value::is_object) {
                return Err(DomainError::new(
                    Class::Validation,
                    "Invalid cron action configuration",
                ));
            }
            let input: CreateJob = serde_json::from_value(arguments.clone())
                .map_err(|_| DomainError::new(Class::Validation, "Invalid cron job definition"))?;
            if agent && input.action_type == ActionType::Shell {
                return Err(agent_forbidden());
            }
            let project = project.ok_or_else(job_missing)?;
            let mut input = input.into_new(project)?;
            let job = crate::write::capture(db)?
                .scope(async {
                    let client = db.get().await.map_err(DomainError::internal)?;
                    resolve_pipeline_task(&client, &mut input).await?;
                    drop(client);
                    Jobs::create(db, input, Utc::now()).await
                })
                .await?;
            Ok(json!({"success": true, "job": job}))
        }
        "get_cron_job" => {
            let project = project.ok_or_else(job_missing)?;
            let id = job_id(args)?;
            let client = db.get().await.map_err(DomainError::internal)?;
            let job = resolve_job(&client, project, &id.to_string())
                .await?
                .ok_or_else(job_missing)?;
            Ok(json!({"success": true, "job": job}))
        }
        "update_cron_job" => {
            let project = project.ok_or_else(job_missing)?;
            let id = job_id(args)?;
            let mut fields = args.clone();
            fields.retain(|field, value| field != "job_id" && !value.is_null());
            if fields
                .get("action_type")
                .is_some_and(|value| value == "handler")
            {
                return Err(DomainError::new(
                    Class::Validation,
                    "Invalid cron action type",
                ));
            }
            let patch = JobPatch(fields);
            let now = Utc::now();
            let job = if agent {
                Jobs::patch_non_shell(db, project, id, patch, now)
                    .await
                    .map_err(|error| {
                        if error.message() == "Agent credentials cannot update shell cron jobs" {
                            agent_forbidden()
                        } else {
                            error
                        }
                    })?
            } else {
                Jobs::patch(db, project, id, patch, now).await?
            };
            Ok(json!({"success": true, "job": job}))
        }
        "toggle_cron_job" | "delete_cron_job" | "run_cron_job" if agent => Err(agent_forbidden()),
        "toggle_cron_job" => {
            let project = project.ok_or_else(job_missing)?;
            let job = Jobs::toggle(db, project, job_id(args)?, Utc::now()).await?;
            let state = if job.enabled { "enabled" } else { "disabled" };
            Ok(json!({"success": true, "job": job.to_brief(), "state": state}))
        }
        "delete_cron_job" => {
            let project = project.ok_or_else(job_missing)?;
            if !Jobs::delete(db, project, job_id(args)?, runtime.files).await? {
                return Err(job_missing());
            }
            Ok(json!({"success": true}))
        }
        "run_cron_job" => {
            let project = project.ok_or_else(job_missing)?;
            let id = job_id(args)?;
            let manual = runtime.manual.ok_or_else(|| {
                DomainError::new(Class::Unavailable, "Cron scheduler is not available")
            })?;
            let run = match crate::write::capture(db)?
                .scope(manual(project, id))
                .await?
            {
                ManualAdmission::Admitted(claim) => claim.run,
                ManualAdmission::Missing => {
                    return Err(DomainError::new(
                        Class::Missing,
                        format!("Cron job not found: {id}"),
                    )
                    .with_detail(json!({"code": "cron_job_not_found"})));
                }
                ManualAdmission::Active => {
                    return Err(DomainError::new(
                        Class::Conflict,
                        format!("Cron job already has an active run: {id}"),
                    )
                    .with_detail(json!({"code": "cron_job_already_running"})));
                }
                ManualAdmission::AtCapacity { running, maximum } => {
                    return Err(DomainError::new(
                        Class::Capacity,
                        format!("Cron scheduler is at max concurrency ({running}/{maximum})"),
                    )
                    .with_detail(json!({"code": "cron_max_concurrent_jobs"})));
                }
                ManualAdmission::Retired { name } => {
                    return Err(DomainError::new(
                        Class::Forbidden,
                        format!("Cron job '{name}' targets retired automation"),
                    )
                    .with_detail(json!({"code": "cron_job_retired"})));
                }
            };
            Ok(json!({"success": true, "run": run}))
        }
        "list_cron_runs" => {
            let project = project.ok_or_else(job_missing)?;
            let cursor = optional::<String>(args, "cursor")?;
            let client = db.get().await.map_err(DomainError::internal)?;
            let page = Runs::list(
                &client,
                project,
                job_id(args)?,
                Some(optional(args, "limit")?.unwrap_or(20)),
                cursor.as_deref(),
            )
            .await?;
            let runs: Vec<_> = page.items.iter().map(CronRun::to_brief).collect();
            Ok(
                json!({"success": true, "count": runs.len(), "runs": runs, "next_cursor": page.next_cursor}),
            )
        }
        "get_cron_run_output" => {
            let project = project.ok_or_else(job_missing)?;
            let run = optional::<Uuid>(args, "run_id")?
                .ok_or_else(|| DomainError::new(Class::Validation, "Missing cron field run_id"))?;
            let spec = ReadSpec::window(optional(args, "offset")?, optional(args, "length")?)?;
            let client = db.get().await.map_err(DomainError::internal)?;
            let chunk =
                http_output::read_stored(&client, project, run, runtime.files, spec).await?;
            Ok(output_reply(run, chunk))
        }
        _ => Err(DomainError::new(Class::Missing, "Cron tool not found")),
    }
}

async fn dispatch_project(
    db: &Pool,
    bound: Option<Uuid>,
    tool: &str,
    args: &Map<String, Value>,
) -> Result<Option<Uuid>, DomainError> {
    if matches!(tool, "create_cron_job" | "list_cron_jobs") {
        if let Some(requested) = optional::<String>(args, "project_id")?.filter(|id| !id.is_empty())
        {
            let requested = Uuid::parse_str(&requested)
                .map_err(|_| DomainError::new(Class::Missing, "Project not found"))?;
            if bound.is_some_and(|project| project != requested) {
                return Err(DomainError::new(Class::Missing, "Project not found"));
            }
            return Ok(Some(requested));
        }
        return Ok(bound.or_else(|| {
            (tool == "create_cron_job")
                .then(|| Uuid::parse_str(PERSONAL_PROJECT_ID).expect("Personal has a fixed UUID"))
        }));
    }
    if bound.is_some()
        || !matches!(
            tool,
            "get_cron_job"
                | "update_cron_job"
                | "toggle_cron_job"
                | "delete_cron_job"
                | "run_cron_job"
        )
    {
        return Ok(bound);
    }
    let id = job_id(args)?;
    let client = db.get().await.map_err(DomainError::internal)?;
    let row = client
        .query_opt("SELECT project_id FROM cron_jobs WHERE id = $1", &[&id])
        .await
        .map_err(DomainError::internal)?;
    row.map(|row| row.try_get(0))
        .transpose()
        .map_err(DomainError::internal)
}

async fn list_recent_runs(
    db: &Pool,
    project: Option<Uuid>,
    arguments: &Value,
) -> Result<Value, DomainError> {
    let args = arguments
        .as_object()
        .ok_or_else(|| DomainError::new(Class::Validation, "Invalid cron arguments"))?;
    let selector = optional::<String>(args, "job_id")?
        .ok_or_else(|| DomainError::new(Class::Validation, "Missing cron field job_id"))?;
    let limit = optional::<i64>(args, "limit")?.unwrap_or(20);
    let Ok(job) = Uuid::parse_str(&selector) else {
        return Ok(json!({"success": true, "runs": [], "count": 0}));
    };
    let client = db.get().await.map_err(DomainError::internal)?;
    let runs: Vec<_> = Runs::list_recent(&client, project, job, limit)
        .await?
        .iter()
        .map(CronRun::to_brief)
        .collect();
    Ok(json!({"success": true, "count": runs.len(), "runs": runs}))
}

fn effective_caller(caller: &Caller) -> &Caller {
    match caller {
        Caller::Internal {
            on_behalf: Some(caller),
            ..
        } => effective_caller(caller),
        Caller::ApiKey { .. }
        | Caller::BreakGlass
        | Caller::Browser { .. }
        | Caller::BrowserConfined(_)
        | Caller::Agent(_)
        | Caller::AgentRenewal(_)
        | Caller::RuntimeGrant(_)
        | Caller::Internal {
            on_behalf: None, ..
        }
        | Caller::DaemonOwned { .. } => caller,
    }
}

fn optional<T: DeserializeOwned>(
    args: &Map<String, Value>,
    field: &str,
) -> Result<Option<T>, DomainError> {
    args.get(field)
        .map(|value| serde_json::from_value(value.clone()))
        .transpose()
        .map(Option::flatten)
        .map_err(|_| DomainError::new(Class::Validation, format!("Invalid cron field {field}")))
}

fn job_id(args: &Map<String, Value>) -> Result<Uuid, DomainError> {
    optional::<String>(args, "job_id")?
        .and_then(|id| Uuid::parse_str(&id).ok())
        .ok_or_else(job_missing)
}

fn job_missing() -> DomainError {
    DomainError::new(Class::Missing, "Cron job not found")
}

fn agent_forbidden() -> DomainError {
    DomainError::new(Class::Forbidden, AGENT_FORBIDDEN)
}

pub async fn read_output<'a>(
    db: &Client,
    project: Uuid,
    run: Uuid,
    offset: Option<u64>,
    length: Option<u64>,
    files: &OutputFiles,
    capture: impl FnOnce() -> CaptureState<'a>,
) -> Result<Value, DomainError> {
    let spec = ReadSpec::window(offset, length)?;
    let chunk = http_output::read(db, project, run, files, spec, capture).await?;
    Ok(output_reply(run, chunk))
}

fn output_reply(run: Uuid, chunk: http_output::Chunk) -> Value {
    json!({
        "run_id": run.to_string(),
        "offset": chunk.span.start,
        "data_base64": STANDARD.encode(&chunk.data),
        "bytes_returned": chunk.data.len(),
        "total_bytes": chunk.total,
        "next_offset": (chunk.span.end < chunk.total).then_some(chunk.span.end),
    })
}
