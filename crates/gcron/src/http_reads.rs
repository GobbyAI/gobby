use std::borrow::Cow;
use std::collections::BTreeMap;

use axum::http::StatusCode as Status;
use gobby_core::domain_error::DomainError;
use serde_json::json;
use tokio_postgres::Client;
use uuid::Uuid;

use crate::display::effective_cron_display_name;
use crate::jobs::{JobQuery, Jobs};
use crate::model::CronJob;
use crate::service::display_projects;

use super::{Query, Reply, detail, domain, limit, not_found, validation};

pub(super) async fn list_jobs(db: &Client, scope: Option<Uuid>, query: &Query<'_>) -> Reply {
    let limit = limit(query, 50, 200)?;
    let requested = query
        .get("project_id")
        .map(|raw| Uuid::parse_str(raw).map_err(|_| detail(Status::NOT_FOUND, "Project not found")))
        .transpose()?;
    if let (Some(allowed), Some(target)) = (scope, requested)
        && allowed != target
    {
        return Err(detail(Status::NOT_FOUND, "Project not found"));
    }
    let enabled = query
        .get("enabled")
        .map(|raw| match raw.to_ascii_lowercase().as_str() {
            "1" | "true" | "on" | "yes" | "t" | "y" => Ok(true),
            "0" | "false" | "off" | "no" | "f" | "n" => Ok(false),
            _ => Err(validation(
                "bool_parsing",
                json!(["query", "enabled"]),
                "Input should be a valid boolean, unable to interpret input",
                json!(raw),
                None,
            )),
        })
        .transpose()?;
    let page = Jobs::list(
        db,
        JobQuery {
            project_id: scope.or(requested),
            enabled,
            exclude_retired: true,
            limit: Some(limit),
            cursor: query.get("cursor").map(Cow::as_ref),
            ..JobQuery::default()
        },
    )
    .await
    .map_err(domain)?;
    let labels = display_projects(db, &page.items).await.map_err(domain)?;
    let jobs = page
        .items
        .into_iter()
        .map(|job| job_value(job, &labels))
        .collect::<Reply<Vec<_>>>()?;
    Ok(
        json!({"status": "success", "count": jobs.len(), "jobs": jobs, "next_cursor": page.next_cursor}),
    )
}

pub(super) async fn lookup_job(db: &Client, scope: Option<Uuid>, selector: &str) -> Reply<CronJob> {
    let id = Uuid::parse_str(selector).map_err(|_| not_found("job", selector))?;
    Jobs::by_id(db, scope, id)
        .await
        .map_err(domain)?
        .ok_or_else(|| not_found("job", selector))
}

pub(super) async fn job_reply(db: &Client, job: CronJob) -> Reply {
    let labels = display_projects(db, [&job]).await.map_err(domain)?;
    Ok(json!({"status": "success", "job": job_value(job, &labels)?}))
}

pub(crate) fn job_value(mut job: CronJob, labels: &BTreeMap<String, String>) -> Reply {
    job.display_name = Some(effective_cron_display_name(
        &job.name,
        job.display_name.as_deref(),
        labels,
    ));
    serde_json::to_value(job).map_err(|error| domain(DomainError::internal(error)))
}
