use axum::http::StatusCode;
use axum::http::request::Parts;
use chrono::DateTime;
use gobby_core::admission::{Admission, of};
use gobby_core::route_family::ProxiedCheck as Check;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::family::CronFamily;
use crate::http::{self, Route};
use crate::jobs::Jobs;
use crate::runs::Runs;
use crate::service::display_projects;

pub(crate) async fn check(
    family: &CronFamily,
    parts: &Parts,
    request: &[u8],
    status: StatusCode,
    response: &[u8],
) -> Check {
    let path = http::decoded_path(parts);
    let Some(
        route @ (Route::Create
        | Route::Patch(_)
        | Route::Delete(_)
        | Route::Toggle(_)
        | Route::Run(_)),
    ) = Route::matches(&parts.method, &path)
    else {
        return Check::Skipped;
    };
    if !matches!(of(parts), Admission::Admitted(_)) {
        return Check::Skipped;
    }
    let Some(pool) = family.pool() else {
        return Check::Skipped;
    };
    let Ok(db) = pool.get().await else {
        return Check::Skipped;
    };
    let Ok(reply) = serde_json::from_slice::<Value>(response) else {
        return mismatch("response is not JSON");
    };
    if !status.is_success() {
        return match (route, status) {
            (
                Route::Patch(id) | Route::Delete(id) | Route::Toggle(id) | Route::Run(id),
                StatusCode::NOT_FOUND,
            ) => {
                if let Ok(id) = Uuid::parse_str(id)
                    && !matches!(Jobs::by_id(&db, None, id).await, Ok(None))
                {
                    return Check::Skipped;
                }
                compare_at(
                    &reply,
                    &json!({"detail": format!("Cron job not found: {id}")}),
                    "/detail",
                )
            }
            _ => Check::Skipped,
        };
    }
    if status != StatusCode::OK || reply["status"] != "success" {
        return mismatch("/status");
    }
    match route {
        Route::Create | Route::Patch(_) | Route::Toggle(_) => {
            let Some(id) = uuid_at(&reply, "/job/id") else {
                return mismatch("/job/id");
            };
            if let Route::Patch(target) | Route::Toggle(target) = route
                && Uuid::parse_str(target).ok() != Some(id)
            {
                return mismatch("/job/id");
            }
            if matches!(route, Route::Create) {
                let Ok(input) = serde_json::from_slice::<Value>(request) else {
                    return mismatch("create request is not JSON");
                };
                if !input["name"].is_string() || input["name"] != reply["job"]["name"] {
                    return mismatch("/job/name");
                }
                if let Some(project) = uuid_at(&input, "/project_id")
                    && uuid_at(&reply, "/job/project_id") != Some(project)
                {
                    return mismatch("/job/project_id");
                }
            }
            let Ok(Some(job)) = Jobs::by_id(&db, None, id).await else {
                return Check::Skipped;
            };
            let Some(updated) = reply["job"]["updated_at"]
                .as_str()
                .and_then(|time| DateTime::parse_from_rfc3339(time).ok())
            else {
                return mismatch("/job/updated_at");
            };
            if job.updated_at > updated.to_utc() {
                return Check::Skipped;
            }
            let Ok(labels) = display_projects(&db, [&job]).await else {
                return Check::Skipped;
            };
            let Ok(post_image) = http::job_value(job, &labels) else {
                return Check::Skipped;
            };
            compare_at(
                &reply,
                &json!({"status": "success", "job": post_image}),
                "/job",
            )
        }
        Route::Delete(target) => {
            let Ok(id) = Uuid::parse_str(target) else {
                return mismatch("invalid delete target");
            };
            if !matches!(Jobs::by_id(&db, None, id).await, Ok(None)) {
                return Check::Skipped;
            }
            compare_at(&reply, &json!({"status": "success"}), "/")
        }
        Route::Run(target) => {
            let Some(id) = uuid_at(&reply, "/run/id") else {
                return mismatch("/run/id");
            };
            let target = Uuid::parse_str(target).ok();
            if uuid_at(&reply, "/run/cron_job_id") != target || target.is_none() {
                return mismatch("/run/cron_job_id");
            }
            let Ok(Some(run)) = Runs::get_scoped(&db, None, id).await else {
                return Check::Skipped;
            };
            if Uuid::parse_str(&run.cron_job_id).ok() != target {
                return mismatch("/run/cron_job_id");
            }
            let post_image = json!(run);
            if reply["run"]["status"] == "pending" && post_image["status"] != "pending" {
                return Check::Skipped;
            }
            compare_at(
                &reply,
                &json!({"status": "success", "run": post_image}),
                "/run",
            )
        }
        _ => Check::Skipped,
    }
}

fn uuid_at(value: &Value, pointer: &str) -> Option<Uuid> {
    Uuid::parse_str(value.pointer(pointer)?.as_str()?).ok()
}

fn compare_at(observed: &Value, expected: &Value, pointer: &str) -> Check {
    if observed == expected {
        Check::Verified
    } else {
        mismatch(pointer)
    }
}

fn mismatch(pointer: &str) -> Check {
    Check::Mismatch(pointer.to_owned())
}
