use base64::{Engine as _, engine::general_purpose::STANDARD};
use chrono::Utc;
use gobby_core::admission::Caller;
use gobby_core::domain_error::{DomainError, DomainErrorClass as Class};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use tokio_postgres::Client;
use uuid::Uuid;

use crate::admission::ManualAdmission;
use crate::family::ManualRunner;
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
    db: &mut Client,
    project: Uuid,
    caller: &Caller,
    tool: &str,
    arguments: &Value,
) -> Result<Value, DomainError> {
    call_with_runtime(db, project, caller, tool, arguments, Runtime::default()).await
}

/// The MCP owner supplies the recovered scheduler and hub storage capabilities.
pub async fn call_with_runtime(
    db: &mut Client,
    project: Uuid,
    caller: &Caller,
    tool: &str,
    arguments: &Value,
    runtime: Runtime<'_>,
) -> Result<Value, DomainError> {
    let scoped_caller = effective_caller(caller);
    if matches!(scoped_caller, Caller::BrowserConfined(_)) {
        return Err(DomainError::new(
            Class::Forbidden,
            "Confined browser credentials cannot use Cron tools",
        ));
    }
    let agent = matches!(scoped_caller, Caller::Agent(_));
    if let Caller::Agent(claims) = scoped_caller
        && Uuid::parse_str(&claims.project_id).ok() != Some(project)
    {
        return Err(DomainError::new(Class::Missing, "Project not found"));
    }
    let args = arguments
        .as_object()
        .ok_or_else(|| DomainError::new(Class::Validation, "Invalid cron arguments"))?;
    if matches!(tool, "create_cron_job" | "list_cron_jobs")
        && let Some(requested) = optional::<String>(args, "project_id")?
        && !requested.is_empty()
        && Uuid::parse_str(&requested).ok() != Some(project)
    {
        return Err(DomainError::new(Class::Missing, "Project not found"));
    }
    match tool {
        "list_cron_jobs" => {
            let cursor = optional::<String>(args, "cursor")?;
            let page = Jobs::list(
                db,
                JobQuery {
                    project_id: Some(project),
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
            let mut input = input.into_new(project)?;
            resolve_pipeline_task(db, &mut input).await?;
            let job = Jobs::create(db, input, Utc::now()).await?;
            Ok(json!({"success": true, "job": job}))
        }
        "get_cron_job" => {
            let id = job_id(args)?;
            let job = resolve_job(db, project, &id.to_string())
                .await?
                .ok_or_else(job_missing)?;
            Ok(json!({"success": true, "job": job}))
        }
        "update_cron_job" => {
            let id = job_id(args)?;
            let mut fields = args.clone();
            fields.remove("job_id");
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
            let job = Jobs::toggle(db, project, job_id(args)?, Utc::now()).await?;
            let state = if job.enabled { "enabled" } else { "disabled" };
            Ok(json!({"success": true, "job": job.to_brief(), "state": state}))
        }
        "delete_cron_job" => {
            if !Jobs::delete(db, project, job_id(args)?, runtime.files).await? {
                return Err(job_missing());
            }
            Ok(json!({"success": true}))
        }
        "run_cron_job" => {
            let id = job_id(args)?;
            let manual = runtime.manual.ok_or_else(|| {
                DomainError::new(Class::Unavailable, "Cron scheduler is not available")
            })?;
            let run = match manual(project, id).await? {
                ManualAdmission::Admitted(claim) => claim.run,
                ManualAdmission::Missing => return Err(job_missing()),
                ManualAdmission::Active => {
                    return Err(DomainError::new(
                        Class::Conflict,
                        "Cron job already has an active run",
                    ));
                }
                ManualAdmission::AtCapacity { .. } => {
                    return Err(DomainError::new(
                        Class::Capacity,
                        "Too many concurrent cron jobs",
                    ));
                }
                ManualAdmission::Retired { .. } => {
                    return Err(DomainError::new(
                        Class::Forbidden,
                        "Cron job targets retired automation",
                    ));
                }
            };
            Ok(json!({"success": true, "run": run}))
        }
        "list_cron_runs" => {
            let cursor = optional::<String>(args, "cursor")?;
            let page = Runs::list(
                db,
                project,
                job_id(args)?,
                optional(args, "limit")?,
                cursor.as_deref(),
            )
            .await?;
            let runs: Vec<_> = page.items.iter().map(CronRun::to_brief).collect();
            Ok(
                json!({"success": true, "count": runs.len(), "runs": runs, "next_cursor": page.next_cursor}),
            )
        }
        _ => Err(DomainError::new(Class::Missing, "Cron tool not found")),
    }
}

fn effective_caller(caller: &Caller) -> &Caller {
    match caller {
        Caller::Internal {
            on_behalf: Some(caller),
            ..
        } => effective_caller(caller),
        _ => caller,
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
    Ok(json!({
        "run_id": run.to_string(),
        "offset": chunk.span.start,
        "data_base64": STANDARD.encode(&chunk.data),
        "bytes_returned": chunk.data.len(),
        "total_bytes": chunk.total,
        "next_offset": (chunk.span.end < chunk.total).then_some(chunk.span.end),
    }))
}
