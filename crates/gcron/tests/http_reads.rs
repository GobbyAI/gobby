#![allow(dead_code)]

mod support;
use support::{TestDb, fixed_now, seed_job};
#[path = "support/http.rs"]
mod http;

use anyhow::{Context, Result};
use axum::http::{Method, StatusCode};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use gobby_core::admission::{Admission, Caller};
use gobby_core::route_family::RouteFamily;
use gobby_cron::family::CronFamily;
use serde_json::{Value, json};
use uuid::Uuid;

use http::{Case, family, request, send};

async fn recorded_responses(names: &[&str]) -> Result<Vec<StatusCode>> {
    let mut statuses = Vec::new();
    for name in names {
        let Some(db) = TestDb::open().await? else {
            break;
        };
        let case = Case::http(name)?;
        case.seed(&db).await?;
        let native = family(&db)?;
        let reply = send(&native, case.request()?).await?;
        case.assert_status(&reply);
        case.assert_body(&case.fixture["response"]["body"], &reply.json()?);
        statuses.push(reply.status);
        if *name == "get_existing" {
            let mut encoded = case.request()?;
            let path = encoded.uri().path().replace('-', "%2D");
            assert_ne!(path, encoded.uri().path());
            *encoded.uri_mut() = path.parse()?;
            let reply = send(&native, encoded).await?;
            case.assert_status(&reply);
            case.assert_body(&case.fixture["response"]["body"], &reply.json()?);
        }
    }
    Ok(statuses)
}

#[tokio::test]
async fn list_jobs_matches_python() -> Result<()> {
    for name in [
        "list_generated_display_name",
        "list_hides_retired_rows",
        "list_enabled_filter",
    ] {
        let Some(db) = TestDb::open().await? else {
            return Ok(());
        };
        let case = Case::http(name)?;
        case.seed(&db).await?;
        let reply = send(&family(&db)?, case.request()?).await?;
        case.assert_status(&reply);
        let mut expected = case.fixture["response"]["body"].clone();
        sort_jobs(expected["jobs"].as_array_mut().context("expected jobs")?);
        expected["next_cursor"] = Value::Null;
        case.assert_body(&expected, &reply.json()?);
    }

    let Some(db) = TestDb::open().await? else {
        return Ok(());
    };
    let case = Case::http("list_fifty_five_jobs_unpaged")?;
    case.seed(&db).await?;
    let native = family(&db)?;
    let mut expected = case.fixture["response"]["body"]["jobs"]
        .as_array()
        .context("expected jobs")?
        .clone();
    sort_jobs(&mut expected);
    assert_eq!(expected.len(), 50, "recorded first page");
    let first_recorded = send(&native, case.request()?).await?;
    case.assert_status(&first_recorded);
    assert_eq!(first_recorded.json()?["jobs"], json!(expected));

    // The recorded response covers 50 jobs. The seed supplies all 55 so the
    // native continuation is independently checked against the five older rows.
    let older = db
        .client
        .query(
            "SELECT id, name, created_at FROM cron_jobs WHERE project_id = $1
         ORDER BY created_at ASC, id ASC LIMIT 5",
            &[&case.project],
        )
        .await?;
    let template = expected[49].clone();
    for row in older {
        let mut job = template.clone();
        let id: Uuid = row.try_get("id")?;
        let name: String = row.try_get("name")?;
        let created: chrono::DateTime<chrono::Utc> = row.try_get("created_at")?;
        job["id"] = json!(id.to_string());
        job["name"] = json!(name);
        job["display_name"] = json!(name);
        job["created_at"] = json!(created.to_rfc3339());
        expected.push(job);
    }
    sort_jobs(&mut expected);
    assert_eq!(expected.len(), 55);
    let tied_id: Uuid = expected[50]["id"].as_str().context("tie job ID")?.parse()?;
    let tied_at = chrono::DateTime::parse_from_rfc3339(
        expected[49]["created_at"]
            .as_str()
            .context("page boundary timestamp")?,
    )?
    .to_utc();
    db.client
        .execute(
            "UPDATE cron_jobs SET created_at = $2 WHERE id = $1",
            &[&tied_id, &tied_at],
        )
        .await?;
    expected[50]["created_at"] = json!(tied_at.to_rfc3339());
    sort_jobs(&mut expected);
    seed_job(
        &db.client,
        Uuid::new_v4(),
        case.project,
        "gobby:codewiki-nightly:retired",
        false,
        fixed_now(),
    )
    .await?;
    seed_job(
        &db.client,
        Uuid::new_v4(),
        db.other_project,
        "foreign-job",
        false,
        fixed_now(),
    )
    .await?;
    let root = format!("/api/cron/jobs?project_id={}", case.project);
    let first = send(&native, case.request()?).await?;
    case.assert_status(&first);
    let first = first.json()?;
    assert_eq!(first["count"], 50);
    assert_eq!(first["jobs"], Value::Array(expected[..50].to_vec()));
    let cursor = first["next_cursor"]
        .as_str()
        .context("D3 requires a continuation")?;
    let boundary: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(cursor)?)?;
    assert_eq!(
        boundary,
        json!([expected[49]["created_at"], expected[49]["id"]])
    );
    let read = |query: &str| {
        request(
            Method::GET,
            &format!("{root}&{query}"),
            &Value::Null,
            Some(Caller::BreakGlass),
        )
    };
    let full = send(&native, read("limit=200")?).await?;
    assert_eq!(full.status, StatusCode::OK);
    assert_eq!(full.json()?["jobs"], Value::Array(expected.clone()));
    seed_job(
        &db.client,
        Uuid::new_v4(),
        case.project,
        "newer-job",
        false,
        fixed_now(),
    )
    .await?;
    let last = send(&native, read(&format!("cursor={cursor}"))?).await?;
    assert_eq!(last.status, StatusCode::OK);
    assert_eq!(
        last.json()?,
        json!({"status":"success", "jobs":expected[50..], "count":5, "next_cursor":null})
    );
    let invalid = send(&native, read("cursor=invalid")?).await?;
    assert_eq!(invalid.status, StatusCode::BAD_REQUEST);
    assert_eq!(invalid.json()?, json!({"detail":"Invalid cursor"}));
    assert_eq!(
        send(&native, read("limit=201")?).await?.status,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    Ok(())
}

fn sort_jobs(jobs: &mut [Value]) {
    jobs.sort_by(|left, right| {
        right["created_at"]
            .as_str()
            .cmp(&left["created_at"].as_str())
            .then_with(|| right["id"].as_str().cmp(&left["id"].as_str()))
    });
}

#[tokio::test]
async fn legacy_list_ignores_empty_project_selector() -> Result<()> {
    let Some(db) = TestDb::open().await? else {
        return Ok(());
    };
    let case = Case::http("get_existing")?;
    case.seed(&db).await?;
    let native = family(&db)?;
    let unfiltered = send(
        &native,
        request(
            Method::GET,
            "/api/cron/jobs",
            &Value::Null,
            Some(Caller::BreakGlass),
        )?,
    )
    .await?;
    let empty = send(
        &native,
        request(
            Method::GET,
            "/api/cron/jobs?project_id=",
            &Value::Null,
            Some(Caller::BreakGlass),
        )?,
    )
    .await?;
    assert_eq!(empty.status, StatusCode::OK);
    assert_eq!(empty.json()?, unfiltered.json()?);
    assert_eq!(empty.json()?["count"], 1);
    Ok(())
}

#[tokio::test]
async fn legacy_get_routes_reject_head() -> Result<()> {
    let native = CronFamily::default();
    for path in [
        "/api/cron/jobs",
        "/api/cron/jobs/job",
        "/api/cron/jobs/job/runs",
        "/api/cron/runs/run",
    ] {
        let reply = send(
            &native,
            request(Method::HEAD, path, &Value::Null, Some(Caller::BreakGlass))?,
        )
        .await?;
        assert_eq!(reply.status, StatusCode::METHOD_NOT_ALLOWED, "{path}");
        assert_eq!(reply.headers["allow"], "GET");
        assert!(reply.bytes.is_empty());
    }
    Ok(())
}

#[tokio::test]
async fn get_job_matches_python() -> Result<()> {
    let statuses = recorded_responses(&["get_existing", "get_missing", "get_malformed_id"]).await?;
    if !statuses.is_empty() {
        assert_eq!(
            statuses,
            [StatusCode::OK, StatusCode::NOT_FOUND, StatusCode::NOT_FOUND]
        );
    }
    Ok(())
}

#[tokio::test]
async fn list_runs_matches_python() -> Result<()> {
    let statuses = recorded_responses(&[
        "runs_list_hydrates_child",
        "runs_list",
        "runs_empty",
        "runs_limit_max",
        "runs_limit_zero",
        "runs_limit_over_max",
    ])
    .await?;
    if !statuses.is_empty() {
        assert_eq!(
            statuses,
            [
                StatusCode::OK,
                StatusCode::OK,
                StatusCode::OK,
                StatusCode::OK,
                StatusCode::UNPROCESSABLE_ENTITY,
                StatusCode::UNPROCESSABLE_ENTITY
            ]
        );
    }
    Ok(())
}

#[tokio::test]
async fn get_run_matches_python() -> Result<()> {
    let statuses = recorded_responses(&[
        "run_get_existing",
        "run_get_missing",
        "run_get_malformed_id",
    ])
    .await?;
    if !statuses.is_empty() {
        assert_eq!(
            statuses,
            [StatusCode::OK, StatusCode::NOT_FOUND, StatusCode::NOT_FOUND]
        );
    }
    Ok(())
}

#[tokio::test]
async fn claims_and_auth_are_bounded() -> Result<()> {
    let bare = CronFamily::default();
    let route: &dyn RouteFamily<()> = &bare;
    for (method, path, claimed) in [
        (Method::GET, "/api/cron/jobs", true),
        (Method::POST, "/api/cron/jobs", true),
        (Method::GET, "/api/cron/jobs/invalid", true),
        (Method::PATCH, "/api/cron/jobs/invalid", true),
        (Method::DELETE, "/api/cron/jobs/invalid", true),
        (Method::POST, "/api/cron/jobs/invalid/toggle", true),
        (Method::POST, "/api/cron/jobs/invalid/run", true),
        (Method::GET, "/api/cron/jobs/invalid/runs", true),
        (Method::GET, "/api/cron/runs/invalid", true),
        (Method::GET, "/api/cron/runs/invalid/output", true),
        (Method::DELETE, "/api/cron/runs/invalid/output", false),
        (Method::POST, "/api/cron/jobs/invalid/park", true),
        (Method::POST, "/api/cron/jobs/invalid/wake", true),
        (Method::GET, "/api/cron/jobs/invalid/park", false),
        (Method::GET, "/api/cron/jobs/invalid/wake", false),
        (Method::GET, "/api/cronish/jobs", false),
        (Method::GET, "/api/admin/cron/active-run-count", false),
        (Method::GET, "/api/cron/jobs/invalid/run", false),
    ] {
        let request = request(method.clone(), path, &Value::Null, None)?;
        assert_eq!(
            route.claims(&request.into_parts().0),
            claimed,
            "{method} {path}"
        );
    }
    for (admission, status, code) in [
        (
            None,
            StatusCode::SERVICE_UNAVAILABLE,
            "admission_unavailable",
        ),
        (
            Some(Admission::Unauthenticated),
            StatusCode::UNAUTHORIZED,
            "missing_auth",
        ),
    ] {
        let mut request = request(Method::GET, "/api/cron/jobs", &Value::Null, None)?;
        if let Some(admission) = admission {
            request.extensions_mut().insert(admission);
        }
        let denied = send(&bare, request).await?;
        assert_eq!(denied.status, status);
        assert_eq!(denied.json()?["code"], code);
    }
    Ok(())
}
