#![allow(dead_code)]

mod support;
use support::TestDb;
#[path = "support/http.rs"]
mod http;

use anyhow::{Context, Result};
use axum::http::{Method, StatusCode};
use gobby_core::admission::Caller;
use gobby_cron::scheduler::{Scheduler, SchedulerConfig};
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::sync::Mutex;
use uuid::Uuid;

use http::{Case, family, request, send};

async fn snapshot(db: &TestDb) -> Result<Value> {
    Ok(db
        .client
        .query_one(
            "SELECT coalesce(jsonb_agg(to_jsonb(j) ORDER BY j.id), '[]') FROM cron_jobs j",
            &[],
        )
        .await?
        .get(0))
}

async fn check_unchanged(db: &TestDb, before: &Value) -> Result<()> {
    assert_eq!(
        &snapshot(db).await?,
        before,
        "a rejected request changed cron_jobs"
    );
    Ok(())
}

async fn recorded_responses(names: &[&str]) -> Result<Vec<StatusCode>> {
    let mut statuses = Vec::new();
    for name in names {
        let Some(db) = TestDb::open().await? else {
            break;
        };
        let case = Case::http(name)?;
        case.seed(&db).await?;
        let before = snapshot(&db).await?;
        let reply = send(&family(&db)?, case.request()?).await?;
        case.assert_status(&reply);
        statuses.push(reply.status);
        let actual = reply.json()?;
        case.assert_body(&case.fixture["response"]["body"], &actual);
        if !reply.status.is_success() {
            check_unchanged(&db, &before).await?;
        } else if let Some(job) = actual["job"].as_object() {
            let id: Uuid = job["id"].as_str().context("job ID")?.parse()?;
            let stored: Value = db
                .client
                .query_one("SELECT to_jsonb(j) FROM cron_jobs j WHERE id = $1", &[&id])
                .await?
                .get(0);
            for key in [
                "id",
                "project_id",
                "name",
                "description",
                "enabled",
                "cron_expr",
                "schedule_type",
                "action_config",
            ] {
                assert_eq!(stored[key], job[key], "{name}: stored {key}");
            }
        } else {
            assert_eq!(reply.status, StatusCode::OK);
            assert_eq!(
                snapshot(&db).await?,
                json!([]),
                "{name}: deleted record remains"
            );
        }
    }
    Ok(statuses)
}

#[tokio::test]
async fn create_job_matches_python() -> Result<()> {
    let statuses = recorded_responses(&[
        "create_cron_shell",
        "create_once_pipeline",
        "create_interval_agent_spawn",
        "create_unknown_project",
        "create_missing_cron_expr",
        "create_missing_run_at",
        "create_handler_action_refused",
        "create_missing_interval_seconds",
        "create_blank_cron_expr",
        "create_invalid_cron_expr",
        "create_name_taken_in_other_project",
    ])
    .await?;
    if !statuses.is_empty() {
        assert_eq!(
            statuses,
            [
                StatusCode::OK,
                StatusCode::OK,
                StatusCode::OK,
                StatusCode::NOT_FOUND,
                StatusCode::UNPROCESSABLE_ENTITY,
                StatusCode::UNPROCESSABLE_ENTITY,
                StatusCode::UNPROCESSABLE_ENTITY,
                StatusCode::UNPROCESSABLE_ENTITY,
                StatusCode::UNPROCESSABLE_ENTITY,
                StatusCode::BAD_REQUEST,
                StatusCode::INTERNAL_SERVER_ERROR
            ]
        );
    }
    Ok(())
}

#[tokio::test]
async fn legacy_create_scalar_inputs() -> Result<()> {
    let Some(db) = TestDb::open().await? else {
        return Ok(());
    };
    let personal: Uuid = gobby_core::project::PERSONAL_PROJECT_ID.parse()?;
    db.client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1, '_personal') ON CONFLICT (id) DO NOTHING",
            &[&personal],
        )
        .await?;
    let native = family(&db)?;
    for (name, schedule, field, value, expected) in [
        (
            "date-only",
            "once",
            "run_at",
            json!("2099-01-01"),
            json!("2099-01-01T00:00:00+00:00"),
        ),
        (
            "minute-precision",
            "once",
            "run_at",
            json!("2099-01-01T10:00"),
            json!("2099-01-01T10:00:00+00:00"),
        ),
        (
            "quoted-interval",
            "interval",
            "interval_seconds",
            json!("300"),
            json!(300),
        ),
        (
            "integral-float",
            "interval",
            "interval_seconds",
            json!(300.0),
            json!(300),
        ),
    ] {
        let mut input = json!({
            "name": name, "project_id": "", "schedule_type": schedule,
            "action_type": "pipeline", "timezone": "UTC",
        });
        input[field] = value;
        let reply = send(
            &native,
            request(
                Method::POST,
                "/api/cron/jobs",
                &input,
                Some(Caller::BreakGlass),
            )?,
        )
        .await?;
        let body = reply.json()?;
        assert_eq!(reply.status, StatusCode::OK, "{name}: {body}");
        assert_eq!(body["job"]["project_id"], personal.to_string());
        assert_eq!(body["job"][field], expected);
    }
    Ok(())
}

#[tokio::test]
async fn legacy_create_past_once_and_reviewed_error_differences() -> Result<()> {
    let Some(db) = TestDb::open().await? else {
        return Ok(());
    };
    let case = Case::http("get_existing")?;
    case.seed(&db).await?;
    let native = family(&db)?;
    let before = snapshot(&db).await?;
    for (time, detail) in [
        (
            "2000-01-01T00:00:00+00:00",
            "enabled cron job requires a valid future schedule",
        ),
        ("not-a-date", "Invalid cron job field"),
    ] {
        let input = json!({
            "name": "rejected", "project_id": case.project.to_string(), "schedule_type": "once",
            "action_type": "pipeline", "run_at": time,
        });
        let reply = send(
            &native,
            request(
                Method::POST,
                "/api/cron/jobs",
                &input,
                Some(Caller::BreakGlass),
            )?,
        )
        .await?;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST);
        assert_eq!(reply.json()?, json!({"detail": detail}));
    }
    check_unchanged(&db, &before).await?;
    let target = case.request()?.uri().path().to_owned();
    let occupied = Uuid::new_v4();
    support::seed_job(
        &db.client,
        occupied,
        case.project,
        "occupied",
        false,
        support::fixed_now(),
    )
    .await?;
    let collision_before = snapshot(&db).await?;
    let reply = send(
        &native,
        request(
            Method::PATCH,
            &target,
            &json!({"name": "occupied"}),
            Some(Caller::BreakGlass),
        )?,
    )
    .await?;
    assert_eq!(reply.status, StatusCode::CONFLICT);
    assert_eq!(
        reply.json()?,
        json!({"detail": "Cron job name already exists"})
    );
    check_unchanged(&db, &collision_before).await?;
    Ok(())
}

#[tokio::test]
async fn legacy_patch_scalar_inputs() -> Result<()> {
    let Some(db) = TestDb::open().await? else {
        return Ok(());
    };
    let case = Case::http("get_existing")?;
    case.seed(&db).await?;
    let native = family(&db)?;
    let target = case.request()?.uri().path().to_owned();
    for enabled in [json!("true"), json!(1)] {
        let body =
            json!({"enabled": enabled, "schedule_type": "interval", "interval_seconds": "300"});
        let reply = send(
            &native,
            request(Method::PATCH, &target, &body, Some(Caller::BreakGlass))?,
        )
        .await?;
        assert_eq!(reply.status, StatusCode::OK);
        assert_eq!(reply.json()?["job"]["enabled"], true);
        assert_eq!(reply.json()?["job"]["interval_seconds"], 300);
    }
    Ok(())
}

#[tokio::test]
async fn create_resolves_implicit_project() -> Result<()> {
    use gobby_core::project::PERSONAL_PROJECT_ID;
    use gobby_cron::family::ProjectContext;

    let Some(db) = TestDb::open().await? else {
        return Ok(());
    };
    let case = Case::http("create_without_project_context")?;
    case.seed(&db).await?;
    let personal: Uuid = PERSONAL_PROJECT_ID.parse()?;
    db.client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1, '_personal') ON CONFLICT (id) DO NOTHING",
            &[&personal],
        )
        .await?;
    let native = family(&db)?;
    let reply = send(&native, case.request()?).await?;
    case.assert_status(&reply);
    let mut expected = case.fixture["response"]["body"].clone();
    expected["job"]["project_id"] = json!(PERSONAL_PROJECT_ID);
    case.assert_body(&expected, &reply.json()?);

    let mut body = case.fixture["request"]["body"].clone();
    body["name"] = json!("cron-with-injected-project");
    let mut request = http::request(
        Method::POST,
        "/api/cron/jobs",
        &body,
        Some(Caller::BreakGlass),
    )?;
    request
        .extensions_mut()
        .insert(ProjectContext(case.project.to_string()));
    let reply = send(&native, request).await?;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.json()?["job"]["project_id"], case.project.to_string());
    Ok(())
}

#[tokio::test]
async fn update_job_matches_python() -> Result<()> {
    recorded_responses(&[
        "update_name",
        "update_display_name_empty_resets",
        "update_no_fields",
        "update_system_row",
        "update_missing",
        "update_invalid_action_type",
    ])
    .await?;
    for (name, status) in [
        ("update_invalid_cron_expr", StatusCode::BAD_REQUEST),
        ("update_only_null_fields", StatusCode::UNPROCESSABLE_ENTITY),
        ("update_null_field_left_unchanged", StatusCode::OK),
    ] {
        let Some(db) = TestDb::open().await? else {
            return Ok(());
        };
        let case = Case::http(name)?;
        case.seed(&db).await?;
        let before = snapshot(&db).await?;
        let reply = send(&family(&db)?, case.request()?).await?;
        assert_eq!(reply.status, status, "{name}");
        if status == StatusCode::OK {
            // D2 permits an explicit nullable clear, leaving omitted values intact.
            let mut expected = case.fixture["response"]["body"].clone();
            expected["job"]["description"] = Value::Null;
            case.assert_body(&expected, &reply.json()?);
            let after = snapshot(&db).await?;
            assert_eq!(after[0]["description"], Value::Null);
            assert_eq!(after[0]["cron_expr"], before[0]["cron_expr"]);
            assert_eq!(after[0]["next_run_at"], before[0]["next_run_at"]);
        } else {
            if status == StatusCode::BAD_REQUEST {
                // D1 replaces the accidental 500 with the declared safe response.
                assert_eq!(reply.json()?, json!({"detail": "Invalid cron schedule"}));
            }
            check_unchanged(&db, &before).await?;
        }
    }
    let Some(db) = TestDb::open().await? else {
        return Ok(());
    };
    let case = Case::http("update_cron_expr_only")?;
    case.seed(&db).await?;
    let path = case.fixture["request"]["path"]
        .as_str()
        .context("recorded path")?;
    let before = snapshot(&db).await?;
    let native = family(&db)?;
    let repeat_schedule_type = http::request(
        Method::PATCH,
        path,
        &json!({"schedule_type":"cron"}),
        Some(Caller::BreakGlass),
    )?;
    let reply = send(&native, repeat_schedule_type).await?;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.json()?["job"]["cron_expr"], before[0]["cron_expr"]);
    let reply = send(&native, case.request()?).await?;
    case.assert_status(&reply);
    case.assert_body(&case.fixture["response"]["body"], &reply.json()?);
    Ok(())
}

#[tokio::test]
async fn delete_job_matches_python() -> Result<()> {
    let statuses =
        recorded_responses(&["delete_existing", "delete_missing", "delete_system_row"]).await?;
    if !statuses.is_empty() {
        assert_eq!(
            statuses,
            [StatusCode::OK, StatusCode::NOT_FOUND, StatusCode::FORBIDDEN]
        );
    }
    Ok(())
}

#[tokio::test]
async fn toggle_job_matches_python() -> Result<()> {
    recorded_responses(&[
        "toggle_disable",
        "toggle_enable_recomputes_next_run",
        "toggle_missing",
        "toggle_system_row",
        "toggle_retired_disabled_row",
    ])
    .await?;
    let Some(db) = TestDb::open().await? else {
        return Ok(());
    };
    let case = Case::http("toggle_enable_past_one_shot")?;
    case.seed(&db).await?;
    let before = snapshot(&db).await?;
    let reply = send(&family(&db)?, case.request()?).await?;
    // D4 refuses an expired job before changing enabled or scheduling state.
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(reply.json()?, json!({"detail": "Invalid cron schedule"}));
    check_unchanged(&db, &before).await?;

    db.client
        .execute(
            "UPDATE cron_jobs SET schedule_type = 'cron', cron_expr = '61 * * * *', run_at = NULL
         WHERE project_id = $1",
            &[&case.project],
        )
        .await?;
    let before = snapshot(&db).await?;
    let reply = send(&family(&db)?, case.request()?).await?;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(reply.json()?, json!({"detail": "Invalid cron schedule"}));
    check_unchanged(&db, &before).await
}

#[tokio::test]
async fn run_now_matches_python() -> Result<()> {
    let Some(db) = TestDb::open().await? else {
        return Ok(());
    };
    let case = Case::http("run_shell")?;
    case.seed(&db).await?;
    let reply = send(&family(&db)?, case.request()?).await?;
    assert_eq!(
        reply.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "manual execution requires a recovered scheduler"
    );
    let count: i64 = db
        .client
        .query_one("SELECT count(*) FROM cron_runs", &[])
        .await?
        .get(0);
    assert_eq!(count, 0);
    check_recovered_run_now().await
}

async fn check_recovered_run_now() -> Result<()> {
    for name in [
        "run_shell",
        "run_missing",
        "run_already_running",
        "run_max_concurrent_jobs",
        "run_retired_job",
    ] {
        let Some(db) = TestDb::open().await? else {
            return Ok(());
        };
        let case = Case::http(name)?;
        case.seed_identity(&db).await?;
        let mut writer = db.connect().await?;
        let mut scheduler = Scheduler::new(http::MACHINE, Uuid::new_v4());
        let now = chrono::Utc::now();
        scheduler.reconcile(&mut writer, now).await?;
        case.seed_rows(&db).await?;
        let scheduler = Arc::new(Mutex::new((scheduler, writer)));
        let native = family(&db)?.with_manual(Arc::new(move |project, job| {
            let scheduler = Arc::clone(&scheduler);
            Box::pin(async move {
                let (scheduler, writer) = &mut *scheduler.lock().await;
                scheduler
                    .manual(writer, project, job, &SchedulerConfig::default(), now)
                    .await
            })
        }));
        let count = || async {
            let row = db
                .client
                .query_one("SELECT count(*) FROM cron_runs", &[])
                .await?;
            Ok::<i64, tokio_postgres::Error>(row.get(0))
        };
        let before = count().await?;
        let reply = send(&native, case.request()?).await?;
        case.assert_status(&reply);
        case.assert_body(&case.fixture["response"]["body"], &reply.json()?);
        assert_eq!(
            count().await?,
            before + i64::from(reply.status.is_success()),
            "{name} run effect"
        );
    }
    Ok(())
}
